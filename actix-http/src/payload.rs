use std::{
    mem,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_core::Stream;
use pin_project_lite::pin_project;

use crate::error::PayloadError;

/// A boxed payload stream.
pub type BoxedPayloadStream = Pin<Box<dyn Stream<Item = Result<Bytes, PayloadError>>>>;

#[doc(hidden)]
#[deprecated(since = "3.0.0", note = "Renamed to `BoxedPayloadStream`.")]
pub type PayloadStream = BoxedPayloadStream;

#[cfg(not(any(feature = "http2", feature = "http2-next")))]
pin_project! {
    /// A streaming payload.
    #[project = PayloadProj]
    pub enum Payload<S = BoxedPayloadStream> {
        None,
        H1 { payload: crate::h1::Payload },
        Stream { #[pin] payload: S },
    }
}

#[cfg(any(feature = "http2", feature = "http2-next"))]
pin_project! {
    /// A streaming payload.
    #[project = PayloadProj]
    pub enum Payload<S = BoxedPayloadStream> {
        None,
        H1 { payload: crate::h1::Payload },
        H2 { payload: crate::h2::Payload },
        Stream { #[pin] payload: S },
    }
}

impl_more::impl_enum_from!(<S> in crate::h1::Payload => Payload<S>::H1 { payload });
#[cfg(any(feature = "http2", feature = "http2-next"))]
impl_more::impl_enum_from!(<S> in crate::h2::Payload => Payload<S>::H2 { payload });
impl_more::impl_enum_from!(BoxedPayloadStream => Payload::Stream { payload });

impl<S> From<Bytes> for Payload<S> {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        let (_, mut pl) = crate::h1::Payload::create(true);
        pl.unread_data(bytes);
        self::Payload::from(pl)
    }
}

impl<S> From<Vec<u8>> for Payload<S> {
    #[inline]
    fn from(vec: Vec<u8>) -> Self {
        Payload::from(Bytes::from(vec))
    }
}

#[cfg(feature = "http2")]
impl<S> From<::h2::RecvStream> for Payload<S> {
    #[inline]
    fn from(stream: ::h2::RecvStream) -> Self {
        Payload::H2 {
            payload: crate::h2::Payload::new(stream),
        }
    }
}

impl<S> Payload<S> {
    /// Takes current payload and replaces it with `None` value.
    #[must_use]
    pub fn take(&mut self) -> Payload<S> {
        mem::replace(self, Payload::None)
    }
}

impl<S> Stream for Payload<S>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    type Item = Result<Bytes, PayloadError>;

    #[inline]
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.project() {
            PayloadProj::None => Poll::Ready(None),
            PayloadProj::H1 { payload } => Pin::new(payload).poll_next(cx),

            #[cfg(any(feature = "http2", feature = "http2-next"))]
            PayloadProj::H2 { payload } => Pin::new(payload).poll_next(cx),

            PayloadProj::Stream { payload } => payload.poll_next(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use static_assertions::{assert_impl_all, assert_not_impl_any};

    use super::*;

    assert_impl_all!(Payload: Unpin);
    assert_not_impl_any!(Payload: Send, Sync);
}
