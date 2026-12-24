//! Stream decoders.

#[cfg(feature = "compress-gzip")]
use std::io::Write as _;
use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
#[cfg(feature = "compress-gzip")]
use flate2::write::{GzDecoder, ZlibDecoder};
use futures_core::{ready, Stream};
use pin_project_lite::pin_project;
use tokio::task::{spawn_blocking, JoinHandle};

#[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
use super::session;
#[cfg(feature = "compress-gzip")]
use super::Writer;
use crate::{
    error::PayloadError,
    header::{ContentEncoding, HeaderMap, CONTENT_ENCODING},
};

const MAX_CHUNK_SIZE_DECODE_IN_PLACE: usize = 2049;

pin_project! {
    /// Payload stream that decompresses chunks using a content encoding.
    ///
    /// Yields decoded [`Bytes`] as they become available. Errors from the underlying stream are
    /// passed through; decompression errors are returned as [`PayloadError::Io`].
    ///
    /// Exceeding the configured decoded byte limit returns [`PayloadError::Overflow`].
    ///
    /// See the [module-level docs](crate::encoding) for supported encodings and runtime requirements.
    pub struct Decoder<S> {
        decoder: Option<ContentDecoder>,
        #[pin]
        stream: S,
        eof: bool,
        fut: Option<JoinHandle<io::Result<(Decoded, ContentDecoder)>>>,
        rest: Option<Bytes>,
    }
}

impl<S> Decoder<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    /// Constructs a decoder with the given content encoding.
    ///
    /// If `encoding` is [`ContentEncoding::Identity`] or its codec feature is disabled, the stream
    /// is passed through unchanged.
    #[inline]
    pub fn new(stream: S, encoding: ContentEncoding) -> Decoder<S> {
        let decoder = match encoding {
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => {
                Some(ContentDecoder::Brotli(session::brotli::Decoder::new()))
            }

            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => Some(ContentDecoder::Deflate(Box::new(ZlibDecoder::new(
                Writer::new(),
            )))),

            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => Some(ContentDecoder::Gzip(Box::new(GzDecoder::new(
                Writer::new(),
            )))),

            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => Some(ContentDecoder::Zstd(session::zstd::Decoder::new())),

            _ => None,
        };

        Decoder {
            decoder,
            stream,
            fut: None,
            eof: false,
            rest: None,
        }
    }

    /// Set the maximum total number of decoded bytes.
    ///
    /// Decoding stops with [`PayloadError::Overflow`] if the limit is exceeded.
    ///
    /// Limit must be set before the stream is first polled.
    ///
    /// By default, decoded output is unlimited.
    pub fn limit(mut self, limit: usize) -> Self {
        if let Some(ref mut decoder) = self.decoder {
            decoder.set_limit(limit);
        }

        self
    }

    /// Constructs a decoder using the `Content-Encoding` header.
    ///
    /// If the header is missing, invalid, or unrecognized, the stream is passed through unchanged.
    /// A recognized encoding whose codec feature is disabled also passes through unchanged.
    ///
    /// Only a single encoding is supported. Comma-separated encoding lists are treated as
    /// unrecognized values. If there are multiple `Content-Encoding` header values, only the first
    /// is used.
    #[inline]
    pub fn from_headers(stream: S, headers: &HeaderMap) -> Decoder<S> {
        // check content-encoding
        let encoding = headers
            .get(&CONTENT_ENCODING)
            .and_then(|val| val.to_str().ok())
            .and_then(|x| x.parse().ok())
            .unwrap_or(ContentEncoding::Identity);

        Self::new(stream, encoding)
    }
}

