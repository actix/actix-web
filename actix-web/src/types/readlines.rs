//! For request line reader documentation, see [`Readlines`].

use std::{
    borrow::Cow,
    cmp, mem,
    pin::Pin,
    str,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8};
use futures_core::{ready, stream::Stream};
use memchr::memmem;

use crate::{
    dev::Payload,
    error::{PayloadError, ReadlinesError},
    HttpMessage,
};

/// Reads a request body one line at a time.
///
/// Stop reading after [`ReadlinesError::LimitOverflow`]. The reader drops the rest of the current
/// payload chunk, which may include subsequent lines. If the oversized line continues into the next
/// chunk, the reader may return that fragment as a separate line.
pub struct Readlines<T: HttpMessage> {
    stream: Payload<T::Stream>,
    buf: BytesMut,
    limit: usize,
    remaining: Bytes,
    encoding: &'static Encoding,
    err: Option<ReadlinesError>,
}

impl<T> Readlines<T>
where
    T: HttpMessage,
    T::Stream: Stream<Item = Result<Bytes, PayloadError>> + Unpin,
{
    /// Create a new stream to read request line by line.
    pub fn new(req: &mut T) -> Self {
        let encoding = match req.encoding() {
            Ok(enc) => enc,
            Err(err) => return Self::err(err.into()),
        };

        Readlines {
            stream: req.take_payload(),
            buf: BytesMut::new(),
            limit: 262_144,
            remaining: Bytes::new(),
            err: None,
            encoding,
        }
    }

    /// Sets the maximum number of bytes per line, including the terminating newline if present.
    ///
    /// The default limit is 256 KiB. The stream returns [`ReadlinesError::LimitOverflow`] as soon
    /// as a line exceeds the limit, even if the newline has not arrived.
    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = limit;
        self
    }

    fn err(err: ReadlinesError) -> Self {
        Readlines {
            stream: Payload::None,
            buf: BytesMut::new(),
            limit: 262_144,
            remaining: Bytes::new(),
            encoding: UTF_8,
            err: Some(err),
        }
    }

    /// Returns the number of bytes to consume from this chunk through the first newline.
    fn line_end(&self, bytes: &[u8]) -> Option<usize> {
        let newline = if self.encoding == UTF_16LE {
            b"\n\0"
        } else if self.encoding == UTF_16BE {
            b"\0\n"
        } else {
            return memchr::memchr(b'\n', bytes).map(|i| i + 1);
        };

        // If the last chunk ended mid-unit, check that unit first.
        let offset = self.buf.len() % 2;
        if offset == 1 {
            let split_code_unit = [*self.buf.last()?, *bytes.first()?];
            if split_code_unit == *newline {
                return Some(1);
            }
        }

        // A match that straddles two code units is not a newline.
        memmem::find_iter(bytes, newline)
            .find(|&i| i % 2 == offset)
            .map(|i| i + 2)
    }

    /// Decodes one complete logical line using the request's configured encoding.
    ///
    /// Callers are expected to pass only the bytes that belong to the line being yielded,
    /// whether they came from the internal buffer, the current payload chunk, or both.
    fn decode(encoding: &'static Encoding, bytes: &[u8]) -> Result<String, ReadlinesError> {
        if encoding == UTF_8 {
            str::from_utf8(bytes)
                .map_err(|_| ReadlinesError::EncodingError)
                .map(str::to_owned)
        } else {
            encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(Cow::into_owned)
                .ok_or(ReadlinesError::EncodingError)
        }
    }
}

