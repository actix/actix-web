use std::{
    cmp,
    io::{self, Write as _},
    marker::PhantomData,
    mem::MaybeUninit,
    num::NonZeroUsize,
    ptr::copy_nonoverlapping,
    slice::from_raw_parts_mut,
};

use bytes::{BufMut, Bytes, BytesMut};

use crate::{
    body::BodySize,
    header::{
        map::Value, HeaderMap, HeaderName, CONNECTION, CONTENT_LENGTH, DATE, TRANSFER_ENCODING,
        UPGRADE,
    },
    helpers::{self, MutWriter},
    ConnectionType, RequestHeadType, Response, ServiceConfig, StatusCode, Version,
};

const AVERAGE_HEADER_SIZE: usize = 30;
const INITIAL_HEAD_CAPACITY: usize = 256;
const COLON_SPACE_LEN: usize = 2;
const CRLF_LEN: usize = 2;
const HEADER_DELIMITER_LEN: usize = COLON_SPACE_LEN + CRLF_LEN;
const ASCII_TO_UPPERCASE_MASK: u8 = 0b1101_1111;
const UPPER_HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

#[derive(Debug)]
pub(crate) struct MessageEncoder<T: MessageType> {
    #[allow(dead_code)]
    pub length: BodySize,
    pub te: TransferEncoding,
    _phantom: PhantomData<T>,
}

impl<T: MessageType> Default for MessageEncoder<T> {
    fn default() -> Self {
        MessageEncoder {
            length: BodySize::None,
            te: TransferEncoding::empty(),
            _phantom: PhantomData,
        }
    }
}

pub(crate) trait MessageType: Sized {
    fn status(&self) -> Option<StatusCode>;

    fn headers(&self) -> &HeaderMap;

    fn extra_headers(&self) -> Option<&HeaderMap>;

    fn camel_case(&self) -> bool {
        false
    }

    fn chunked(&self) -> bool;

    fn encode_status(&mut self, dst: &mut BytesMut) -> io::Result<()>;

