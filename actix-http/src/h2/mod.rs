//! HTTP/2 protocol.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use actix_codec::{AsyncRead, AsyncWrite};
use bytes::Bytes;
use futures_core::{ready, Stream};
use h2::{
    server::{Builder, Connection, Handshake},
    RecvStream,
};
use tokio::time::{sleep_until, Sleep};

use crate::{
    config::ServiceConfig,
    error::{DispatchError, PayloadError},
};

mod dispatcher;
mod service;

#[cfg(feature = "experimental-http3")]
pub(crate) use self::dispatcher::prepare_response;
pub use self::{dispatcher::Dispatcher, service::H2Service};

/// HTTP/2 peer stream.
pub struct Payload {
    stream: RecvStream,
}

impl Payload {
    pub(crate) fn new(stream: RecvStream) -> Self {
        Self { stream }
    }
}

impl Stream for Payload {
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        match ready!(Pin::new(&mut this.stream).poll_data(cx)) {
            Some(Ok(chunk)) => {
                let len = chunk.len();

                match this.stream.flow_control().release_capacity(len) {
                    Ok(()) => Poll::Ready(Some(Ok(chunk))),
                    Err(err) => Poll::Ready(Some(Err(err.into()))),
                }
            }
            Some(Err(err)) => Poll::Ready(Some(Err(err.into()))),
            None => Poll::Ready(None),
        }
    }
}

pub(crate) fn handshake_with_timeout<T>(io: T, config: &ServiceConfig) -> HandshakeWithTimeout<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    let mut builder = Builder::new();
    builder
        .initial_window_size(config.h2_initial_window_size())
        .initial_connection_window_size(config.h2_initial_connection_window_size());

    if let Some(size) = config.h2_max_header_list_size() {
        builder.max_header_list_size(size);
    }

    if let Some(max) = config.h2_max_concurrent_streams() {
        builder.max_concurrent_streams(max);
    }

    HandshakeWithTimeout {
        handshake: builder.handshake(io),
        timer: config
            .client_request_deadline()
            .map(|deadline| Box::pin(sleep_until(deadline.into()))),
    }
}

pub(crate) struct HandshakeWithTimeout<T: AsyncRead + AsyncWrite + Unpin> {
    handshake: Handshake<T>,
    timer: Option<Pin<Box<Sleep>>>,
}

impl<T> Future for HandshakeWithTimeout<T>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    type Output = Result<(Connection<T, Bytes>, Option<Pin<Box<Sleep>>>), DispatchError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        match Pin::new(&mut this.handshake).poll(cx)? {
            // Keep the original deadline until the dispatcher receives the first request head.
            Poll::Ready(conn) => Poll::Ready(Ok((conn, this.timer.take()))),
            Poll::Pending => match this.timer.as_mut() {
                Some(timer) => {
                    ready!(timer.as_mut().poll(cx));
                    Poll::Ready(Err(DispatchError::SlowRequestTimeout))
                }
                None => Poll::Pending,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use h2::{client, Ping};
    use http::{HeaderName, HeaderValue, StatusCode};
    use static_assertions::assert_impl_all;
    use tokio::io::{duplex, DuplexStream};

    use super::*;
    use crate::ServiceConfigBuilder;

    assert_impl_all!(Payload: Unpin, Send, Sync);

    async fn connect(
        config: ServiceConfig,
    ) -> (
        client::SendRequest<Bytes>,
        client::Connection<DuplexStream, Bytes>,
    ) {
        let (client_io, server_io) = duplex(4096);

        actix_rt::spawn(async move {
            let (mut conn, _timer) = handshake_with_timeout(server_io, &config).await.unwrap();

            while let Some(Ok((_req, mut res))) = conn.accept().await {
                res.send_response(http::Response::new(()), true).unwrap();
            }
        });

        client::handshake(client_io).await.unwrap()
    }

    #[tokio::test(flavor = "local")]
    async fn max_concurrent_streams_is_advertised() {
        let config = ServiceConfigBuilder::new()
            .h2_max_concurrent_streams(Some(100))
            .build();

        let (_send, mut conn) = connect(config).await;
        let mut ping = conn.ping_pong().unwrap();

        // The server sends its initial SETTINGS before it acknowledges the ping.
        tokio::select! {
            result = &mut conn => panic!("Connection closed before PONG: {result:?}"),
            pong = ping.ping(Ping::opaque()) => pong.unwrap(),
        };

        assert_eq!(conn.max_concurrent_send_streams(), 100);
    }

    #[tokio::test(flavor = "local")]
    async fn max_header_list_size_is_enforced() {
        let config = ServiceConfigBuilder::new()
            .h2_max_header_list_size(Some(16 * 1024))
            .build();

        let (send, conn) = connect(config).await;
        actix_rt::spawn(conn);

        let mut send = send.ready().await.unwrap();
        let small = http::Request::get("http://localhost/").body(()).unwrap();
        let (res, _) = send.send_request(small, true).unwrap();

        assert_eq!(res.await.unwrap().status(), StatusCode::OK);

        let mut big = http::Request::get("http://localhost/").body(()).unwrap();

        for i in 0..20 {
            big.headers_mut().insert(
                HeaderName::try_from(format!("x-big-{i}")).unwrap(),
                HeaderValue::from_str(&"a".repeat(1024)).unwrap(),
            );
        }

        let mut send = send.ready().await.unwrap();
        let (res, _) = send.send_request(big, true).unwrap();

        assert_eq!(
            res.await.unwrap().status(),
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
        );
    }

    #[tokio::test(flavor = "local")]
    async fn h2_limits_are_unset_by_default() {
        let config = ServiceConfig::default();
        assert_eq!(config.h2_max_header_list_size(), None);
        assert_eq!(config.h2_max_concurrent_streams(), None);

        let config = ServiceConfigBuilder::new()
            .h2_max_header_list_size(Some(128 * 1024))
            .build();
        assert_eq!(config.h2_max_header_list_size(), Some(128 * 1024));
    }
}