impl<S> Stream for Decoder<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        loop {
            // Receive chunk and decoder state back from thread-offloaded decode task.
            if let Some(ref mut fut) = this.fut {
                let result = ready!(Pin::new(fut).poll(cx))
                    .map_err(|_| {
                        PayloadError::Io(io::Error::other(
                            "Blocking task was cancelled unexpectedly",
                        ))
                    })
                    .and_then(|result| result.map_err(from_decoder_error));

                // Offload task completed; throw away join handle.
                this.fut.take();

                let (decoded, decoder) = match result {
                    Ok(result) => result,
                    Err(err) => {
                        *this.eof = true;
                        return Poll::Ready(Some(Err(err)));
                    }
                };

                *this.decoder = Some(decoder);
                *this.rest = decoded.rest;

                if !decoded.output.is_empty() {
                    return Poll::Ready(Some(Ok(decoded.output)));
                }
            }

            if *this.eof {
                return Poll::Ready(None);
            }

            let chunk = match this.rest.take() {
                Some(rest) => Some(Ok(rest)),
                None => ready!(this.stream.as_mut().poll_next(cx)),
            };

            match chunk {
                Some(Err(err)) => return Poll::Ready(Some(Err(err))),

                Some(Ok(chunk)) => {
                    if let Some(mut decoder) = this.decoder.take() {
                        if chunk.len() < MAX_CHUNK_SIZE_DECODE_IN_PLACE {
                            let decoded = match decoder.feed_data(chunk) {
                                Ok(decoded) => decoded,
                                Err(err) => {
                                    *this.eof = true;
                                    return Poll::Ready(Some(Err(from_decoder_error(err))));
                                }
                            };

                            *this.decoder = Some(decoder);
                            *this.rest = decoded.rest;

                            if !decoded.output.is_empty() {
                                return Poll::Ready(Some(Ok(decoded.output)));
                            }
                        } else {
                            if let Err(err) = decoder.start() {
                                *this.eof = true;
                                return Poll::Ready(Some(Err(from_decoder_error(err))));
                            }

                            *this.fut = Some(spawn_blocking(move || {
                                let decoded = decoder.feed_data(chunk)?;
                                Ok((decoded, decoder))
                            }));
                        }

                        continue;
                    } else {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                }

                None => {
                    *this.eof = true;

                    return if let Some(decoder) = this.decoder.take() {
                        match decoder.feed_eof() {
                            Ok(Some(res)) => Poll::Ready(Some(Ok(res))),
                            Ok(None) => Poll::Ready(None),
                            Err(err) => Poll::Ready(Some(Err(from_decoder_error(err)))),
                        }
                    } else {
                        Poll::Ready(None)
                    };
                }
            }
        }
    }
}

fn from_decoder_error(err: io::Error) -> PayloadError {
    match err.kind() {
        io::ErrorKind::FileTooLarge => PayloadError::Overflow,
        _ => err.into(),
    }
}

pub(super) struct Decoded {
    pub(super) output: Bytes,
    pub(super) rest: Option<Bytes>,
}

#[cfg(feature = "compress-gzip")]
impl From<Bytes> for Decoded {
    fn from(output: Bytes) -> Self {
        Self { output, rest: None }
    }
}

enum ContentDecoder {
    #[cfg(feature = "compress-gzip")]
    Deflate(Box<ZlibDecoder<Writer>>),

    #[cfg(feature = "compress-gzip")]
    Gzip(Box<GzDecoder<Writer>>),

    #[cfg(feature = "compress-brotli")]
    Brotli(session::brotli::Decoder),

    #[cfg(feature = "compress-zstd")]
    Zstd(session::zstd::Decoder),
}