    fn encode_headers(
        &mut self,
        dst: &mut BytesMut,
        version: Version,
        mut length: BodySize,
        conn_type: ConnectionType,
        config: &ServiceConfig,
    ) -> io::Result<()> {
        let chunked = self.chunked();
        let mut skip_len = length != BodySize::Stream;
        let camel_case = self.camel_case();

        // Content length
        if let Some(status) = self.status() {
            match status {
                status if status.is_informational() || status == StatusCode::NO_CONTENT => {
                    // Omit Content-Length (RFC 9110 §8.6) and Transfer-Encoding (RFC 9112 §6.1).
                    skip_len = true;
                    length = BodySize::None;
                }

                StatusCode::NOT_MODIFIED => {
                    // 304 responses should never have a body but should retain a manually set
                    // content-length header
                    // see https://www.rfc-editor.org/info/rfc7232/#section-4.1
                    skip_len = false;
                    length = BodySize::None;
                }

                _ => {}
            }
        }

        match length {
            BodySize::Stream => {
                if chunked {
                    skip_len = true;
                    if camel_case {
                        dst.put_slice(b"\r\nTransfer-Encoding: chunked\r\n")
                    } else {
                        dst.put_slice(b"\r\ntransfer-encoding: chunked\r\n")
                    }
                } else {
                    skip_len = false;
                    dst.put_slice(b"\r\n");
                }
            }
            BodySize::Sized(0) if camel_case => dst.put_slice(b"\r\nContent-Length: 0\r\n"),
            BodySize::Sized(0) => dst.put_slice(b"\r\ncontent-length: 0\r\n"),
            BodySize::Sized(len) => helpers::write_content_length(len, dst, camel_case),
            BodySize::None => dst.put_slice(b"\r\n"),
        }

        // Connection
        // Response upgrade advertisements need a connection option (RFC 9110, Section 7.8).
        let has_upgrade = self.status().is_some() && self.headers().contains_key(UPGRADE);

        if conn_type != ConnectionType::KeepAlive || has_upgrade || version < Version::HTTP_11 {
            #[inline(never)]
            fn write_connection_header(
                dst: &mut BytesMut,
                version: Version,
                conn_type: ConnectionType,
                has_upgrade: bool,
                camel_case: bool,
            ) {
                match (conn_type, has_upgrade) {
                    (ConnectionType::Close, true) if version >= Version::HTTP_11 => {
                        if camel_case {
                            dst.put_slice(b"Connection: close, upgrade\r\n")
                        } else {
                            dst.put_slice(b"connection: close, upgrade\r\n")
                        }
                    }
                    (ConnectionType::KeepAlive, true) if version < Version::HTTP_11 => {
                        if camel_case {
                            dst.put_slice(b"Connection: keep-alive, upgrade\r\n")
                        } else {
                            dst.put_slice(b"connection: keep-alive, upgrade\r\n")
                        }
                    }
                    (ConnectionType::Upgrade, _) | (_, true) => {
                        if camel_case {
                            dst.put_slice(b"Connection: Upgrade\r\n")
                        } else {
                            dst.put_slice(b"connection: upgrade\r\n")
                        }
                    }
                    (ConnectionType::KeepAlive, false) if version < Version::HTTP_11 => {
                        if camel_case {
                            dst.put_slice(b"Connection: keep-alive\r\n")
                        } else {
                            dst.put_slice(b"connection: keep-alive\r\n")
                        }
                    }
                    (ConnectionType::Close, false) if version >= Version::HTTP_11 => {
                        if camel_case {
                            dst.put_slice(b"Connection: close\r\n")
                        } else {
                            dst.put_slice(b"connection: close\r\n")
                        }
                    }
                    _ => {}
                }
            }

            write_connection_header(dst, version, conn_type, has_upgrade, camel_case);
        }

        // write headers

        let mut has_date = false;

        let mut buf = dst.chunk_mut().as_mut_ptr();
        let mut remaining = dst.capacity() - dst.len();

        // tracks bytes written since last buffer resize
        // since buf is a raw pointer to a bytes container storage but is written to without the
        // container's knowledge, this is used to sync the containers cursor after data is written
        let mut pos = 0;

        self.write_headers(|key, value| {
            match *key {
                CONNECTION => return,
                TRANSFER_ENCODING | CONTENT_LENGTH if skip_len => return,
                DATE => has_date = true,
                _ => {}
            }

            let k = key.as_str().as_bytes();
            let k_len = k.len();

            for val in value.iter() {
                let v = val.as_ref();
                let v_len = v.len();

                // key length + value length + colon + space + \r\n
                let len = k_len + v_len + HEADER_DELIMITER_LEN;

                if len > remaining {
                    /// # Safety
                    /// Callers must ensure that all `pos` bytes written to `dst` since the last
                    /// cursor update are initialized.
                    #[cold]
                    unsafe fn grow_header_buf(
                        dst: &mut BytesMut,
                        pos: usize,
                        len: usize,
                    ) -> (*mut u8, usize) {
                        dst.advance_mut(pos);
                        dst.reserve(len * 2);

                        let remaining = dst.capacity() - dst.len();
                        let buf = dst.chunk_mut().as_mut_ptr();

                        (buf, remaining)
                    }

                    // SAFETY: all the bytes written up to position "pos" are initialized
                    // the written byte count and pointer advancement are kept in sync
                    (buf, remaining) = unsafe { grow_header_buf(dst, pos, len) };
                    pos = 0;
                }

                // SAFETY: on each write, it is enough to ensure that the advancement of
                // the cursor matches the number of bytes written
                unsafe {
                    if camel_case {
                        // use Camel-Case headers
                        write_camel_case(k, buf, k_len);
                    } else {
                        write_data(k, buf, k_len);
                    }

                    buf = buf.add(k_len);

                    write_data(b": ", buf, COLON_SPACE_LEN);
                    buf = buf.add(COLON_SPACE_LEN);

                    write_data(v, buf, v_len);
                    buf = buf.add(v_len);

                    write_data(b"\r\n", buf, CRLF_LEN);
                    buf = buf.add(CRLF_LEN);
                };

                pos += len;
                remaining -= len;
            }
        });

        // final cursor synchronization with the bytes container
        //
        // SAFETY: all the bytes written up to position "pos" are initialized
        // the written byte count and pointer advancement are kept in sync
        unsafe {
            dst.advance_mut(pos);
        }

        if !has_date {
            // optimized date header, write_date_header writes its own \r\n
            config.write_date_header(dst, camel_case);
        }

        // end-of-headers marker
        dst.extend_from_slice(b"\r\n");

        Ok(())
    }