impl<T> Stream for Readlines<T>
where
    T: HttpMessage,
    T::Stream: Stream<Item = Result<Bytes, PayloadError>> + Unpin,
{
    type Item = Result<String, ReadlinesError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if let Some(err) = this.err.take() {
            return Poll::Ready(Some(Err(err)));
        }

        loop {
            let available = this
                .limit
                .checked_sub(this.buf.len())
                .ok_or(ReadlinesError::LimitOverflow)?;

            let mut bytes = if this.remaining.is_empty() {
                let Some(chunk) = ready!(Pin::new(&mut this.stream).poll_next(cx)) else {
                    break;
                };

                chunk?
            } else {
                mem::take(&mut this.remaining)
            };

            // Only search the bytes that can still fit in this line.
            if let Some(len) = this.line_end(&bytes[..cmp::min(available, bytes.len())]) {
                let end = bytes.split_to(len);
                this.remaining = bytes;

                if this.buf.is_empty() {
                    return Poll::Ready(Some(Self::decode(this.encoding, &end)));
                }

                this.buf.extend_from_slice(&end);
                break;
            }

            if bytes.len() > available {
                this.buf.clear();
                return Poll::Ready(Some(Err(ReadlinesError::LimitOverflow)));
            }

            this.buf.extend_from_slice(&bytes);
        }

        if this.buf.is_empty() {
            return Poll::Ready(None);
        }

        let line = Self::decode(this.encoding, &this.buf);
        this.buf.clear();

        Poll::Ready(Some(line))
    }
}

#[cfg(test)]
mod tests {
    use std::task::Context;

    use actix_http::{h1, Request};
    use futures_util::{task::noop_waker_ref, StreamExt as _};
    use tokio_test::{assert_pending, assert_ready};

    use super::*;
    use crate::{error::ReadlinesError, test::TestRequest};

    macro_rules! assert_line {
        ($stream:expr, $cx:expr, $expected:expr) => {{
            let line = assert_ready!($stream.poll_next_unpin(&mut $cx)).expect("expected a line");
            assert_eq!(line.unwrap(), $expected);
        }};
    }

    macro_rules! assert_limit_overflow {
        ($stream:expr, $cx:expr) => {{
            let item = assert_ready!($stream.poll_next_unpin(&mut $cx)).expect("expected an error");
            assert!(
                matches!(item, Err(ReadlinesError::LimitOverflow)),
                "{item:?}"
            );
        }};
    }

