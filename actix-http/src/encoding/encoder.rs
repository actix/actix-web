//! Stream encoders.

#[cfg(feature = "compress-gzip")]
use std::io::Write as _;
use std::{
    error::Error as StdError,
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use derive_more::Display;
#[cfg(feature = "compress-gzip")]
use flate2::write::{GzEncoder, ZlibEncoder};
use futures_core::ready;
use pin_project_lite::pin_project;
use tokio::task::{spawn_blocking, JoinHandle};
use tracing::trace;

#[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
use super::session;
#[cfg(feature = "compress-gzip")]
use super::Writer;
use crate::{
    body::{self, BodySize, MessageBody},
    header::{self, ContentEncoding, HeaderValue, CONTENT_ENCODING},
    ResponseHead, StatusCode,
};

const MAX_CHUNK_SIZE_ENCODE_IN_PLACE: usize = 1024;

pin_project! {
    /// Response body that compresses chunks using a content encoding.
    ///
    /// Implements [`MessageBody`] and reports [`BodySize::Stream`] when compression is enabled.
    /// Buffered output is flushed when the underlying body returns [`Poll::Pending`], and the
    /// compressed stream is finalized when the body ends.
    ///
    /// See [`Encoder::response`] for conditions that skip compression and the
    /// [module-level docs](crate::encoding) for supported encodings and runtime requirements.
    pub struct Encoder<B> {
        #[pin]
        body: EncoderBody<B>,
        encoder: Option<ContentEncoder>,
        fut: Option<JoinHandle<Result<ContentEncoder, io::Error>>>,
        needs_flush: bool,
        eof: bool,
    }
}

impl<B: MessageBody> Encoder<B> {
    fn none() -> Self {
        Encoder {
            body: EncoderBody::None {
                body: body::None::new(),
            },
            encoder: None,
            fut: None,
            needs_flush: false,
            eof: true,
        }
    }

    fn empty() -> Self {
        Encoder {
            body: EncoderBody::Full { body: Bytes::new() },
            encoder: None,
            fut: None,
            needs_flush: false,
            eof: true,
        }
    }

    /// Constructs a response body encoder and updates the response head if compression is enabled.
    ///
    /// Compression is skipped when:
    ///
    /// - The body size is [`BodySize::None`] or [`BodySize::Sized(0)`](BodySize::Sized).
    /// - The response already has a `Content-Encoding` header.
    /// - The response status is 101 Switching Protocols, 204 No Content, or 206 Partial Content.
    /// - `encoding` is [`ContentEncoding::Identity`] or its codec feature is disabled.
    ///
    /// Otherwise, sets `Content-Encoding`, appends `accept-encoding` to `Vary`, and enables chunked
    /// transfer encoding in the response head. Existing `Content-Length` headers are not removed.
    ///
    /// The caller must select `encoding`; this method does not negotiate `Accept-Encoding`.
    pub fn response(encoding: ContentEncoding, head: &mut ResponseHead, body: B) -> Self {
        // no need to compress empty bodies
        match body.size() {
            BodySize::None => return Self::none(),
            BodySize::Sized(0) => return Self::empty(),
            _ => {}
        }

        let should_encode = !(head.headers().contains_key(&CONTENT_ENCODING)
            || head.status == StatusCode::SWITCHING_PROTOCOLS
            || head.status == StatusCode::NO_CONTENT
            || head.status == StatusCode::PARTIAL_CONTENT
            || encoding == ContentEncoding::Identity);

        let body = match body.try_into_bytes() {
            Ok(body) => EncoderBody::Full { body },
            Err(body) => EncoderBody::Stream { body },
        };

        if should_encode {
            // wrap body only if encoder is feature-enabled
            if let Some(enc) = ContentEncoder::select(encoding) {
                update_head(encoding, head);

                return Encoder {
                    body,
                    encoder: Some(enc),
                    fut: None,
                    needs_flush: false,
                    eof: false,
                };
            }
        }

        Encoder {
            body,
            encoder: None,
            fut: None,
            needs_flush: false,
            eof: false,
        }
    }
}

pin_project! {
    #[project = EncoderBodyProj]
    enum EncoderBody<B> {
        None { body: body::None },
        Full { body: Bytes },
        Stream { #[pin] body: B },
    }
}

impl<B> MessageBody for EncoderBody<B>
where
    B: MessageBody,
{
    type Error = EncoderError;

    #[inline]
    fn size(&self) -> BodySize {
        match self {
            EncoderBody::None { body } => body.size(),
            EncoderBody::Full { body } => body.size(),
            EncoderBody::Stream { body } => body.size(),
        }
    }

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        match self.project() {
            EncoderBodyProj::None { body } => {
                Pin::new(body).poll_next(cx).map_err(|err| match err {})
            }
            EncoderBodyProj::Full { body } => {
                Pin::new(body).poll_next(cx).map_err(|err| match err {})
            }
            EncoderBodyProj::Stream { body } => body
                .poll_next(cx)
                .map_err(|err| EncoderError::Body(err.into())),
        }
    }

    #[inline]
    fn try_into_bytes(self) -> Result<Bytes, Self>
    where
        Self: Sized,
    {
        match self {
            EncoderBody::None { body } => Ok(body.try_into_bytes().unwrap()),
            EncoderBody::Full { body } => Ok(body.try_into_bytes().unwrap()),
            _ => Err(self),
        }
    }
}

impl<B> MessageBody for Encoder<B>
where
    B: MessageBody,
{
    type Error = EncoderError;

    #[inline]
    fn size(&self) -> BodySize {
        if self.encoder.is_some() {
            BodySize::Stream
        } else {
            self.body.size()
        }
    }

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        let mut this = self.project();

        loop {
            if *this.eof {
                return Poll::Ready(None);
            }

            if let Some(ref mut fut) = this.fut {
                let mut encoder = ready!(Pin::new(fut).poll(cx))
                    .map_err(|_| {
                        EncoderError::Io(io::Error::other(
                            "Blocking task was cancelled unexpectedly",
                        ))
                    })?
                    .map_err(EncoderError::Io)?;

                let chunk = encoder.take();
                *this.encoder = Some(encoder);
                this.fut.take();

                if !chunk.is_empty() {
                    return Poll::Ready(Some(Ok(chunk)));
                }
            }

            let result = match this.body.as_mut().poll_next(cx) {
                Poll::Ready(result) => result,

                Poll::Pending => {
                    if *this.needs_flush {
                        if let Some(encoder) = this.encoder.as_mut() {
                            // Release buffered content when the producer pauses.
                            encoder.flush().map_err(EncoderError::Io)?;
                            *this.needs_flush = false;

                            let chunk = encoder.take();

                            if !chunk.is_empty() {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                        }
                    }

                    return Poll::Pending;
                }
            };

            match result {
                Some(Err(err)) => return Poll::Ready(Some(Err(err))),

                Some(Ok(chunk)) => {
                    if let Some(mut encoder) = this.encoder.take() {
                        *this.needs_flush |= !chunk.is_empty();

                        if chunk.len() < MAX_CHUNK_SIZE_ENCODE_IN_PLACE
                            || encoder.is_buffered(chunk.len())
                        {
                            encoder.write(&chunk).map_err(EncoderError::Io)?;
                            let chunk = encoder.take();
                            *this.encoder = Some(encoder);

                            if !chunk.is_empty() {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                        } else {
                            *this.fut = Some(spawn_blocking(move || {
                                encoder.write(&chunk)?;
                                Ok(encoder)
                            }));
                        }
                    } else {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                }

                None => {
                    if let Some(encoder) = this.encoder.take() {
                        let chunk = encoder.finish().map_err(EncoderError::Io)?;

                        if chunk.is_empty() {
                            return Poll::Ready(None);
                        } else {
                            *this.eof = true;
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                    } else {
                        return Poll::Ready(None);
                    }
                }
            }
        }
    }

    #[inline]
    fn try_into_bytes(mut self) -> Result<Bytes, Self>
    where
        Self: Sized,
    {
        if self.encoder.is_some() {
            Err(self)
        } else {
            match self.body.try_into_bytes() {
                Ok(body) => Ok(body),
                Err(body) => {
                    self.body = body;
                    Err(self)
                }
            }
        }
    }
}

#[inline(never)]
fn update_head(encoding: ContentEncoding, head: &mut ResponseHead) {
    head.headers_mut()
        .insert(header::CONTENT_ENCODING, encoding.to_header_value());
    head.headers_mut()
        .append(header::VARY, HeaderValue::from_static("accept-encoding"));

    head.no_chunking(false);
}

enum ContentEncoder {
    #[cfg(feature = "compress-gzip")]
    Deflate(ZlibEncoder<Writer>),

    #[cfg(feature = "compress-gzip")]
    Gzip(GzEncoder<Writer>),

    #[cfg(feature = "compress-brotli")]
    Brotli(session::brotli::Encoder),

    #[cfg(feature = "compress-zstd")]
    Zstd(session::zstd::Encoder),
}

impl ContentEncoder {
    #[inline(never)]
    fn select(encoding: ContentEncoding) -> Option<Self> {
        match encoding {
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => Some(ContentEncoder::Deflate(ZlibEncoder::new(
                Writer::new(),
                flate2::Compression::fast(),
            ))),

            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => Some(ContentEncoder::Gzip(GzEncoder::new(
                Writer::new(),
                flate2::Compression::fast(),
            ))),

            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => {
                let mut encoder = session::brotli::Encoder::new();
                encoder.start().ok()?;
                Some(ContentEncoder::Brotli(encoder))
            }

            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => {
                let mut encoder = session::zstd::Encoder::new();
                encoder.start().ok()?;
                Some(ContentEncoder::Zstd(encoder))
            }

            _ => None,
        }
    }

    #[cfg_attr(
        not(any(feature = "compress-brotli", feature = "compress-zstd")),
        allow(unused_variables)
    )]
    fn is_buffered(&self, len: usize) -> bool {
        match *self {
            #[cfg(feature = "compress-brotli")]
            ContentEncoder::Brotli(ref encoder) => encoder.is_buffered(len),

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Deflate(_) | ContentEncoder::Gzip(_) => false,

            #[cfg(feature = "compress-zstd")]
            ContentEncoder::Zstd(ref encoder) => encoder.is_buffered(len),
        }
    }

    #[inline]
    pub(crate) fn take(&mut self) -> Bytes {
        match *self {
            #[cfg(feature = "compress-brotli")]
            ContentEncoder::Brotli(ref mut encoder) => encoder.get_mut().take(),

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Deflate(ref mut encoder) => encoder.get_mut().take(),

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Gzip(ref mut encoder) => encoder.get_mut().take(),

            #[cfg(feature = "compress-zstd")]
            ContentEncoder::Zstd(ref mut encoder) => encoder.get_mut().take(),
        }
    }

    fn flush(&mut self) -> Result<(), io::Error> {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentEncoder::Brotli(encoder) => encoder.flush(),

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Gzip(encoder) => encoder.flush(),

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Deflate(encoder) => encoder.flush(),

            #[cfg(feature = "compress-zstd")]
            ContentEncoder::Zstd(encoder) => encoder.flush(),
        }
    }

    fn finish(self) -> Result<Bytes, io::Error> {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentEncoder::Brotli(mut encoder) => {
                encoder.finish()?;
                let chunk = encoder.get_mut().take();
                encoder.recycle();
                Ok(chunk)
            }

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Gzip(encoder) => match encoder.finish() {
                Ok(writer) => Ok(writer.buf.freeze()),
                Err(err) => Err(err),
            },

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Deflate(encoder) => match encoder.finish() {
                Ok(writer) => Ok(writer.buf.freeze()),
                Err(err) => Err(err),
            },

            #[cfg(feature = "compress-zstd")]
            ContentEncoder::Zstd(mut encoder) => {
                encoder.finish()?;
                let chunk = encoder.get_mut().take();
                encoder.recycle();
                Ok(chunk)
            }
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<(), io::Error> {
        match *self {
            #[cfg(feature = "compress-brotli")]
            ContentEncoder::Brotli(ref mut encoder) => match encoder.write_all(data) {
                Ok(_) => Ok(()),
                Err(err) => {
                    trace!("Error encoding br data: {}", err);
                    Err(err)
                }
            },

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Gzip(ref mut encoder) => match encoder.write_all(data) {
                Ok(_) => Ok(()),
                Err(err) => {
                    trace!("Error encoding gzip data: {}", err);
                    Err(err)
                }
            },

            #[cfg(feature = "compress-gzip")]
            ContentEncoder::Deflate(ref mut encoder) => match encoder.write_all(data) {
                Ok(_) => Ok(()),
                Err(err) => {
                    trace!("Error encoding deflate data: {}", err);
                    Err(err)
                }
            },

            #[cfg(feature = "compress-zstd")]
            ContentEncoder::Zstd(ref mut encoder) => match encoder.write_all(data) {
                Ok(_) => Ok(()),
                Err(err) => {
                    trace!("Error encoding zstd data: {}", err);
                    Err(err)
                }
            },
        }
    }
}

/// Error returned while reading or compressing a response body.
#[derive(Debug, Display)]
#[non_exhaustive]
pub enum EncoderError {
    /// Wrapped body stream error.
    #[display("Body")]
    Body(Box<dyn StdError>),

    /// Generic I/O error.
    #[display("Io")]
    Io(io::Error),
}

impl_more::impl_error_enum! {
    EncoderError:
    Body(err) => &**err,
    Io(err) => err,
}

impl From<EncoderError> for crate::Error {
    fn from(err: EncoderError) -> Self {
        crate::Error::new_encoder().with_cause(err)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, future::poll_fn, io::Read as _};

    use super::*;

    const ENCODINGS: &[ContentEncoding] = &[
        #[cfg(feature = "compress-brotli")]
        ContentEncoding::Brotli,
        #[cfg(feature = "compress-gzip")]
        ContentEncoding::Gzip,
        #[cfg(feature = "compress-gzip")]
        ContentEncoding::Deflate,
        #[cfg(feature = "compress-zstd")]
        ContentEncoding::Zstd,
    ];

    struct TestBody {
        size: BodySize,
        chunks: VecDeque<Option<Bytes>>,
    }

    impl MessageBody for TestBody {
        type Error = Infallible;

        fn size(&self) -> BodySize {
            self.size
        }

        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Self::Error>>> {
            match self.chunks.pop_front() {
                Some(Some(chunk)) => Poll::Ready(Some(Ok(chunk))),
                Some(None) => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                None => Poll::Ready(None),
            }
        }
    }

    fn encoder<B: MessageBody>(encoding: ContentEncoding, body: B) -> Pin<Box<Encoder<B>>> {
        let mut head = ResponseHead::new(StatusCode::OK);
        let encoder = Encoder::response(encoding, &mut head, body);
        assert!(head.headers().contains_key(CONTENT_ENCODING));
        Box::pin(encoder)
    }

    async fn encode(encoding: ContentEncoding, body: impl MessageBody) -> Vec<u8> {
        let mut encoder = encoder(encoding, body);
        let mut output = Vec::new();

        while let Some(chunk) = poll_fn(|cx| encoder.as_mut().poll_next(cx)).await {
            output.extend_from_slice(&chunk.unwrap());
        }

        output
    }

    fn decode(encoding: ContentEncoding, data: &[u8]) -> (Vec<u8>, io::Result<usize>) {
        let mut output = Vec::new();

        let result = match encoding {
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => {
                brotli::Decompressor::new(data, 4096).read_to_end(&mut output)
            }
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => flate2::read::GzDecoder::new(data).read_to_end(&mut output),
            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => {
                flate2::read::ZlibDecoder::new(data).read_to_end(&mut output)
            }
            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => zstd::Decoder::new(data).unwrap().read_to_end(&mut output),
            _ => unreachable!(),
        };

        (output, result)
    }

    fn compressible_data(len: usize) -> Bytes {
        (0..len as u32)
            .flat_map(|i| (i.wrapping_mul(7919) % 1000).to_string().into_bytes())
            .take(len)
            .collect()
    }

    #[tokio::test(flavor = "local")]
    async fn output_is_decodable_by_reference_implementations() {
        for len in [1, 100, 10_000, 300_000] {
            let data = compressible_data(len);

            for &encoding in ENCODINGS {
                let (output, result) = decode(encoding, &encode(encoding, data.clone()).await);
                result.unwrap();
                assert!(output == data, "{encoding:?} should encode {len} bytes");

                for chunk_size in [100, 1000, 5000] {
                    let body = TestBody {
                        size: BodySize::Stream,
                        chunks: data
                            .chunks(chunk_size)
                            .map(|chunk| Some(data.slice_ref(chunk)))
                            .collect(),
                    };

                    let (output, result) = decode(encoding, &encode(encoding, body).await);
                    result.unwrap();
                    assert!(
                        output == data,
                        "{encoding:?} should encode {len} bytes from {chunk_size} byte chunks"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn inaccurate_body_size_does_not_affect_content() {
        let data = compressible_data(100_000);

        for &encoding in ENCODINGS {
            for size in [1, 10_000_000, u64::MAX] {
                let body = TestBody {
                    size: BodySize::Sized(size),
                    chunks: VecDeque::from([Some(data.clone())]),
                };

                let (output, result) = decode(encoding, &encode(encoding, body).await);
                result.unwrap();
                assert!(output == data, "{encoding:?} should ignore size {size}");
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn previous_bodies_do_not_affect_output() {
        for &encoding in ENCODINGS {
            for len in [100, 10_000, 300_000] {
                let data = compressible_data(len);
                let expected = encode(encoding, data.clone()).await;

                encode(encoding, data.slice(len / 2..)).await;
                let mut abandoned = encoder(
                    encoding,
                    TestBody {
                        size: BodySize::Stream,
                        chunks: VecDeque::from([Some(data.clone()), None]),
                    },
                );
                let _ = poll_fn(|cx| abandoned.as_mut().poll_next(cx)).await;
                drop(abandoned);

                assert!(
                    encode(encoding, data).await == expected,
                    "{encoding:?} should encode {len} bytes the same way again"
                );
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn pending_body_releases_buffered_content() {
        for &encoding in ENCODINGS {
            let mut encoder = encoder(
                encoding,
                TestBody {
                    size: BodySize::Stream,
                    chunks: VecDeque::from([
                        Some(Bytes::from_static(b"hello")),
                        None,
                        Some(Bytes::from_static(b" world")),
                    ]),
                },
            );
            let mut compressed = Vec::new();

            while decode(encoding, &compressed).0 != b"hello" {
                let chunk = poll_fn(|cx| encoder.as_mut().poll_next(cx)).await;
                compressed.extend_from_slice(&chunk.expect("content should be flushed").unwrap());
            }

            while let Some(chunk) = poll_fn(|cx| encoder.as_mut().poll_next(cx)).await {
                compressed.extend_from_slice(&chunk.unwrap());
            }

            let (output, result) = decode(encoding, &compressed);
            result.unwrap();
            assert_eq!(output, b"hello world");
        }
    }
}