    fn write_headers<F>(&mut self, mut f: F)
    where
        F: FnMut(&HeaderName, &Value),
    {
        match self.extra_headers() {
            Some(headers) => {
                // merging headers from head and extra headers.
                self.headers()
                    .inner
                    .iter()
                    .filter(|(name, _)| !headers.contains_key(*name))
                    .chain(headers.inner.iter())
                    .for_each(|(k, v)| f(k, v))
            }
            None => self.headers().inner.iter().for_each(|(k, v)| f(k, v)),
        }
    }
}

impl MessageType for Response<()> {
    fn status(&self) -> Option<StatusCode> {
        Some(self.head().status)
    }

    fn chunked(&self) -> bool {
        self.head().chunked()
    }

    fn headers(&self) -> &HeaderMap {
        &self.head().headers
    }

    fn extra_headers(&self) -> Option<&HeaderMap> {
        None
    }

    fn camel_case(&self) -> bool {
        self.head()
            .flags
            .contains(crate::message::Flags::CAMEL_CASE)
    }

    fn encode_status(&mut self, dst: &mut BytesMut) -> io::Result<()> {
        let head = self.head();
        let reason = head.reason().as_bytes();
        dst.reserve(
            INITIAL_HEAD_CAPACITY + head.headers.len() * AVERAGE_HEADER_SIZE + reason.len(),
        );

        // status line
        helpers::write_status_line(head.version, head.status.as_u16(), dst);
        dst.put_slice(reason);
        Ok(())
    }
}

impl MessageType for RequestHeadType {
    fn status(&self) -> Option<StatusCode> {
        None
    }

    fn chunked(&self) -> bool {
        self.as_ref().chunked()
    }

    fn camel_case(&self) -> bool {
        self.as_ref().camel_case_headers()
    }

    fn headers(&self) -> &HeaderMap {
        self.as_ref().headers()
    }

    fn extra_headers(&self) -> Option<&HeaderMap> {
        self.extra_headers()
    }

    fn encode_status(&mut self, dst: &mut BytesMut) -> io::Result<()> {
        let head = self.as_ref();
        dst.reserve(INITIAL_HEAD_CAPACITY + head.headers.len() * AVERAGE_HEADER_SIZE);

        let method = &head.method;
        let uri = head.uri.path_and_query().map(|u| u.as_str()).unwrap_or("/");

        let version = match head.version {
            Version::HTTP_09 => "HTTP/0.9",
            Version::HTTP_10 => "HTTP/1.0",
            Version::HTTP_11 => "HTTP/1.1",
            Version::HTTP_2 => "HTTP/2.0",
            Version::HTTP_3 => "HTTP/3.0",
            _ => return Err(io::Error::other("Unsupported version")),
        };

        write!(MutWriter(dst), "{method} {uri} {version}")
    }
}

impl<T: MessageType> MessageEncoder<T> {
    /// Returns a shared slice of `chunk` for direct writes.
    ///
    /// Limits the slice to the remaining body length, then reduces that stored length by the number
    /// of bytes returned.
    ///
    /// Returns `None` unless fixed-length encoding is active and bytes remain. Use
    /// [`Self::encode_chunk`] when it returns `None`.
    pub(crate) fn try_take_chunk(&mut self, chunk: &Bytes) -> Option<Bytes> {
        match self.te.kind {
            TransferEncodingKind::Length { ref mut remaining } if *remaining > 0 => {
                let capped_bytes_yielded = cmp::min(chunk.len() as u64, *remaining);
                *remaining -= capped_bytes_yielded;
                Some(chunk.slice(..capped_bytes_yielded as usize))
            }

            // Transfer is empty or unknown length.
            _ => None,
        }
    }

