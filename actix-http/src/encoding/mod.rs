//! Streaming compression and decompression of HTTP bodies.
//!
//! [`Decoder`] decompresses a payload stream using a given content encoding or the
//! `Content-Encoding` header. [`Encoder`] compresses a response body and updates its response head.
//! The caller is responsible for choosing a response encoding acceptable to the client.
//!
//! # Supported Encodings
//!
//! Supports a subset of the encodings in the [IANA HTTP Content Coding Registry]. Codec support is
//! controlled by crate features:
//!
//! - `compress-brotli`: Brotli (`br`).
//! - `compress-gzip`: Gzip (`gzip`) and zlib-wrapped DEFLATE (`deflate`).
//! - `compress-zstd`: Zstandard (`zstd`).
//!
//! This module is available when at least one of these features is enabled. Identity encoding and
//! encodings whose feature is disabled pass through without compression or decompression.
//!
//! [IANA HTTP Content Coding Registry]: https://www.iana.org/assignments/http-parameters/http-parameters.xhtml#content-coding
//!
//! # Streaming
//!
//! Bodies are processed as they are polled. Output chunk boundaries can differ from input chunk
//! boundaries. Larger chunks are processed on Tokio's blocking thread pool, so poll these adapters
//! within a Tokio runtime.

use std::io;
#[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
use std::mem::MaybeUninit;

use bytes::{Bytes, BytesMut};

mod decoder;
mod encoder;
#[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
mod session;

pub use self::{decoder::Decoder, encoder::Encoder};

/// Special-purpose writer for streaming (de-)compression and tracking size limits.
///
/// Pre-allocates 8KiB of capacity.
struct Writer {
    buf: BytesMut,

    /// When limit set, number of allowed bytes remaining.
    remaining: Option<usize>,

    #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
    last_len: usize,
}

impl Writer {
    const CAPACITY: usize = 8192;

    fn new() -> Writer {
        Writer {
            buf: BytesMut::with_capacity(Self::CAPACITY),
            remaining: None,
            #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
            last_len: 0,
        }
    }

    fn set_limit(&mut self, limit: usize) {
        self.remaining = Some(limit);
    }

    fn take(&mut self) -> Bytes {
        if self.buf.is_empty() {
            return Bytes::new();
        }

        #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
        {
            self.last_len = self.buf.len();
        }

        self.buf.split().freeze()
    }

    fn consume_limit(&mut self, len: usize) -> io::Result<()> {
        if let Some(remaining) = &mut self.remaining {
            if len > *remaining {
                *remaining = 0;
                return Err(io::ErrorKind::FileTooLarge.into());
            }

            *remaining -= len;
        }

        Ok(())
    }
}

#[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
impl Writer {
    fn spare_capacity_mut(&mut self, expect_chunk: bool, max_len: usize) -> &mut [MaybeUninit<u8>] {
        const MIN_SPARE_CAPACITY: usize = 1024;
        const MAX_GROWTH: usize = 1024 * 1024;

        let len = self.buf.len();
        let max_spare = max_len - len;

        let (min_spare, growth) = match len {
            0 if expect_chunk => (self.last_len, self.last_len),
            _ => (0, len * 3),
        };

        if self.buf.capacity() - len < min_spare.max(MIN_SPARE_CAPACITY).min(max_spare) {
            let growth = growth.clamp(Self::CAPACITY, MAX_GROWTH).min(max_spare);
            self.buf.reserve(growth);
        }

        let spare = self.buf.spare_capacity_mut();
        let max_spare = match self.remaining {
            Some(remaining) => max_spare.min(remaining.saturating_add(1)),
            None => max_spare,
        };
        let len = spare.len().min(max_spare);

        &mut spare[..len]
    }

    /// # Safety
    ///
    /// The first `len` bytes of [`spare_capacity_mut()`](Self::spare_capacity_mut) must be
    /// initialized.
    unsafe fn advance(&mut self, len: usize) -> io::Result<()> {
        self.consume_limit(len)?;

        // SAFETY: The caller guarantees that these bytes are within capacity and are initialized.
        unsafe { self.buf.set_len(self.buf.len() + len) };

        Ok(())
    }
}

impl io::Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.consume_limit(buf.len())?;
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::Writer;

    #[test]
    fn writer_rejects_overflow_without_copying() {
        let mut writer = Writer::new();
        writer.set_limit(3);
        writer.write_all(b"ab").unwrap();
        assert!(writer.write_all(b"cdef").is_err());

        assert_eq!(writer.take().as_ref(), b"ab");

        assert!(writer.write_all(b"more output").is_err());
        assert!(writer.take().is_empty());
    }

    #[test]
    fn writer_zero_limit_rejects_output() {
        let mut writer = Writer::new();
        writer.set_limit(0);
        assert!(writer.write_all(b"ab").is_err());

        assert!(writer.take().is_empty());
    }

    #[test]
    fn taking_output_does_not_reset_limit() {
        let mut writer = Writer::new();
        writer.set_limit(3);
        writer.write_all(b"ab").unwrap();
        assert_eq!(writer.take().as_ref(), b"ab");

        writer.write_all(b"c").unwrap();
        assert!(writer.write_all(b"d").is_err());
        assert_eq!(writer.take().as_ref(), b"c");
    }

    #[test]
    fn writer_max_limit_does_not_wrap() {
        let mut writer = Writer::new();
        writer.set_limit(usize::MAX);
        writer.write_all(b"abc").unwrap();

        assert_eq!(writer.take().as_ref(), b"abc");
    }

    #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
    #[test]
    fn spare_capacity_is_bounded_by_limit() {
        fn fill(writer: &mut Writer, len: usize) -> std::io::Result<()> {
            writer.spare_capacity_mut(true, usize::MAX)[..len]
                .fill(std::mem::MaybeUninit::new(b'a'));
            // SAFETY: The first `len` bytes were initialized above.
            unsafe { writer.advance(len) }
        }

        let mut writer = Writer::new();
        assert_eq!(
            writer.spare_capacity_mut(true, usize::MAX).len(),
            Writer::CAPACITY
        );

        writer.set_limit(3);
        assert_eq!(writer.spare_capacity_mut(true, usize::MAX).len(), 4);
        fill(&mut writer, 2).unwrap();
        assert_eq!(writer.spare_capacity_mut(true, usize::MAX).len(), 2);
        assert!(fill(&mut writer, 2).is_err());
        assert_eq!(writer.take().as_ref(), b"aa");

        assert_eq!(writer.spare_capacity_mut(true, usize::MAX).len(), 1);
        assert!(fill(&mut writer, 1).is_err());
        assert!(writer.take().is_empty());
    }

    #[cfg(any(feature = "compress-brotli", feature = "compress-zstd"))]
    #[test]
    fn spare_capacity_is_bounded_by_max_len() {
        let mut writer = Writer::new();
        assert_eq!(writer.spare_capacity_mut(true, 10).len(), 10);

        writer.write_all(b"abc").unwrap();
        assert_eq!(writer.spare_capacity_mut(true, 10).len(), 7);

        writer.write_all(&[0; 20_000]).unwrap();
        assert_eq!(writer.spare_capacity_mut(true, 20_004).len(), 1);
    }

    #[test]
    fn writer_is_unlimited_by_default() {
        let mut writer = Writer::new();
        let data = vec![0; 1024 * 1024];
        writer.write_all(&data).unwrap();

        assert_eq!(writer.take().as_ref(), data);
    }
}
