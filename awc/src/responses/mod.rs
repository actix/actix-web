use std::{
    future::Future,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use actix_http::{error::PayloadError, Payload};
use actix_rt::time::{sleep, Sleep};
use bytes::Bytes;
use futures_core::{ready, Stream};
use pin_project_lite::pin_project;

mod json_body;
mod read_body;
mod response;
mod response_body;

#[allow(deprecated)]
pub use self::response_body::{MessageBody, ResponseBody};
pub use self::{json_body::JsonBody, response::ClientResponse};

/// Default body size limit: 2 MiB
const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct IdleTimeout(Option<Pin<Box<IdleTimer>>>);

pin_project! {
    struct IdleTimer {
        duration: Duration,
        #[pin]
        sleep: Option<Sleep>,
    }
}

impl IdleTimeout {
    fn new(duration: Duration) -> Self {
        Self(Some(Box::pin(IdleTimer {
            duration,
            sleep: None,
        })))
    }

    fn poll_next<S>(
        &mut self,
        mut stream: Pin<&mut Payload<S>>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, PayloadError>>>
    where
        S: Stream<Item = Result<Bytes, PayloadError>>,
    {
        let Some(timer) = &mut self.0 else {
            return stream.poll_next(cx);
        };

        let mut timer = timer.as_mut().project();

        if let Poll::Ready(item) = stream.as_mut().poll_next(cx) {
            // This cancels the pending wake-up before the caller processes the chunk.
            timer.sleep.set(None);
            return Poll::Ready(item);
        }

        if timer.sleep.is_none() {
            timer.sleep.set(Some(sleep(*timer.duration)));
        }

        ready!(timer.sleep.as_pin_mut().unwrap().poll(cx));

        // Replacing the stalled body with an empty one prevents repeated timeout errors.
        stream.set(Payload::None);
        Poll::Ready(Some(Err(PayloadError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "Response body idle timeout",
        )))))
    }
}

/// Helper enum with reusable sleep passed from `SendClientResponse`.
///
/// See [`ClientResponse::_timeout`] for reason.
pub(crate) enum ResponseTimeout {
    Disabled(Option<Pin<Box<Sleep>>>),
    Enabled(Pin<Box<Sleep>>),
}

impl Default for ResponseTimeout {
    fn default() -> Self {
        Self::Disabled(None)
    }
}

impl ResponseTimeout {
    fn poll_timeout(&mut self, cx: &mut Context<'_>) -> Result<(), PayloadError> {
        match *self {
            Self::Enabled(ref mut timeout) => {
                if timeout.as_mut().poll(cx).is_ready() {
                    Err(PayloadError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Response Payload IO timed out",
                    )))
                } else {
                    Ok(())
                }
            }
            Self::Disabled(_) => Ok(()),
        }
    }
}
