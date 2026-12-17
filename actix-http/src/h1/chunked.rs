//! Incremental decoding of HTTP/1 chunked bodies.
//!
//! The decoder yields chunk data and discards extensions and trailers as it reads them.
//! [RFC 9112 §7.1.1] recommends limiting extension overhead across a request.
//!
//! [RFC 9112 §7.1.1]: https://www.rfc-editor.org/info/rfc9112/#section-7.1.1

use std::{
    io,
    task::{ready, Poll},
};

use bytes::{Buf as _, Bytes, BytesMut};
use tracing::{debug, trace};

/// Exclusive byte limit for one chunk-size line, including extensions and excluding CRLF.
const CHUNK_LINE_LIMIT: u16 = 4096;

/// Maximum excess framing overhead in bytes across all chunks in one body.
const MAX_EXCESS_BYTES: u16 = 16 * 1024;

/// Maximum size of the trailer section in bytes, including the final empty line.
const MAX_TRAILER_BYTES: u16 = 16 * 1024;

/// Tracks framing bytes across partial reads of a single chunked body.
///
/// Each counter fits in a `u16`. The decoder checks the limits before incrementing the byte
/// counters and computes the overhead in `u64` before converting it back to `u16`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ChunkedLimits {
    /// Size digits, whitespace, and extensions read since the start of the current size line.
    line_bytes: u16,

    /// Framing bytes that remain after applying the allowance for each completed size line.
    excess_overhead_bytes: u16,

    /// Bytes read after the zero-size line, including all trailer field delimiters.
    trailer_bytes: u16,
}

impl ChunkedLimits {
    /// Accounts for a complete size line, including the last chunk, and resets the line counter.
    ///
    /// Following [Go's `net/http`], each chunk adds the line length plus two framing bytes.
    /// Its allowance is 16 bytes plus twice the declared data length (`size`). Unused allowance
    /// can reduce earlier excess to zero but cannot accumulate as credit for later chunks.
    /// This lets long uploads carry a signature on each chunk.
    ///
    /// Returns [`io::ErrorKind::InvalidData`] if the remaining excess exceeds [`MAX_EXCESS_BYTES`].
    ///
    /// [Go's `net/http`]: https://github.com/golang/go/blob/go1.26.0/src/net/http/internal/chunked.go#L46-L86
    fn finish_line(&mut self, size: u64) -> io::Result<()> {
        let overhead = u64::from(self.excess_overhead_bytes) + u64::from(self.line_bytes) + 2;
        let allowance = size.saturating_mul(2).saturating_add(16);
        let excess_overhead = overhead.saturating_sub(allowance);

        let Ok(excess_overhead @ ..=MAX_EXCESS_BYTES) = u16::try_from(excess_overhead) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Chunk framing overhead exceeds the running allowance by more than 16 KiB",
            ));
        };

        self.excess_overhead_bytes = excess_overhead;
        self.line_bytes = 0;

        Ok(())
    }
}

/// Consumes one byte or returns [`Poll::Pending`] from the caller if the buffer is empty.
macro_rules! byte (
    ($rdr:ident) => ({
        match &$rdr[..] {
            &[b, ..] => {
                $rdr.advance(1);
                b
            }
            [] => return Poll::Pending,
        }
    })
);

/// Position in the chunked body at which decoding resumes on the next read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ChunkedState {
    /// Expect the first hexadecimal digit of a chunk size.
    SizeFirst,

    /// Read more size digits or the delimiter that follows them.
    SizeRest,

    /// Skip whitespace after the last size digit.
    SizeLws,

    /// Read extension bytes outside a quoted string.
    Extension,

    /// Read a quoted extension value.
    ExtensionQuoted,

    /// Read the escaped byte after a backslash in a quoted value.
    ExtensionQuotedPair,

    /// Expect LF after the CR that ends the size line.
    SizeLf,

    /// Yield data up to the declared chunk size.
    Body,

    /// Expect CR after the last data byte.
    BodyCr,

    /// Expect LF before the next chunk size.
    BodyLf,

    /// Read the rest of a trailer field line.
    Trailer,

    /// Expect LF after a trailer field's CR.
    TrailerLf,

    /// Check for another trailer field or the CR of the final empty line.
    EndCr,

    /// Expect the LF that ends the trailer section.
    EndLf,

    /// The entire chunked body has been consumed.
    End,
}