impl ContentDecoder {
    fn set_limit(&mut self, limit: usize) {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentDecoder::Brotli(ref mut decoder) => decoder.get_mut().set_limit(limit),

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Gzip(ref mut decoder) => decoder.get_mut().set_limit(limit),

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Deflate(ref mut decoder) => decoder.get_mut().set_limit(limit),

            #[cfg(feature = "compress-zstd")]
            ContentDecoder::Zstd(ref mut decoder) => decoder.get_mut().set_limit(limit),
        }
    }

    fn start(&mut self) -> io::Result<()> {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentDecoder::Brotli(decoder) => decoder.start(),

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Deflate(_) | ContentDecoder::Gzip(_) => Ok(()),

            #[cfg(feature = "compress-zstd")]
            ContentDecoder::Zstd(decoder) => decoder.start(),
        }
    }

    fn feed_eof(self) -> io::Result<Option<Bytes>> {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentDecoder::Brotli(mut decoder) => match decoder.finish_decoding() {
                Ok(()) => {
                    let b = decoder.get_mut().take();
                    decoder.recycle();

                    if !b.is_empty() {
                        Ok(Some(b))
                    } else {
                        Ok(None)
                    }
                }
                Err(err) => Err(err),
            },

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Gzip(mut decoder) => match decoder.try_finish() {
                Ok(_) => {
                    let b = decoder.get_mut().take();

                    if !b.is_empty() {
                        Ok(Some(b))
                    } else {
                        Ok(None)
                    }
                }
                Err(err) => Err(err),
            },

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Deflate(mut decoder) => match decoder.try_finish() {
                Ok(_) => {
                    let b = decoder.get_mut().take();
                    if !b.is_empty() {
                        Ok(Some(b))
                    } else {
                        Ok(None)
                    }
                }
                Err(err) => Err(err),
            },

            #[cfg(feature = "compress-zstd")]
            ContentDecoder::Zstd(mut decoder) => match decoder.finish_decoding() {
                Ok(_) => {
                    let b = decoder.get_mut().take();
                    decoder.recycle();

                    if !b.is_empty() {
                        Ok(Some(b))
                    } else {
                        Ok(None)
                    }
                }
                Err(err) => Err(err),
            },
        }
    }

    fn feed_data(&mut self, data: Bytes) -> io::Result<Decoded> {
        match self {
            #[cfg(feature = "compress-brotli")]
            ContentDecoder::Brotli(decoder) => decoder.decode(data),

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Gzip(decoder) => {
                decoder.write_all(&data)?;
                decoder.flush()?;
                Ok(decoder.get_mut().take().into())
            }

            #[cfg(feature = "compress-gzip")]
            ContentDecoder::Deflate(decoder) => {
                decoder.write_all(&data)?;
                decoder.flush()?;
                Ok(decoder.get_mut().take().into())
            }

            #[cfg(feature = "compress-zstd")]
            ContentDecoder::Zstd(decoder) => decoder.decode(data),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{stream, StreamExt as _};
    use rand::RngExt as _;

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

    #[cfg(feature = "compress-brotli")]
    #[tokio::test(flavor = "local")]
    async fn brotli_large_window_is_rejected() {
        let data = vec![b'a'; 4096];
        let params = brotli::enc::BrotliEncoderParams {
            large_window: true,
            lgwin: 25,
            ..Default::default()
        };
        let mut compressed = Vec::new();
        brotli::BrotliCompress(&mut &data[..], &mut compressed, &params).unwrap();

        assert_eq!(compressed[0], 0x11);

        let mut decoded = Vec::new();
        brotli::BrotliDecompress(&mut &compressed[..], &mut decoded).unwrap();
        assert_eq!(decoded, data);

        let stream = stream::iter([Ok(Bytes::from(compressed))]);
        let mut decoder = Decoder::new(stream, ContentEncoding::Brotli);

        assert!(matches!(
            decoder.next().await,
            Some(Err(PayloadError::Incomplete(Some(_))))
        ));
        assert!(decoder.next().await.is_none());
    }

    fn encode(data: &[u8], encoding: ContentEncoding) -> Bytes {
        match encoding {
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli => {
                use std::io::Write as _;

                let mut encoder = brotli::CompressorWriter::new(Vec::new(), 4096, 3, 22);
                encoder.write_all(data).unwrap();
                encoder.into_inner().into()
            }

            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Gzip => {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap().into()
            }

            #[cfg(feature = "compress-gzip")]
            ContentEncoding::Deflate => {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap().into()
            }

            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd => zstd::stream::encode_all(data, 3).unwrap().into(),

            ContentEncoding::Identity => Bytes::copy_from_slice(data),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn decoded_output_is_bounded() {
        let data = vec![b'a'; 1024 * 1024];

        for &encoding in ENCODINGS {
            let compressed = encode(&data, encoding);
            let stream = stream::iter([Ok(compressed)]);
            let mut decoder = Decoder::new(stream, encoding).limit(1024);

            assert!(
                matches!(decoder.next().await, Some(Err(PayloadError::Overflow))),
                "{encoding:?} should report overflow"
            );
            assert!(
                decoder.next().await.is_none(),
                "{encoding:?} should end after overflow"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn blocking_decode_reports_overflow() {
        let data_that_compresses_poorly = rand::rng()
            .sample_iter(rand::distr::StandardUniform)
            .take(65_536)
            .collect::<Vec<u8>>();

        for &encoding in ENCODINGS {
            let compressed = encode(&data_that_compresses_poorly, encoding);

            assert!(
                compressed.len() >= MAX_CHUNK_SIZE_DECODE_IN_PLACE,
                "{encoding:?} should use the blocking decode path"
            );

            let stream = stream::iter([Ok(compressed)]);
            let mut decoder = Decoder::new(stream, encoding).limit(1024);

            assert!(
                matches!(decoder.next().await, Some(Err(PayloadError::Overflow))),
                "{encoding:?} should report overflow"
            );
            assert!(
                decoder.next().await.is_none(),
                "{encoding:?} should end after overflow"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn decoded_output_at_limit_is_complete() {
        let data = vec![b'a'; 1024];

        for &encoding in ENCODINGS {
            let compressed = encode(&data, encoding);
            let stream = stream::iter(
                compressed
                    .chunks(8)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect::<Vec<_>>(),
            );

            let mut decoder = Decoder::new(stream, encoding).limit(data.len());
            let mut output = Vec::new();

            while let Some(chunk) = decoder.next().await {
                output.extend_from_slice(&chunk.unwrap());
            }

            assert_eq!(
                output, data,
                "{encoding:?} should decode the complete body at the limit"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn decoded_limit_applies_across_chunks() {
        let data = vec![b'a'; 1024 * 1024];

        for &encoding in ENCODINGS {
            let compressed = encode(&data, encoding);
            let chunks = compressed
                .chunks(16)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect::<Vec<_>>();

            let mut decoder = Decoder::new(stream::iter(chunks), encoding).limit(200_000);
            let mut size = 0;

            loop {
                match decoder.next().await {
                    Some(Ok(chunk)) => {
                        size += chunk.len();
                        assert!(
                            size <= 200_000,
                            "{encoding:?} should keep total decoded output within the limit"
                        );
                    }
                    Some(Err(PayloadError::Overflow)) => break,
                    result => panic!("{encoding:?} should report overflow, got {result:?}"),
                }
            }

            assert!(
                decoder.next().await.is_none(),
                "{encoding:?} should end after overflow"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn zero_decoded_limit_rejects_nonempty_body() {
        for &encoding in ENCODINGS {
            let compressed = encode(b"a", encoding);
            let mut decoder = Decoder::new(stream::iter([Ok(compressed)]), encoding).limit(0);
            assert!(
                matches!(decoder.next().await, Some(Err(PayloadError::Overflow))),
                "{encoding:?} should report overflow"
            );
        }
    }

    async fn decode(
        chunks: impl IntoIterator<Item = Bytes>,
        encoding: ContentEncoding,
    ) -> Result<Vec<u8>, PayloadError> {
        let stream = stream::iter(chunks.into_iter().map(Ok).collect::<Vec<_>>());
        let mut decoder = Decoder::new(stream, encoding);
        let mut output = Vec::new();

        while let Some(chunk) = decoder.next().await {
            output.extend_from_slice(&chunk?);
        }

        Ok(output)
    }

    fn compressible_data(len: usize) -> Vec<u8> {
        (0..len as u32)
            .flat_map(|i| (i.wrapping_mul(7919) % 1000).to_string().into_bytes())
            .take(len)
            .collect()
    }

    #[tokio::test(flavor = "local")]
    async fn decodes_reference_streams_split_at_any_size() {
        for len in [1, 100, 10_000, 300_000] {
            let data = compressible_data(len);

            for &encoding in ENCODINGS {
                let compressed = encode(&data, encoding);

                for chunk_size in [1, 7, 1000, 5000, usize::MAX] {
                    let chunks = compressed.chunks(chunk_size).map(Bytes::copy_from_slice);

                    assert!(
                        decode(chunks, encoding).await.unwrap() == data,
                        "{encoding:?} should decode {len} bytes from {chunk_size} byte chunks"
                    );
                }
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn truncated_body_is_rejected() {
        let data = compressible_data(100_000);

        for &encoding in ENCODINGS {
            let compressed = encode(&data, encoding);

            for len in [1, compressed.len() / 2, compressed.len() - 1] {
                assert!(
                    matches!(
                        decode([compressed.slice(..len)], encoding).await,
                        Err(PayloadError::Incomplete(Some(_)))
                    ),
                    "{encoding:?} should reject a body truncated to {len} bytes"
                );
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn trailing_data_is_rejected() {
        for &encoding in ENCODINGS {
            let compressed = encode(b"hello", encoding);
            let trailing = Bytes::from_static(b"trailing");
            let joined = Bytes::from([&compressed[..], &trailing[..]].concat());

            assert!(
                decode([joined], encoding).await.is_err(),
                "{encoding:?} should reject trailing data in the same chunk"
            );
            assert!(
                decode([compressed, trailing], encoding).await.is_err(),
                "{encoding:?} should reject trailing data in a later chunk"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn previous_bodies_do_not_affect_output() {
        let data = compressible_data(100_000);

        for &encoding in ENCODINGS {
            let compressed = encode(&data, encoding);
            let truncated = compressed.slice(..compressed.len() / 2);

            for _ in 0..3 {
                assert!(decode([compressed.clone()], encoding).await.unwrap() == data);
                assert!(decode([truncated.clone()], encoding).await.is_err());

                let stream = stream::iter([Ok(truncated.clone())]);
                assert!(Decoder::new(stream, encoding).next().await.is_some());
            }

            assert!(decode([compressed], encoding).await.unwrap() == data);
        }
    }

    #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
    #[tokio::test(flavor = "local")]
    async fn highly_compressed_body_is_decoded_in_multiple_chunks() {
        let data = vec![b'a'; 5_000_000];

        for encoding in [
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli,
            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd,
        ] {
            let compressed = encode(&data, encoding);
            assert!(compressed.len() < 1000);

            let mut decoder = Decoder::new(stream::iter([Ok(compressed)]), encoding);
            let mut output = Vec::new();

            while let Some(chunk) = decoder.next().await {
                let chunk = chunk.unwrap();
                assert!(!chunk.is_empty());
                assert!(chunk.len() <= 256 * 1024);
                output.extend_from_slice(&chunk);
            }

            assert!(output == data);
        }
    }

    #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
    #[tokio::test(flavor = "local")]
    async fn empty_body_is_accepted() {
        for encoding in [
            #[cfg(feature = "compress-brotli")]
            ContentEncoding::Brotli,
            #[cfg(feature = "compress-zstd")]
            ContentEncoding::Zstd,
        ] {
            assert_eq!(decode([], encoding).await.unwrap(), b"");
            assert_eq!(decode([Bytes::new()], encoding).await.unwrap(), b"");
        }
    }

    #[cfg(feature = "compress-zstd")]
    #[tokio::test(flavor = "local")]
    async fn zstd_concatenated_frames_are_decoded() {
        let first = encode(b"hello ", ContentEncoding::Zstd);
        let second = encode(b"world", ContentEncoding::Zstd);
        let joined = Bytes::from([&first[..], &second[..]].concat());

        for chunks in [vec![joined], vec![first, second]] {
            assert_eq!(
                decode(chunks, ContentEncoding::Zstd).await.unwrap(),
                b"hello world"
            );
        }
    }

    #[test]
    fn io_errors_are_not_classified_as_overflow() {
        assert!(matches!(
            from_decoder_error(io::Error::other("codec error")),
            PayloadError::Incomplete(Some(_))
        ));
    }
}