    /// Encode chunk.
    pub fn encode_chunk(&mut self, msg: &[u8], buf: &mut BytesMut) -> io::Result<bool> {
        self.te.encode(msg, buf)
    }

    /// Encode EOF.
    pub fn encode_eof(&mut self, buf: &mut BytesMut) -> io::Result<()> {
        self.te.encode_eof(buf)
    }

    /// Encode message.
    pub fn encode(
        &mut self,
        dst: &mut BytesMut,
        message: &mut T,
        head: bool,
        stream: bool,
        version: Version,
        length: BodySize,
        conn_type: ConnectionType,
        config: &ServiceConfig,
    ) -> io::Result<()> {
        // transfer encoding
        if !head {
            self.te = match length {
                BodySize::Sized(0) => TransferEncoding::empty(),
                BodySize::Sized(len) => TransferEncoding::length(len),
                BodySize::Stream => {
                    if message.chunked() && !stream {
                        TransferEncoding::chunked()
                    } else {
                        TransferEncoding::eof()
                    }
                }
                BodySize::None => TransferEncoding::empty(),
            };
        } else {
            self.te = TransferEncoding::empty();
        }

        message.encode_status(dst)?;
        message.encode_headers(dst, version, length, conn_type, config)
    }
}

#[derive(Debug, PartialEq, Clone)]
enum TransferEncodingKind {
    /// An Encoder for when Transfer-Encoding includes `chunked`.
    Chunked(bool),

    /// An Encoder for when Content-Length is set.
    ///
    /// Enforces that the body is not longer than the Content-Length header.
    Length { remaining: u64 },

    /// An Encoder for when Content-Length is not known.
    ///
    /// Application decides when to stop writing.
    Eof,
}

/// Encoders to handle different Transfer-Encodings.
#[derive(Debug)]
pub(crate) struct TransferEncoding {
    kind: TransferEncodingKind,
}

impl TransferEncoding {
    pub(crate) fn empty() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Length { remaining: 0 },
        }
    }

    pub(crate) fn eof() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Eof,
        }
    }

    pub(crate) fn chunked() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Chunked(false),
        }
    }

    pub(crate) fn length(len: u64) -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Length { remaining: len },
        }
    }

    /// Encode `body` bytes into `buf`, returning true when the end of the body is reached.
    ///
    /// For fixed-length bodies, writes at most the remaining content length and returns `true`
    /// when that length is exhausted. For chunked and EOF-delimited bodies, an empty `msg`
    /// signals the end of the body. Chunked encoding also writes the final chunk once.
    pub(crate) fn encode(&mut self, body: &[u8], buf: &mut BytesMut) -> io::Result<bool> {
        match self.kind {
            TransferEncodingKind::Eof => {
                let eof = body.is_empty();
                buf.extend_from_slice(body);
                Ok(eof)
            }

            TransferEncodingKind::Chunked(ref mut eof) => {
                if *eof {
                    return Ok(true);
                }

                if body.is_empty() {
                    *eof = true;
                    buf.extend_from_slice(b"0\r\n\r\n");
                } else {
                    write_chunk(body, buf);
                }
                Ok(*eof)
            }

            TransferEncodingKind::Length { ref mut remaining } => {
                if *remaining > 0 {
                    if body.is_empty() {
                        return Ok(*remaining == 0);
                    }
                    let len = cmp::min(*remaining, body.len() as u64);

                    buf.extend_from_slice(&body[..len as usize]);

                    *remaining -= len;
                    Ok(*remaining == 0)
                } else {
                    Ok(true)
                }
            }
        }
    }

    /// Finish encoding the body, writing the final chunk for chunked encoding if needed.
    ///
    /// Returns an error if fewer bytes than the specified content length were encoded.
    pub(crate) fn encode_eof(&mut self, buf: &mut BytesMut) -> io::Result<()> {
        match self.kind {
            TransferEncodingKind::Eof => Ok(()),
            TransferEncodingKind::Length { remaining: rem } => {
                if rem != 0 {
                    Err(io::Error::new(io::ErrorKind::UnexpectedEof, ""))
                } else {
                    Ok(())
                }
            }
            TransferEncodingKind::Chunked(ref mut eof) => {
                if !*eof {
                    *eof = true;
                    buf.extend_from_slice(b"0\r\n\r\n");
                }

                Ok(())
            }
        }
    }
}

