use std::{
    cmp, fmt,
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
};

use actix_web::{error::Error, web::Bytes};
use futures_core::{ready, Stream};
use pin_project_lite::pin_project;

use super::named::File;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ReadMode {
    Sync,
    Async,
}

pin_project! {
    /// Adapter to read a `std::file::File` in chunks.
    #[doc(hidden)]
    pub struct ChunkedReadFile<F, Fut> {
        size: u64,
        offset: u64,
        #[pin]
        state: ChunkedReadFileState<Fut>,
        counter: u64,
        callback: F,
        read_mode: ReadMode,
    }
}

pin_project! {
    #[project = ChunkedReadFileStateProj]
    #[project_replace = ChunkedReadFileStateProjReplace]
    enum ChunkedReadFileState<Fut> {
        File { file: File },
        Future { #[pin] fut: Fut },
        Done,
    }
}

impl<F, Fut> fmt::Debug for ChunkedReadFile<F, Fut> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChunkedReadFile")
    }
}

pub(crate) fn new_chunked_read(
    size: u64,
    offset: u64,
    file: File,
    read_mode_threshold: u64,
) -> impl Stream<Item = Result<Bytes, Error>> {
    ChunkedReadFile {
        size,
        offset,
        state: ChunkedReadFileState::File { file },
        counter: 0,
        callback: chunked_read_file_callback,
        read_mode: if size < read_mode_threshold {
            ReadMode::Sync
        } else {
            ReadMode::Async
        },
    }
}

fn chunked_read_file_callback_sync(
    mut file: File,
    offset: u64,
    max_bytes: usize,
) -> Result<(File, Bytes), io::Error> {
    use io::{Read as _, Seek as _};

    let mut buf = Vec::with_capacity(max_bytes);

    file.seek(io::SeekFrom::Start(offset))?;

    let n_bytes = file.by_ref().take(max_bytes as u64).read_to_end(&mut buf)?;

    if n_bytes == 0 {
        Err(io::Error::from(io::ErrorKind::UnexpectedEof))
    } else {
        Ok((file, Bytes::from(buf)))
    }
}

#[inline]
async fn chunked_read_file_callback(
    file: File,
    offset: u64,
    max_bytes: usize,
    read_mode: ReadMode,
) -> Result<(File, Bytes), Error> {
    let res = match read_mode {
        ReadMode::Sync => chunked_read_file_callback_sync(file, offset, max_bytes)?,
        ReadMode::Async => {
            actix_web::web::block(move || chunked_read_file_callback_sync(file, offset, max_bytes))
                .await??
        }
    };

    Ok(res)
}

impl<F, Fut> Stream for ChunkedReadFile<F, Fut>
where
    F: Fn(File, u64, usize, ReadMode) -> Fut,
    Fut: Future<Output = Result<(File, Bytes), Error>>,
{
    type Item = Result<Bytes, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.as_mut().project();
        match this.state.as_mut().project() {
            ChunkedReadFileStateProj::File { .. } => {
                // Use Done to move the file out. At EOF, leave the state as Done.
                let ChunkedReadFileStateProjReplace::File { file } = this
                    .state
                    .as_mut()
                    .project_replace(ChunkedReadFileState::Done)
                else {
                    unreachable!()
                };

                let size = *this.size;
                let offset = *this.offset;
                let counter = *this.counter;

                if size == counter {
                    return Poll::Ready(None);
                }

                let max_bytes = cmp::min(size.saturating_sub(counter), 65_536) as usize;
                let fut = (this.callback)(file, offset, max_bytes, *this.read_mode);

                this.state
                    .project_replace(ChunkedReadFileState::Future { fut });

                self.poll_next(cx)
            }
            ChunkedReadFileStateProj::Future { fut } => match ready!(fut.poll(cx)) {
                Ok((file, bytes)) => {
                    this.state
                        .project_replace(ChunkedReadFileState::File { file });

                    *this.offset += bytes.len() as u64;
                    *this.counter += bytes.len() as u64;

                    Poll::Ready(Some(Ok(bytes)))
                }
                Err(err) => {
                    this.state.project_replace(ChunkedReadFileState::Done);
                    Poll::Ready(Some(Err(err)))
                }
            },
            ChunkedReadFileStateProj::Done => Poll::Ready(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, io::Write as _, pin::pin};

    use tempfile::NamedTempFile;

    use super::*;

    async fn poll_once<S: Stream>(mut stream: Pin<&mut S>) -> Option<S::Item> {
        poll_fn(|cx| Pin::as_mut(&mut stream).poll_next(cx)).await
    }

    async fn assert_repoll_after_error_returns_none(read_mode_threshold: u64) {
        let tmp = NamedTempFile::new().unwrap();
        let file = tmp.reopen().unwrap();

        let mut stream = pin!(new_chunked_read(16, 0, file, read_mode_threshold));

        let err = poll_once(stream.as_mut())
            .await
            .expect("expected error item")
            .expect_err("expected read error on empty file");
        assert_eq!(
            err.as_error::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::UnexpectedEof),
        );

        assert!(poll_once(stream.as_mut()).await.is_none());
        assert!(poll_once(stream.as_mut()).await.is_none());
    }

    #[tokio::test]
    async fn repoll_after_error_sync_returns_none() {
        assert_repoll_after_error_returns_none(u64::MAX).await;
    }

    #[tokio::test]
    async fn repoll_after_error_async_returns_none() {
        assert_repoll_after_error_returns_none(0).await;
    }

    #[tokio::test]
    async fn normal_completion_and_empty_repoll_return_none() {
        for read_mode_threshold in [u64::MAX, 0] {
            let mut tmp = NamedTempFile::new().unwrap();
            tmp.write_all(b"hello").unwrap();
            let file = tmp.reopen().unwrap();

            let mut stream = pin!(new_chunked_read(5, 0, file, read_mode_threshold));

            let chunk = poll_once(stream.as_mut())
                .await
                .expect("expected first chunk")
                .expect("expected Ok chunk");
            assert_eq!(chunk, Bytes::from_static(b"hello"));
            assert!(poll_once(stream.as_mut()).await.is_none());
            assert!(poll_once(stream.as_mut()).await.is_none());

            let empty_file = tmp.reopen().unwrap();
            let mut empty_stream = pin!(new_chunked_read(0, 0, empty_file, read_mode_threshold));
            assert!(poll_once(empty_stream.as_mut()).await.is_none());
            assert!(poll_once(empty_stream.as_mut()).await.is_none());
        }
    }
}