impl ChunkedState {
    /// Advances the decoder and places any available payload data in `buf`.
    ///
    /// Keep `size` and `limits` across calls. A trailer read can consume bytes before returning
    /// [`Poll::Pending`]. The line limit applies as bytes arrive, and the overhead check runs
    /// once the decoder has read the complete size line.
    pub(super) fn step(
        &self,
        body: &mut BytesMut,
        size: &mut u64,
        limits: &mut ChunkedLimits,
        buf: &mut Option<Bytes>,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        use self::ChunkedState::*;

        let next = ready!(match *self {
            SizeFirst => Self::read_size_first(body, size),
            SizeRest => Self::read_size_rest(body, size),
            SizeLws => Self::read_size_lws(body),
            Extension => Self::read_extension(body),
            ExtensionQuoted => Self::read_extension_quoted(body),
            ExtensionQuotedPair => Self::read_extension_quoted_pair(body),
            SizeLf => Self::read_size_lf(body, *size),
            Body => Self::read_body(body, size, buf),
            BodyCr => Self::read_body_cr(body),
            BodyLf => Self::read_body_lf(body),
            Trailer => Self::read_trailer(body, &mut limits.trailer_bytes),
            TrailerLf => Self::read_trailer_lf(body, &mut limits.trailer_bytes),
            EndCr => Self::read_end_cr(body, &mut limits.trailer_bytes),
            EndLf => Self::read_end_lf(body, &mut limits.trailer_bytes),
            End => Poll::Ready(Ok(Self::End)),
        })?;

        if next.counts_toward_size_line() {
            if limits.line_bytes >= CHUNK_LINE_LIMIT - 1 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Chunk size line too long",
                )));
            }

            limits.line_bytes += 1;
        } else if *self == SizeLf {
            limits.finish_line(*size)?;
        }

        Poll::Ready(Ok(next))
    }

    /// Whether entering this state consumes a byte of the chunk-size line.
    ///
    /// Size digits, whitespace, and extensions count toward the limit. CRLF is excluded.
    fn counts_toward_size_line(&self) -> bool {
        use self::ChunkedState::*;

        matches!(
            self,
            SizeRest | SizeLws | Extension | ExtensionQuoted | ExtensionQuotedPair
        )
    }

    /// Starts a new size and requires at least one hexadecimal digit.
    fn read_size_first(
        rdr: &mut BytesMut,
        size: &mut u64,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        let rem = match byte!(rdr) {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'a'..=b'f' => b + 10 - b'a',
            b @ b'A'..=b'F' => b + 10 - b'A',
            _ => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid chunk size line: Invalid size first-byte",
                )))
            }
        };

        *size = rem as u64;

        Poll::Ready(Ok(ChunkedState::SizeRest))
    }

    /// Extends the size with one digit or transitions to the rest of the size line.
    fn read_size_rest(rdr: &mut BytesMut, size: &mut u64) -> Poll<Result<ChunkedState, io::Error>> {
        const HEX_RADIX: u64 = 16;

        let rem = match byte!(rdr) {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'a'..=b'f' => b + 10 - b'a',
            b @ b'A'..=b'F' => b + 10 - b'A',
            b'\t' | b' ' => return Poll::Ready(Ok(ChunkedState::SizeLws)),
            b';' => return Poll::Ready(Ok(ChunkedState::Extension)),
            b'\r' => return Poll::Ready(Ok(ChunkedState::SizeLf)),
            _ => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid chunk size line: Invalid size",
                )));
            }
        };

        match size.checked_mul(HEX_RADIX) {
            Some(n) => {
                *size = n;
                *size += rem as u64;

                Poll::Ready(Ok(ChunkedState::SizeRest))
            }
            None => {
                debug!("chunk size would overflow u64");
                Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Invalid chunk size line: Size is too big",
                )))
            }
        }
    }

    /// Allows whitespace before an extension or CR and rejects further size digits.
    fn read_size_lws(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        match byte!(rdr) {
            // LWS can follow the chunk size, but no more digits can come
            b'\t' | b' ' => Poll::Ready(Ok(ChunkedState::SizeLws)),
            b';' => Poll::Ready(Ok(ChunkedState::Extension)),
            b'\r' => Poll::Ready(Ok(ChunkedState::SizeLf)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk size linear white space",
            ))),
        }
    }

    /// Discards an extension byte or detects a quoted string or the end of the line.
    fn read_extension(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        match byte!(rdr) {
            b'\r' => Poll::Ready(Ok(ChunkedState::SizeLf)),
            b'"' => Poll::Ready(Ok(ChunkedState::ExtensionQuoted)),
            0x00..=0x08 | 0x0a..=0x1f | 0x7f => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid character in chunk extension",
            ))),
            _ => Poll::Ready(Ok(ChunkedState::Extension)), // no supported extensions
        }
    }

    /// Reads a quoted value and rejects line endings before its closing quote.
    fn read_extension_quoted(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        // RFC 9110 §5.6.4 relevant BNFs:
        // quoted-string = DQUOTE *( qdtext / quoted-pair ) DQUOTE.
        // qdtext        = HTAB / SP / %x21 / %x23-5B / %x5D-7E / obs-text
        // obs-text      = %x80-FF

        match byte!(rdr) {
            // End of quoted-string; go back to outer extension parser.
            b'"' => Poll::Ready(Ok(ChunkedState::Extension)),

            // Next char is escaped.
            b'\\' => Poll::Ready(Ok(ChunkedState::ExtensionQuotedPair)),

            // Content of quoted-string.
            b'\t' // HTAB (0x09)
            | b' '..=b'~' // other visible ASCII
            | 0x80..=0xff // obs-text
            => Poll::Ready(Ok(ChunkedState::ExtensionQuoted)),

            // Anything else is invalid inside a quoted-string.
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid character in chunk extension quoted string",
            ))),
        }
    }

    /// Validates one escaped byte without treating an escaped quote as the end of the value.
    fn read_extension_quoted_pair(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        // RFC 9110 §5.6.4 relevant BNFs:
        // quoted-pair    = "\" ( HTAB / SP / VCHAR / obs-text )
        // obs-text      = %x80-FF

        match byte!(rdr) {
            // Escape-able byte; go back to quoted-string parser.
            b'\t' // HTAB
            | b' '..=b'~' // visible ASCII
            | 0x80..=0xff // obs-test
            => Poll::Ready(Ok(ChunkedState::ExtensionQuoted)),

            // Anything else is invalid as the second byte of a quoted-pair.
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid character in chunk extension quoted-pair",
            ))),
        }
    }

    /// Finishes the size line and selects chunk data or the trailer section.
    fn read_size_lf(rdr: &mut BytesMut, size: u64) -> Poll<Result<ChunkedState, io::Error>> {
        match byte!(rdr) {
            b'\n' if size > 0 => Poll::Ready(Ok(ChunkedState::Body)),
            b'\n' if size == 0 => Poll::Ready(Ok(ChunkedState::EndCr)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk size LF",
            ))),
        }
    }

    /// Moves up to `rem` data bytes into `buf`, leaving the chunk terminator unread.
    fn read_body(
        rdr: &mut BytesMut,
        rem: &mut u64,
        buf: &mut Option<Bytes>,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        trace!("Chunked read, remaining={:?}", rem);

        let len = rdr.len() as u64;
        if len == 0 {
            Poll::Ready(Ok(ChunkedState::Body))
        } else {
            let slice;
            if *rem > len {
                slice = rdr.split().freeze();
                *rem -= len;
            } else {
                slice = rdr.split_to(*rem as usize).freeze();
                *rem = 0;
            }
            *buf = Some(slice);
            if *rem > 0 {
                Poll::Ready(Ok(ChunkedState::Body))
            } else {
                Poll::Ready(Ok(ChunkedState::BodyCr))
            }
        }
    }

    /// Requires CR immediately after the declared chunk data.
    fn read_body_cr(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        match byte!(rdr) {
            b'\r' => Poll::Ready(Ok(ChunkedState::BodyLf)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk body CR",
            ))),
        }
    }

    /// Completes the data terminator before the next size line.
    fn read_body_lf(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, io::Error>> {
        match byte!(rdr) {
            b'\n' => Poll::Ready(Ok(ChunkedState::SizeFirst)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk body LF",
            ))),
        }
    }

    /// Reads one byte against the shared trailer limit, including bytes of the final CRLF.
    ///
    /// Returns [`io::ErrorKind::InvalidData`] on the first byte beyond [`MAX_TRAILER_BYTES`].
    fn read_trailer_byte(rdr: &mut BytesMut, trailer_bytes: &mut u16) -> Poll<io::Result<u8>> {
        let byte = byte!(rdr);

        if *trailer_bytes >= MAX_TRAILER_BYTES {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Chunk trailers too long",
            )));
        }

        *trailer_bytes += 1;

        Poll::Ready(Ok(byte))
    }

    /// Discards the rest of a trailer field through its CR, possibly across several reads.
    fn read_trailer(
        rdr: &mut BytesMut,
        trailer_bytes: &mut u16,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        loop {
            match ready!(Self::read_trailer_byte(rdr, trailer_bytes))? {
                // End of trailer signal. Must read LF next.
                b'\r' => return Poll::Ready(Ok(ChunkedState::TrailerLf)),

                // Trailer field lines must end with CRLF, not a bare LF.
                b'\n' => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid chunk trailer CR",
                    )))
                }

                // Allow horizontal tab, which is a control char but allowed by RFC 9110 §5.5.
                0x09 => continue,

                // Reject other control bytes that cannot appear within a trailer field line.
                b if b.is_ascii_control() => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid character in chunk trailer",
                    )))
                }

                // Continue reading this trailer's bytes.
                _ => continue,
            }
        }
    }

    /// Completes a trailer field line before checking for the next field.
    fn read_trailer_lf(
        rdr: &mut BytesMut,
        trailer_bytes: &mut u16,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        match ready!(Self::read_trailer_byte(rdr, trailer_bytes))? {
            b'\n' => Poll::Ready(Ok(ChunkedState::EndCr)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk trailer LF",
            ))),
        }
    }

    /// Consumes the first byte of a trailer field or the CR of the final empty line.
    fn read_end_cr(
        rdr: &mut BytesMut,
        trailer_bytes: &mut u16,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        match ready!(Self::read_trailer_byte(rdr, trailer_bytes))? {
            b'\r' => Poll::Ready(Ok(ChunkedState::EndLf)),
            0x00..=0x08 | 0x0a..=0x1f | 0x7f => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid chunk end CR",
            ))),
            _ => Poll::Ready(Ok(ChunkedState::Trailer)),
        }
    }

    /// Requires the final LF and leaves any following message in the buffer.
    fn read_end_lf(
        rdr: &mut BytesMut,
        trailer_bytes: &mut u16,
    ) -> Poll<Result<ChunkedState, io::Error>> {
        match ready!(Self::read_trailer_byte(rdr, trailer_bytes))? {
            b'\n' => Poll::Ready(Ok(ChunkedState::End)),
            _ => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid chunk end LF",
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io, iter};

    use actix_codec::Decoder as _;
    use bytes::{Bytes, BytesMut};
    use http::Method;

    use crate::{
        error::ParseError,
        h1::decoder::{MessageDecoder, PayloadDecoder, PayloadItem},
        HttpMessage as _, Request,
    };

    macro_rules! parse_ready {
        ($e:expr) => {{
            match MessageDecoder::<Request>::default().decode($e) {
                Ok(Some((msg, _))) => msg,
                Ok(_) => unreachable!("Eof during parsing http request"),
                Err(err) => unreachable!("Error during parsing http request: {:?}", err),
            }
        }};
    }

    macro_rules! expect_parse_err {
        ($e:expr) => {{
            match MessageDecoder::<Request>::default().decode($e) {
                Err(err) => match err {
                    ParseError::Io(_) => unreachable!("Parse error expected"),
                    _ => {}
                },
                _ => unreachable!("Error expected"),
            }
        }};
    }

    macro_rules! assert_decode_chunk_eq {
        ($pl:expr, $buf:expr, $expected:expr) => {
            assert_eq!(
                $pl.decode(&mut $buf).unwrap().unwrap().chunk().as_ref(),
                $expected,
            );
        };
    }

    macro_rules! assert_decode_chunked_eof {
        ($pl:expr, $buf:expr) => {
            assert!($pl.decode(&mut $buf).unwrap().unwrap().eof());
        };
    }

    #[test]
    fn test_reject_empty_chunk_size() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let (_req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();

        // Empty chunk size before CRLF is illegal under RFC 9112 §7.1
        buf.extend(b"\r\n\r\n");
        assert!(pl.decode(&mut buf).is_err());
    }

    #[test]
    fn test_parse_chunked_payload_chunk_extension() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
            Host: localhost\r\n\
            transfer-encoding: chunked\r\n\
            \r\n",
        );

        let mut reader = MessageDecoder::<Request>::default();
        let (msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();
        assert!(msg.chunked().unwrap());

        buf.extend(b"4;test\r\ndata\r\n4\r\nline\r\n0\r\n\r\n"); // test: test\r\n\r\n")
        let chunk = pl.decode(&mut buf).unwrap().unwrap().chunk();
        assert_eq!(chunk, Bytes::from_static(b"data"));
        let chunk = pl.decode(&mut buf).unwrap().unwrap().chunk();
        assert_eq!(chunk, Bytes::from_static(b"line"));
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert!(msg.eof());
    }

    #[test]
    fn test_request_chunked() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        if let Ok(val) = req.chunked() {
            assert!(val);
        } else {
            unreachable!("Error");
        }

        // intentional typo in "chunked"
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chnked\r\n\r\n",
        );
        expect_parse_err!(&mut buf);
    }

    #[test]
    fn test_http_request_chunked_payload() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n");
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"data"
        );
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"line"
        );
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    #[test]
    fn test_http_request_chunked_payload_and_next_message() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(
            b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n\
              POST /test2 HTTP/1.1\r\n\
              Host: localhost\r\n\
              transfer-encoding: chunked\r\n\r\n"
                .iter(),
        );
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"data");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"line");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert!(msg.eof());

        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.chunked().unwrap());
        assert_eq!(*req.method(), Method::POST);
        assert!(req.chunked().unwrap());
    }

    #[test]
    fn test_http_request_chunked_payload_chunks() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );

        let mut reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(b"4\r\n1111\r\n");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"1111");

        buf.extend(b"4\r\ndata\r");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"data");

        buf.extend(b"\n4");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"\r");
        assert!(pl.decode(&mut buf).unwrap().is_none());
        buf.extend(b"\n");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"li");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"li");

        //trailers
        //buf.feed_data("test: test\r\n");
        //not_ready!(reader.parse(&mut buf, &mut readbuf));

        buf.extend(b"ne\r\n0\r\n");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"ne");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"\r\n");
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    #[test]
    fn chunk_size_line_limit_excludes_crlf() {
        let line = format!("0 ;x=\"\\\"{}\"", "x".repeat(4095 - 9));
        assert_eq!(line.len(), 4095);

        for read_size in [1, 2048, 4095] {
            let mut pl = PayloadDecoder::chunked();
            let mut buf = BytesMut::new();

            for part in line.as_bytes().chunks(read_size) {
                buf.extend_from_slice(part);
                assert_eq!(pl.decode(&mut buf).unwrap(), None);
            }

            let mut at_limit = pl.clone();
            let mut end = BytesMut::from("\r\n\r\n");
            assert_decode_chunked_eof!(at_limit, end);

            buf.extend_from_slice(b";");
            let err = pl.decode(&mut buf).expect_err("size line byte 4,096");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    /// Returns a decoder at the inclusive overhead limit, ready to read another size line.
    fn decoder_at_overhead_limit() -> PayloadDecoder {
        let mut pl = PayloadDecoder::chunked();
        let mut buf = BytesMut::new();

        // Each 1,040-byte line adds 1,024 excess bytes for one byte of data.
        let line = format!("1;x={}", "a".repeat(1040 - 4));
        for _ in 0..16 {
            for part in line.as_bytes().chunks(520) {
                buf.extend_from_slice(part);
                assert_eq!(pl.decode(&mut buf).unwrap(), None);
            }

            buf.extend_from_slice(b"\r\nx\r\n");
            assert_decode_chunk_eq!(pl, buf, b"x");
            assert_eq!(pl.decode(&mut buf).unwrap(), None);
        }

        pl
    }

    #[test]
    fn chunk_overhead_handles_large_sizes() {
        let pl = decoder_at_overhead_limit();

        // With no allowance left, the size must offset the cost of the new line.
        // Exercise both doubling the size and adding the per-chunk allowance.
        for size in [32760, 32768, 65535, 65536, u64::MAX / 2, 1 << 63, u64::MAX] {
            let mut decoder = pl.clone();
            let line = format!("{size:x};extension=large\r\nx");
            let mut buf = BytesMut::from(line.as_str());
            assert_decode_chunk_eq!(decoder, buf, b"x");
        }
    }

    #[test]
    fn chunk_overhead_limit_across_chunks() {
        let mut pl = decoder_at_overhead_limit();

        // A 14-byte last chunk line adds nothing. One more byte exceeds 16 KiB.
        let mut at_limit = pl.clone();
        let mut end = BytesMut::from("0;x=1234567890\r\n\r\n");
        assert_decode_chunked_eof!(at_limit, end);

        // A short line with data restores some of the allowance.
        let mut recovered = pl.clone();
        let mut extra = BytesMut::from("1\r\nx\r\n0;x=12345678901\r\n\r\n");
        assert_decode_chunk_eq!(recovered, extra, b"x");
        assert_decode_chunked_eof!(recovered, extra);

        let mut buf = BytesMut::from("0;x=12345678901\r\n\r\n");
        let err = pl
            .decode(&mut buf)
            .expect_err("excess overhead byte 16,385");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn signed_chunks_can_exceed_u16_max_total_extension_bytes() {
        let mut pl = PayloadDecoder::chunked();
        let signature = format!(";chunk-signature={}", "a".repeat(64));
        let line = format!("2000{signature}\r\n");
        let data = [b'x'; 8192];
        let mut buf = BytesMut::new();

        for _ in 0..1024 {
            buf.extend_from_slice(line.as_bytes());
            buf.extend_from_slice(&data);
            buf.extend_from_slice(b"\r\n");
            assert_decode_chunk_eq!(pl, buf, &data);
        }

        buf.extend_from_slice(format!("0{signature}\r\n\r\n").as_bytes());
        assert_decode_chunked_eof!(pl, buf);
    }

    #[test]
    fn chunk_extension_quoted() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
            Host: localhost:8080\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            2;hello=b;one=\"1 2 3\"\r\n\
            xx",
        );

        let mut reader = MessageDecoder::<Request>::default();
        let (_msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();

        let chunk = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(chunk, PayloadItem::Chunk(Bytes::from_static(b"xx")));
    }

    #[test]
    fn chunk_extension_quoted_text() {
        let mut pl = PayloadDecoder::chunked();
        let mut buf = BytesMut::from(b"1;ext=\"".as_slice());

        // For all valid chars inside a quoted-string.
        for byte in iter::once(b'\t').chain(0x20..=0x7e).chain(0x80..=0xff) {
            // But skip the ones which need escaping.
            if !matches!(byte, b'"' | b'\\') {
                buf.extend_from_slice(&[byte]);
            }
        }

        buf.extend_from_slice(b"\"\r\nx\r\n0\r\n\r\n");

        assert_decode_chunk_eq!(pl, buf, b"x");
        assert_decode_chunked_eof!(pl, buf);
        assert!(buf.is_empty(), "Decoder should consume the chunked payload");
    }

    #[test]
    fn chunk_extension_quoted_pairs() {
        // For all valid chars inside a quoted-string.
        for byte in iter::once(b'\t').chain(0x20..=0x7e).chain(0x80..=0xff) {
            let mut input = BytesMut::from(b"1;ext=\"\\".as_slice());
            input.extend_from_slice(&[byte]);
            input.extend_from_slice(b"\";next=\"end\\\\\"\r\nx\r\n0;ext=\"\\\"\\\\\"\r\n\r\n");

            // Test that one-byte-at-a-time and single-chunk cases yield same parsing result.
            for read_size in [1, input.len()] {
                let mut pl = PayloadDecoder::chunked();
                let mut buf = BytesMut::new();
                let mut body = BytesMut::new();
                let mut eof = false;

                for chunk in input.chunks(read_size) {
                    buf.extend_from_slice(chunk);

                    while let Some(item) = pl
                        .decode(&mut buf)
                        .expect("Valid quoted-pair bytes should decode")
                    {
                        match item {
                            PayloadItem::Chunk(chunk) => body.extend_from_slice(&chunk),
                            PayloadItem::Eof => {
                                eof = true;
                                break;
                            }
                        }
                    }

                    assert!(buf.is_empty(), "Decoder should consume the available input");
                }

                assert_eq!(body.as_ref(), b"x", "Quoted-pairs should preserve the body");
                assert!(
                    eof,
                    "Decoder should reach EOF for quoted-pair byte {byte:#04x} with read size {read_size}"
                );
            }
        }
    }

    #[test]
    fn chunk_extension_quoted_rejects_control_bytes() {
        // For all control chars inside a quoted-string or quoted-pair.
        for byte in (0x00..=0x1f).chain([0x7f]) {
            // But skip HTAB, which is valid in both cases.
            if byte == b'\t' {
                continue;
            }

            // Test each char both without escaping and after an escape backslash.
            for prefix in [b"1;ext=\"".as_slice(), b"1;ext=\"\\"] {
                let mut pl = PayloadDecoder::chunked();
                let mut buf = BytesMut::from(prefix);
                assert!(
                    pl.decode(&mut buf)
                        .expect("An incomplete quoted extension should remain valid")
                        .is_none(),
                    "Decoder should wait for the rest of the quoted extension"
                );
                assert!(
                    buf.is_empty(),
                    "Decoder should consume the extension prefix"
                );

                buf.extend_from_slice(&[byte]);

                // Reject the byte without waiting for more input or connection EOF.
                let err = pl.decode(&mut buf).expect_err(
                    "Control bytes in a quoted extension should be rejected immediately",
                );
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::InvalidData,
                    "Invalid byte {byte:#04x} should produce InvalidData"
                );
            }
        }
    }

    #[test]
    fn chunk_extension_quoted_pair_keeps_next_request_intact() {
        let next_request = b"GET /next HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut remaining = BytesMut::from(b"\nx\r\n0\r\n\r\n".as_slice());
        remaining.extend_from_slice(next_request);

        // An escaped quote cannot close the string, and a backslash cannot escape CR.
        for prefix in [b"1;ext=\"\\\"".as_slice(), b"1;ext=\"\\"] {
            // Test every split point so quote and escape state must survive partial reads.
            for split in 0..=prefix.len() {
                let mut pl = PayloadDecoder::chunked();
                let mut buf = BytesMut::from(&prefix[..split]);
                assert!(
                    pl.decode(&mut buf)
                        .expect("An incomplete quoted extension should remain valid")
                        .is_none(),
                    "Decoder should wait for the rest of the quoted extension"
                );
                assert!(
                    buf.is_empty(),
                    "Decoder should consume the extension prefix"
                );

                // Put the invalid CR, the rest of the body, and the next request in one read.
                buf.extend_from_slice(&prefix[split..]);
                buf.extend_from_slice(b"\r");
                buf.extend_from_slice(&remaining);

                let err = pl
                    .decode(&mut buf)
                    .expect_err("CR inside a quoted extension should be rejected");
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::InvalidData,
                    "CR should produce InvalidData"
                );
                assert_eq!(
                    buf, remaining,
                    "Decoder should leave the bytes after the invalid CR unread"
                );
            }
        }
    }

    #[test]
    fn hrs_chunk_extension_invalid() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
            Host: localhost:8080\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            2;x\nx\r\n\
            4c\r\n\
            0\r\n",
        );

        let mut reader = MessageDecoder::<Request>::default();
        let (_msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();

        let err = pl.decode(&mut buf).unwrap_err();
        assert!(err
            .to_string()
            .contains("Invalid character in chunk extension"));
    }

    #[test]
    fn hrs_chunk_size_overflow() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
            Host: example.com\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            f0000000000000003\r\n\
            abc\r\n\
            0\r\n",
        );

        let mut reader = MessageDecoder::<Request>::default();
        let (_msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();

        let err = pl.decode(&mut buf).unwrap_err();
        assert!(err
            .to_string()
            .contains("Invalid chunk size line: Size is too big"));
    }

    #[test]
    fn trailer_limit_does_not_wait_for_crlf() {
        let mut pl = PayloadDecoder::chunked();
        let mut buf = BytesMut::from("0\r\nFoo:");
        buf.extend_from_slice(&[b'a'; 16384 - 4]);
        assert_eq!(pl.decode(&mut buf).unwrap(), None);

        buf.extend_from_slice(b"a");
        let err = pl.decode(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn trailer_limit_includes_final_crlf() {
        // A final chunk with excess overhead must not reduce the trailer limit.
        let last_chunk = "0;x=12345678901\r\n";

        for len in [16383, 16384, 16385] {
            let framing = "A: x\r\nB: \r\n\r\n";
            let trailers = format!("A: x\r\nB: {}\r\n\r\n", "b".repeat(len - framing.len()));

            for read_size in [1, 8192, len] {
                let mut pl = PayloadDecoder::chunked();
                let mut buf = BytesMut::from(last_chunk);
                assert_eq!(pl.decode(&mut buf).unwrap(), None);

                for part in trailers.as_bytes()[..len - 1].chunks(read_size) {
                    buf.extend_from_slice(part);
                    assert_eq!(pl.decode(&mut buf).unwrap(), None);
                }

                buf.extend_from_slice(b"\n");
                if len <= 16384 {
                    assert_decode_chunked_eof!(pl, buf);
                } else {
                    let err = pl.decode(&mut buf).expect_err("trailer byte 16,385");
                    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                }
            }
        }
    }

    #[test]
    fn test_parse_chunked_payload_with_trailers() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n\
             4\r\ndata\r\n\
             0\r\n\
             X-Checksum: 12345\r\n\
             Expires: Wed\r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let mut pl = reader.decode(&mut buf).unwrap().unwrap().1.unwrap();

        assert_decode_chunk_eq!(pl, buf, b"data");
        assert_decode_chunked_eof!(pl, buf);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n\
             4\r\ndata\r\n\
             0\r\n\
               X-Checksum: 12345\r\n\
             Expires: Wed  \r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let mut pl = reader.decode(&mut buf).unwrap().unwrap().1.unwrap();

        assert_decode_chunk_eq!(pl, buf, b"data");
        assert_decode_chunked_eof!(pl, buf);
    }

    #[test]
    fn test_chunked_bare_lf_in_trailer_without_follow_up() {
        // Read the last chunk and partial trailer both byte by byte and in one read.
        for chunk_size in [1, 4] {
            let mut pl = PayloadDecoder::chunked();
            let mut buf = BytesMut::new();

            for chunk in b"0\r\nX".chunks(chunk_size) {
                buf.extend_from_slice(chunk);
                assert!(pl.decode(&mut buf).unwrap().is_none());
                assert!(buf.is_empty());
            }

            buf.extend_from_slice(b"\n");

            // Reject LF immediately, without waiting for a later CR or connection EOF.
            let err = pl.decode(&mut buf).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(buf.is_empty());
        }
    }

    #[test]
    fn test_chunked_trailer_rejects_control_bytes() {
        for byte in (0x00..=0x1f).chain([0x7f]) {
            // HT is valid field whitespace, and CR starts the line terminator.
            if matches!(byte, b'\t' | b'\r') {
                continue;
            }

            // Check both the first trailer byte and a byte inside the field value.
            for prefix in [b"0\r\n".as_slice(), b"0\r\nX: "] {
                let mut pl = PayloadDecoder::chunked();
                let mut buf = BytesMut::from(prefix);
                buf.extend_from_slice(&[byte]);

                let err = pl.decode(&mut buf).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn test_chunked_trailers_partial_reads() {
        let mut pl = PayloadDecoder::chunked();
        let mut buf = BytesMut::new();

        // Split both trailer lines and each CRLF across reads. HT and obs-text remain valid.
        for byte in b"0\r\nX: 1\t\x80\xff\r\nY: 2\r\n\r" {
            buf.extend_from_slice(&[*byte]);
            assert!(pl.decode(&mut buf).unwrap().is_none());
            assert!(buf.is_empty());
        }

        // Only the final LF completes the empty line after the trailers.
        buf.extend_from_slice(b"\n");
        assert_decode_chunked_eof!(pl, buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_chunked_bare_lf_in_trailer_keeps_next_request_intact() {
        let mut buf = BytesMut::from(
            "POST /first HTTP/1.1\r\n\
             Host: localhost\r\n\
             Transfer-Encoding: chunked\r\n\r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let mut pl = reader.decode(&mut buf).unwrap().unwrap().1.unwrap();

        let next_request = b"POST /second HTTP/1.1\r\n\
                             Host: localhost\r\n\
                             Content-Length: 2\r\n\r\nab";

        // End the trailer with bare LF, then append a complete request in the same buffer.
        buf.extend_from_slice(b"5\r\nhello\r\n0\r\nX\n");
        buf.extend_from_slice(next_request);

        assert_decode_chunk_eq!(pl, buf, b"hello");

        // Stop at the invalid LF and leave the entire next request, including its body, unread.
        let err = pl.decode(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(buf.as_ref(), next_request);
    }

    #[test]
    fn test_chunked_bare_lf_after_last_chunk_keeps_next_request_intact() {
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\
             \r\n",
        );
        let mut reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let mut pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        // The last chunk is terminated by a bare LF instead of CRLF and a second
        // request is pipelined onto the same connection.
        buf.extend(
            b"5\r\nhello\r\n0\r\n\n\
              POST /front HTTP/1.1\r\n\
              Host: localhost\r\n\
              Content-Length: 2\r\n\r\n\
              ab"
            .iter(),
        );

        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"hello");

        // Reject the bare LF without consuming the pipelined request.
        let err = pl.decode(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        assert!(
            buf.as_ref().starts_with(b"POST /front"),
            "Pipelined request head was consumed: {:?}",
            String::from_utf8_lossy(&buf)
        );
    }
}