    #[tokio::test(flavor = "local")]
    async fn test_readlines() {
        let mut req = TestRequest::default()
            .set_payload(Bytes::from_static(
                b"Lorem Ipsum is simply dummy text of the printing and typesetting\n\
                  industry. Lorem Ipsum has been the industry's standard dummy\n\
                  Contrary to popular belief, Lorem Ipsum is not simply random text.",
            ))
            .to_request();

        let mut stream = Readlines::new(&mut req);
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            "Lorem Ipsum is simply dummy text of the printing and typesetting\n"
        );

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            "industry. Lorem Ipsum has been the industry's standard dummy\n"
        );

        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            "Contrary to popular belief, Lorem Ipsum is not simply random text."
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_readlines_utf16() {
        for (charset, body) in [
            ("utf-16", b"a\0\n\0b\0\n\0".as_slice()),
            ("utf-16le", b"a\0\n\0b\0\n\0"),
            ("utf-16be", b"\0a\0\n\0b\0\n"),
        ] {
            let mut req = TestRequest::default()
                .insert_header(("content-type", format!("text/plain; charset={charset}")))
                .set_payload(body)
                .to_request();
            let mut stream = Readlines::new(&mut req).limit(4);

            assert_eq!(stream.next().await.unwrap().unwrap(), "a\n");
            assert_eq!(stream.next().await.unwrap().unwrap(), "b\n");
            assert!(stream.next().await.is_none());
        }
    }

    #[test]
    fn test_readlines_utf16_skips_unaligned_newline() {
        // The first match starts at byte 1. The newline starts at byte 4.
        for (charset, body, expected) in [
            ("utf-16le", b"\x2a\n\0\x01\n\0b\0", "\u{0a2a}\u{0100}\n"),
            ("utf-16be", b"\x01\0\n\x2a\0\n\0b", "\u{0100}\u{0a2a}\n"),
        ] {
            let mut req = TestRequest::default()
                .insert_header(("content-type", format!("text/plain; charset={charset}")))
                .set_payload(body.as_slice())
                .to_request();
            let mut stream = Readlines::new(&mut req);
            let mut cx = Context::from_waker(noop_waker_ref());

            assert_line!(stream, cx, expected);
            assert_line!(stream, cx, "b");
        }
    }

    #[test]
    fn test_readlines_utf16be_across_chunks() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        req.headers_mut().insert(
            crate::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-16be".parse().unwrap(),
        );
        let mut stream = Readlines::new(&mut req);
        let mut cx = Context::from_waker(noop_waker_ref());

        // U+0100 and U+0A2A contain an unaligned 00 0A. The actual newline spans chunks.
        sender.feed_data(Bytes::from_static(b"\x01\0\x0a\x2a\0"));
        assert_pending!(stream.poll_next_unpin(&mut cx));

        sender.feed_data(Bytes::from_static(b"\n\0b"));
        assert_line!(stream, cx, "\u{0100}\u{0a2a}\n");

        sender.feed_eof();
        assert_line!(stream, cx, "b");
    }

    #[test]
    fn test_readlines_utf16_limit_inside_newline() {
        let mut req = TestRequest::default()
            .insert_header(("content-type", "text/plain; charset=utf-16"))
            .set_payload(b"a\0\n\0".as_slice())
            .to_request();
        let mut stream = Readlines::new(&mut req).limit(3);
        let mut cx = Context::from_waker(noop_waker_ref());

        assert_limit_overflow!(stream, cx);
    }

    #[test]
    fn test_readlines_limit_across_chunks() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        let mut stream = Readlines::new(&mut req).limit(10);
        let mut cx = Context::from_waker(noop_waker_ref());

        sender.feed_data(Bytes::from_static(b"AAAAAAAAAA"));
        assert_pending!(stream.poll_next_unpin(&mut cx));

        sender.feed_data(Bytes::from_static(b"\n"));
        assert_limit_overflow!(stream, cx);
    }

    #[test]
    fn test_readlines_limit_without_newline() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        let mut stream = Readlines::new(&mut req).limit(4);
        let mut cx = Context::from_waker(noop_waker_ref());

        sender.feed_data(Bytes::from_static(b"abcd"));
        assert_pending!(stream.poll_next_unpin(&mut cx));

        sender.feed_data(Bytes::from_static(b"e"));
        assert_limit_overflow!(stream, cx);

        sender.feed_eof();
        assert!(assert_ready!(stream.poll_next_unpin(&mut cx)).is_none());
    }

    #[test]
    fn test_readlines_limit_after_complete_lines() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        let mut stream = Readlines::new(&mut req).limit(4);
        let mut cx = Context::from_waker(noop_waker_ref());

        sender.feed_data(Bytes::from_static(b"one\ntwo\nabcde"));

        for expected in ["one\n", "two\n"] {
            assert_line!(stream, cx, expected);
        }

        assert_limit_overflow!(stream, cx);
    }

    #[test]
    fn test_readlines_limit_at_eof() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        let mut stream = Readlines::new(&mut req).limit(5);
        let mut cx = Context::from_waker(noop_waker_ref());

        sender.feed_data(Bytes::from_static(b"caf\xc3"));
        sender.feed_data(Bytes::from_static(b"\xa9"));
        sender.feed_eof();

        assert_line!(stream, cx, "café");
    }

    #[test]
    fn test_readlines_returns_full_line_across_chunks() {
        let (mut sender, payload) = h1::Payload::create(false);
        let payload: actix_http::Payload = payload.into();
        let mut req = Request::with_payload(payload);
        let mut stream = Readlines::new(&mut req);
        let mut cx = Context::from_waker(noop_waker_ref());

        sender.feed_data(Bytes::from_static(b"hello "));
        assert_pending!(stream.poll_next_unpin(&mut cx));

        sender.feed_data(Bytes::from_static(b"world\nnext"));
        assert_line!(stream, cx, "hello world\n");
    }
}