/// Returns the number of hexadecimal digits required to format a non-zero length.
#[inline]
const fn chunk_hex_len(len: NonZeroUsize) -> usize {
    ((usize::BITS - 1 - len.leading_zeros()) / 4 + 1) as usize
}

/// Writes `len` as uppercase ASCII hexadecimal digits into `dst`, filling it from the end.
///
/// Callers must pass a slice whose length equals `chunk_hex_len(len)` so no leading zeros are
/// emitted and no high nibbles are truncated.
#[inline]
fn write_chunk_hex(mut len: usize, dst: &mut [MaybeUninit<u8>]) {
    for slot in dst.iter_mut().rev() {
        slot.write(UPPER_HEX_DIGITS[len & 0xF]);
        len >>= 4;
    }

    debug_assert_eq!(len, 0);
}

/// Encodes one non-empty HTTP/1.1 chunk (`<hex-len>\r\n<body>\r\n`) into `buf` with a single
/// reservation.
#[inline]
fn write_chunk(body: &[u8], buf: &mut BytesMut) {
    let Some(body_len) = NonZeroUsize::new(body.len()) else {
        return;
    };

    let len = body_len.get();
    let hex_len = chunk_hex_len(body_len);
    let body_start = hex_len + CRLF_LEN;
    let body_end = body_start + len;
    let total = body_end + CRLF_LEN;

    buf.reserve(total);

    {
        let spare = &mut buf.spare_capacity_mut()[..total];
        write_chunk_hex(len, &mut spare[..hex_len]);
        spare[hex_len].write(b'\r');
        spare[hex_len + 1].write(b'\n');

        // SAFETY: `spare[body_start..body_end]` has length `len == body.len()`, so its pointer is
        // valid for writing `len` non-overlapping bytes from `body`.
        unsafe {
            write_data(
                body,
                spare[body_start..body_end].as_mut_ptr().cast::<u8>(),
                len,
            );
        }

        spare[body_end].write(b'\r');
        spare[body_end + 1].write(b'\n');
    }

    // SAFETY: Every byte in `spare[..total]` was initialized above before advancing `buf`.
    unsafe {
        buf.advance_mut(total);
    }
}

/// # Safety
/// Callers must ensure that the given `len` matches the given `value` length and that `buf` is
/// valid for writes of at least `len` bytes.
unsafe fn write_data(value: &[u8], buf: *mut u8, len: usize) {
    debug_assert_eq!(value.len(), len);
    copy_nonoverlapping(value.as_ptr(), buf, len);
}

