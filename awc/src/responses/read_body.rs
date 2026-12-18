use std::{
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll},
};

use actix_http::{error::PayloadError, Payload};
use bytes::{Bytes, BytesMut};
use futures_core::{ready, Stream};
use pin_project_lite::pin_project;

use super::{ClientResponse, IdleTimeout, ResponseTimeout, DEFAULT_BODY_LIMIT};

pin_project! {
    pub(crate) struct ReadBody<S> {
        #[pin]
        stream: Payload<S>,
        timeout: ResponseTimeout,
        idle_timeout: IdleTimeout,
        buf: BytesMut,
        limit: usize,
    }
}

impl<S> ReadBody<S> {
    pub(crate) fn new(res: &mut ClientResponse<S>) -> Self {
        Self {
            stream: res.payload.take(),
            timeout: mem::take(&mut res.timeout),
            idle_timeout: mem::take(&mut res.idle_timeout),
            buf: BytesMut::new(),
            limit: DEFAULT_BODY_LIMIT,
        }
    }

    pub(super) fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
    }

    pub(super) fn exceeds_limit(&self, len: usize) -> bool {
        len > self.limit
    }
}

impl<S> Future for ReadBody<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    type Output = Result<Bytes, PayloadError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();

        this.timeout.poll_timeout(cx)?;

        while let Some(chunk) = ready!(this.idle_timeout.poll_next(this.stream.as_mut(), cx)?) {
            if (this.buf.len() + chunk.len()) > *this.limit {
                return Poll::Ready(Err(PayloadError::Overflow));
            }

            this.buf.extend_from_slice(&chunk);
        }

        Poll::Ready(Ok(this.buf.split().freeze()))
    }
}

#[cfg(test)]
mod tests {
    use static_assertions::assert_impl_all;

    use super::*;
    use crate::any_body::AnyBody;

    assert_impl_all!(ReadBody<()>: Unpin);
    assert_impl_all!(ReadBody<AnyBody>: Unpin);
}