/// # Safety
/// Callers must ensure that the given `len` matches the given `value` length and that `buf` is
/// valid for writes of at least `len` bytes.
#[cold]
unsafe fn write_camel_case(value: &[u8], buf: *mut u8, len: usize) {
    // first copy entire (potentially wrong) slice to output
    write_data(value, buf, len);

    // SAFETY: We just initialized the buffer with `value`
    let buffer = from_raw_parts_mut(buf, len);

    let mut iter = value.iter();

    // first character should be uppercase
    if let Some(c @ b'a'..=b'z') = iter.next() {
        buffer[0] = c & ASCII_TO_UPPERCASE_MASK;
    }

    // track 1 ahead of the current position since that's the location being assigned to
    let mut index = 2;

    // remaining characters after hyphens should also be uppercase
    while let Some(&c) = iter.next() {
        if c == b'-' {
            // advance iter by one and uppercase if needed
            if let Some(c @ b'a'..=b'z') = iter.next() {
                buffer[index] = c & ASCII_TO_UPPERCASE_MASK;
            }
            index += 1;
        }

        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use bytes::Bytes;
    use http::header::{AUTHORIZATION, UPGRADE_INSECURE_REQUESTS};

    use super::*;
    use crate::{
        header::{HeaderValue, CONTENT_TYPE},
        RequestHead,
    };

    #[test]
    fn test_chunked_te() {
        let mut bytes = BytesMut::new();
        let mut enc = TransferEncoding::chunked();
        {
            assert!(!enc.encode(b"test", &mut bytes).ok().unwrap());
            assert!(enc.encode(b"", &mut bytes).ok().unwrap());
        }
        assert_eq!(
            bytes.split().freeze(),
            Bytes::from_static(b"4\r\ntest\r\n0\r\n\r\n")
        );
    }

    #[test]
    fn test_chunk_hex_formatting_boundaries() {
        let mut cases = (1usize..=512).collect::<Vec<_>>();
        cases.extend([
            0x0123_4567,
            0x89AB_CDEF,
            0xFEDC_BA98,
            0x7654_3210,
            usize::MAX >> 1,
            usize::MAX - 1,
            usize::MAX,
            1usize << (usize::BITS - 1),
        ]);
        #[cfg(target_pointer_width = "64")]
        cases.extend([0x0123_4567_89AB_CDEF, 0xFEDC_BA98_7654_3210]);

        for nibbles in 1..(usize::BITS / 4) {
            let boundary = 1usize << (nibbles * 4);
            cases.extend([boundary - 1, boundary, boundary + 1]);
        }

        let mut scratch = [MaybeUninit::<u8>::uninit(); (usize::BITS as usize) / 4];

        for len in cases {
            let expected = format!("{len:X}");
            let nz = NonZeroUsize::new(len).expect("Test chunk lengths must be non-zero");
            let hex_len = chunk_hex_len(nz);
            assert_eq!(hex_len, expected.len(), "length mismatch for {len:#X}");

            let dst = &mut scratch[..hex_len];
            write_chunk_hex(len, dst);

            // SAFETY: `write_chunk_hex` initialized all `hex_len` bytes in `dst`.
            let formatted =
                unsafe { std::slice::from_raw_parts(dst.as_ptr().cast::<u8>(), hex_len) };
            assert_eq!(formatted, expected.as_bytes(), "hex mismatch for {len:#X}");
        }
    }

    #[test]
    fn test_chunked_te_sizes_and_prefix() {
        let sizes = [
            1usize, 9, 10, 15, 16, 17, 64, 255, 256, 257, 4095, 4096, 4097, 65535, 65536,
        ];

        for &sz in &sizes {
            let payload = (0..sz)
                .map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xFF) as u8)
                .collect::<Vec<_>>();
            let mut expected = format!("{sz:X}\r\n").into_bytes();
            expected.extend_from_slice(&payload);
            expected.extend_from_slice(b"\r\n");

            // Fresh buffer (zero initial capacity).
            let mut enc = TransferEncoding::chunked();
            let mut buf = BytesMut::new();
            assert!(!enc.encode(&payload, &mut buf).unwrap());
            assert_eq!(buf.as_ref(), expected.as_slice(), "fresh mismatch at {sz}");

            // Pre-populated buffer near capacity boundary so encoding must grow it while
            // preserving existing prefix bytes.
            let prefix = b"HTTP/1.1 200 OK\r\n";
            let mut enc2 = TransferEncoding::chunked();
            let mut buf2 = BytesMut::with_capacity(prefix.len() + 1);
            buf2.extend_from_slice(prefix);
            assert!(!enc2.encode(&payload, &mut buf2).unwrap());
            assert_eq!(&buf2[..prefix.len()], prefix);
            assert_eq!(
                &buf2[prefix.len()..],
                expected.as_slice(),
                "prefixed mismatch at {sz}"
            );
        }

        // Sequential chunks, EOF termination, and idempotent post-EOF calls.
        let mut enc = TransferEncoding::chunked();
        let mut buf = BytesMut::new();
        assert!(!enc.encode(b"alpha", &mut buf).unwrap());
        assert!(!enc.encode(b"0123456789ABCDEF", &mut buf).unwrap());
        assert!(enc.encode(b"", &mut buf).unwrap());
        assert!(enc.encode(b"ignored", &mut buf).unwrap());
        assert!(enc.encode(b"", &mut buf).unwrap());
        assert_eq!(
            buf.as_ref(),
            b"5\r\nalpha\r\n10\r\n0123456789ABCDEF\r\n0\r\n\r\n"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_camel_case() {
        let mut bytes = BytesMut::with_capacity(2048);
        let mut head = RequestHead::default();
        head.set_camel_case_headers(true);
        head.headers.insert(DATE, HeaderValue::from_static("date"));
        head.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("plain/text"));

        head.headers
            .insert(UPGRADE_INSECURE_REQUESTS, HeaderValue::from_static("1"));

        let mut head = RequestHeadType::Owned(head);

        let _ = head.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::Sized(0),
            ConnectionType::Close,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();

        assert!(data.contains("Content-Length: 0\r\n"));
        assert!(data.contains("Connection: close\r\n"));
        assert!(data.contains("Content-Type: plain/text\r\n"));
        assert!(data.contains("Date: date\r\n"));
        assert!(data.contains("Upgrade-Insecure-Requests: 1\r\n"));

        let _ = head.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::None,
            ConnectionType::Upgrade,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();
        assert!(data.contains("Connection: Upgrade\r\n"));

        let _ = head.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::Stream,
            ConnectionType::KeepAlive,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();
        assert!(data.contains("Transfer-Encoding: chunked\r\n"));
        assert!(data.contains("Content-Type: plain/text\r\n"));
        assert!(data.contains("Date: date\r\n"));

        let mut head = RequestHead::default();
        head.set_camel_case_headers(false);
        head.headers.insert(DATE, HeaderValue::from_static("date"));
        head.headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("plain/text"));
        head.headers
            .append(CONTENT_TYPE, HeaderValue::from_static("xml"));

        let mut head = RequestHeadType::Owned(head);
        let _ = head.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::Stream,
            ConnectionType::KeepAlive,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();
        assert!(data.contains("transfer-encoding: chunked\r\n"));
        assert!(data.contains("content-type: xml\r\n"));
        assert!(data.contains("content-type: plain/text\r\n"));
        assert!(data.contains("date: date\r\n"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_extra_headers() {
        let mut bytes = BytesMut::with_capacity(2048);

        let mut head = RequestHead::default();
        head.headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("some authorization"),
        );

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("another authorization"),
        );
        extra_headers.insert(DATE, HeaderValue::from_static("date"));

        let mut head = RequestHeadType::Rc(Rc::new(head), Some(extra_headers));

        let _ = head.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::Sized(0),
            ConnectionType::Close,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();
        assert!(data.contains("content-length: 0\r\n"));
        assert!(data.contains("connection: close\r\n"));
        assert!(data.contains("authorization: another authorization\r\n"));
        assert!(data.contains("date: date\r\n"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_no_content_length() {
        let mut bytes = BytesMut::with_capacity(2048);

        let mut res = Response::with_body(StatusCode::SWITCHING_PROTOCOLS, ());
        res.headers_mut().insert(DATE, HeaderValue::from_static(""));
        res.headers_mut()
            .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));

        let _ = res.encode_headers(
            &mut bytes,
            Version::HTTP_11,
            BodySize::Stream,
            ConnectionType::Upgrade,
            &ServiceConfig::default(),
        );
        let data = String::from_utf8(Vec::from(bytes.split().freeze().as_ref())).unwrap();
        assert!(!data.contains("content-length: 0\r\n"));
        assert!(!data.contains("transfer-encoding: chunked\r\n"));
    }
}
