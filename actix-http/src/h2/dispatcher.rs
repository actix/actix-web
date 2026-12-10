use std::{
    cmp,
    error::Error as StdError,
    future::Future,
    marker::PhantomData,
    net,
    pin::{pin, Pin},
    rc::Rc,
    task::{Context, Poll},
};

use actix_codec::{AsyncRead, AsyncWrite};
use actix_service::Service;
use actix_utils::future::poll_fn;
use bytes::{Bytes, BytesMut};
use futures_core::ready;
use pin_project_lite::pin_project;
use tokio::time::{sleep, Sleep};

use super::h2_crate::{
    self,
    server::{Connection, SendResponse},
    Ping, PingPong,
};
use crate::{
    body::{BodySize, BoxBody, MessageBody},
    config::{GracefulShutdownFuture, ServiceConfig},
    header::{
        HeaderName, HeaderValue, CONNECTION, CONTENT_LENGTH, DATE, TRANSFER_ENCODING, UPGRADE,
    },
    service::HttpFlow,
    Extensions, Method, OnConnectData, Payload, Request, Response, ResponseHead,
};

const CHUNK_SIZE: usize = 16_384;

pin_project! {
    /// Dispatcher for HTTP/2 protocol.
    pub struct Dispatcher<T, S, B, X, U> {
        flow: Rc<HttpFlow<S, X, U>>,
        connection: Connection<T, Bytes>,
        conn_data: Option<Rc<Extensions>>,
        config: ServiceConfig,
        peer_addr: Option<net::SocketAddr>,
        first_head_timer: Option<Pin<Box<Sleep>>>,
        ping_pong: Option<H2PingPong>,
        graceful_shutdown: Option<GracefulShutdownFuture>,
        _phantom: PhantomData<B>
    }
}

impl<T, S, B, X, U> Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) fn new(
        mut conn: Connection<T, Bytes>,
        flow: Rc<HttpFlow<S, X, U>>,
        config: ServiceConfig,
        peer_addr: Option<net::SocketAddr>,
        conn_data: OnConnectData,
        first_head_timer: Option<Pin<Box<Sleep>>>,
    ) -> Self {
        let ping_pong = config.keep_alive().duration().map(|dur| H2PingPong {
            timer: Box::pin(sleep(dur)),
            in_flight: false,
            ping_pong: conn.ping_pong().unwrap(),
        });

        let graceful_shutdown = config.graceful_shutdown();

        Self {
            flow,
            config,
            peer_addr,
            connection: conn,
            conn_data: conn_data.0.map(Rc::new),
            first_head_timer,
            ping_pong,
            graceful_shutdown,
            _phantom: PhantomData,
        }
    }

    /// Starts a graceful shutdown when the server shutdown signal is ready.
    fn poll_shutdown(&mut self, cx: &mut Context<'_>) {
        let shutdown = self
            .graceful_shutdown
            .as_mut()
            .is_some_and(|signal| signal.as_mut().poll(cx).is_ready());

        if shutdown {
            self.graceful_shutdown = None;

            // Sends GOAWAY, then a second GOAWAY with the last processed stream ID after a PING
            // round trip. `poll_accept` keeps driving in-flight streams and returns `None` once
            // they have all finished.
            self.connection.graceful_shutdown();
        }
    }
}

struct H2PingPong {
    /// Handle to send ping frames from the peer.
    ping_pong: PingPong,

    /// True when a ping has been sent and is waiting for a reply.
    in_flight: bool,

    /// Timeout for pong response.
    timer: Pin<Box<Sleep>>,
}

impl<T, S, B, X, U> Future for Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,

    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Future: 'static,
    S::Response: Into<Response<B>>,

    B: MessageBody,
{
    type Output = Result<(), crate::error::DispatchError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        this.poll_shutdown(cx);

        loop {
            match Pin::new(&mut this.connection)
                .poll_accept(cx)
                .map_err(super::map_h2_dispatch_err)?
            {
                Poll::Ready(Some((req, tx))) => {
                    this.first_head_timer = None;

                    let (parts, body) = req.into_parts();
                    let payload = crate::h2::Payload::new(body);
                    let pl = Payload::H2 { payload };
                    let mut req = Request::with_payload(pl);

                    let head = req.head_mut();
                    apply_request_parts(head, parts);
                    head.peer_addr = this.peer_addr;

                    let head_req = head.method == Method::HEAD;

                    req.conn_data.clone_from(&this.conn_data);

                    let fut = this.flow.service.call(req);
                    let config = this.config.clone();

                    // multiplex request handling with spawn task
                    tokio::task::spawn_local(async move {
                        // resolve service call and send response.
                        let res = match fut.await {
                            Ok(res) => handle_response(res.into(), tx, config, head_req).await,
                            Err(err) => {
                                let res: Response<BoxBody> = err.into();
                                handle_response(res, tx, config, head_req).await
                            }
                        };

                        // log error.
                        if let Err(err) = res {
                            match err {
                                DispatchError::SendResponse(err) => {
                                    tracing::trace!("Error sending response: {err:?}");
                                }
                                DispatchError::SendData(err) => {
                                    tracing::warn!("Send data error: {err:?}");
                                }
                                DispatchError::ResponseBody(err) => {
                                    tracing::error!("Response payload stream error: {err:?}");
                                }
                            }
                        }
                    });
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),

                Poll::Pending => {
                    if let Some(timer) = &mut this.first_head_timer {
                        if timer.as_mut().poll(cx).is_ready() {
                            return Poll::Ready(Err(
                                crate::error::DispatchError::SlowRequestTimeout,
                            ));
                        }
                    }

                    match this.ping_pong.as_mut() {
                        Some(ping_pong) => loop {
                            if ping_pong.in_flight {
                                // When there is an in-flight ping-pong, poll pong and keep-alive
                                // timer. On successful pong received, update keep-alive timer to
                                // determine the next timing of ping pong.
                                match ping_pong
                                    .ping_pong
                                    .poll_pong(cx)
                                    .map_err(super::map_h2_dispatch_err)?
                                {
                                    Poll::Ready(_) => {
                                        ping_pong.in_flight = false;

                                        let dead_line = this.config.keep_alive_deadline().unwrap();
                                        ping_pong.timer.as_mut().reset(dead_line.into());
                                    }
                                    Poll::Pending => {
                                        return ping_pong.timer.as_mut().poll(cx).map(|_| Ok(()));
                                    }
                                }
                            } else {
                                // When there is no in-flight ping-pong, keep-alive timer is used to
                                // wait for next timing of ping-pong. Therefore, at this point it serves
                                // as an interval instead.
                                ready!(ping_pong.timer.as_mut().poll(cx));

                                ping_pong
                                    .ping_pong
                                    .send_ping(Ping::opaque())
                                    .map_err(super::map_h2_dispatch_err)?;

                                let dead_line = this.config.keep_alive_deadline().unwrap();
                                ping_pong.timer.as_mut().reset(dead_line.into());

                                ping_pong.in_flight = true;
                            }
                        },
                        None => return Poll::Pending,
                    }
                }
            }
        }
    }
}

enum DispatchError {
    SendResponse(h2_crate::Error),
    SendData(h2_crate::Error),
    ResponseBody(Box<dyn StdError>),
}

async fn handle_response<B>(
    res: Response<B>,
    mut tx: SendResponse<Bytes>,
    config: ServiceConfig,
    head_req: bool,
) -> Result<(), DispatchError>
where
    B: MessageBody,
{
    let (res, body) = res.replace_body(());

    // prepare response.
    let mut size = body.size();
    let res = prepare_response(config, res.head(), &mut size);
    let eof_or_head = size.is_eof() || head_req;

    // send response head and return on eof.
    let mut stream = tx
        .send_response(res, eof_or_head)
        .map_err(DispatchError::SendResponse)?;

    if eof_or_head {
        return Ok(());
    }

    let mut body = pin!(body);

    // poll response body and send chunks to client
    while let Some(res) = poll_fn(|cx| body.as_mut().poll_next(cx)).await {
        let mut chunk = res.map_err(|err| DispatchError::ResponseBody(err.into()))?;

        'send: loop {
            let chunk_size = cmp::min(chunk.len(), CHUNK_SIZE);

            // reserve enough space and wait for stream ready.
            stream.reserve_capacity(chunk_size);

            match poll_fn(|cx| stream.poll_capacity(cx)).await {
                // No capacity left. drop body and return.
                None => return Ok(()),

                Some(Err(err)) => return Err(DispatchError::SendData(err)),

                Some(Ok(cap)) => {
                    // split chunk to writeable size and send to client
                    let len = chunk.len();
                    let bytes = chunk.split_to(cmp::min(len, cap));

                    stream
                        .send_data(bytes, false)
                        .map_err(DispatchError::SendData)?;

                    // Current chuck completely sent. break send loop and poll next one.
                    if chunk.is_empty() {
                        break 'send;
                    }
                }
            }
        }
    }

    // response body streaming finished. send end of stream and return.
    stream
        .send_data(Bytes::new(), true)
        .map_err(DispatchError::SendData)?;

    Ok(())
}

#[cfg(feature = "http2")]
fn apply_request_parts(head: &mut crate::RequestHead, parts: http::request::Parts) {
    head.uri = parts.uri;
    head.method = parts.method;
    head.version = parts.version;
    head.headers = parts.headers.into();
}

#[cfg(all(feature = "http2-next", not(feature = "http2")))]
fn apply_request_parts(head: &mut crate::RequestHead, parts: http_1::request::Parts) {
    apply_request_parts_next(head, parts);
}

#[cfg(any(
    all(feature = "http2-next", not(feature = "http2")),
    all(test, feature = "http2-next")
))]
fn apply_request_parts_next(head: &mut crate::RequestHead, parts: http_1::request::Parts) {
    head.uri = crate::Uri::try_from(parts.uri.to_string()).expect("valid HTTP URI");

    head.method = Method::from_bytes(parts.method.as_str().as_bytes()).expect("valid HTTP method");

    head.version = match parts.version {
        http_1::Version::HTTP_09 => crate::Version::HTTP_09,
        http_1::Version::HTTP_10 => crate::Version::HTTP_10,
        http_1::Version::HTTP_11 => crate::Version::HTTP_11,
        http_1::Version::HTTP_2 => crate::Version::HTTP_2,
        http_1::Version::HTTP_3 => crate::Version::HTTP_3,
        _ => crate::Version::HTTP_2,
    };

    let mut headers = crate::header::HeaderMap::with_capacity(parts.headers.len());
    let mut prev_name: Option<HeaderName> = None;

    for (name, value) in parts.headers {
        let name = match name {
            Some(name) => {
                let converted = HeaderName::from_bytes(name.as_str().as_bytes())
                    .expect("valid HTTP header name");
                prev_name = Some(converted.clone());
                converted
            }
            None => prev_name
                .clone()
                .expect("HeaderMap::into_iter yields Some before None"),
        };

        let mut converted_value =
            HeaderValue::from_bytes(value.as_bytes()).expect("valid HTTP header value");

        if value.is_sensitive() {
            converted_value.set_sensitive(true);
        }

        headers.append(name, converted_value);
    }

    head.headers = headers;
}

#[cfg(feature = "http2")]
fn prepare_response(
    config: ServiceConfig,
    head: &ResponseHead,
    size: &mut BodySize,
) -> http::Response<()> {
    let mut has_date = false;
    let mut skip_len = size != &BodySize::Stream;

    let mut res = http::Response::new(());
    *res.status_mut() = head.status;
    *res.version_mut() = http::Version::HTTP_2;

    // Content length
    match head.status {
        http::StatusCode::NO_CONTENT
        | http::StatusCode::CONTINUE
        | http::StatusCode::PROCESSING => *size = BodySize::None,
        http::StatusCode::SWITCHING_PROTOCOLS => {
            skip_len = true;
            *size = BodySize::Stream;
        }
        _ => {}
    }

    match size {
        BodySize::None | BodySize::Stream => {}

        BodySize::Sized(0) => {
            #[allow(clippy::declare_interior_mutable_const)]
            const HV_ZERO: HeaderValue = HeaderValue::from_static("0");
            res.headers_mut().insert(CONTENT_LENGTH, HV_ZERO);
        }

        BodySize::Sized(len) => {
            let mut buf = itoa::Buffer::new();

            res.headers_mut().insert(
                CONTENT_LENGTH,
                HeaderValue::from_str(buf.format(*len)).unwrap(),
            );
        }
    };

    // copy headers
    for (key, value) in head.headers.iter() {
        match key {
            // omit HTTP/1.x only headers according to:
            // https://www.rfc-editor.org/info/rfc7540/#section-8.1.2.2
            &CONNECTION | &TRANSFER_ENCODING | &UPGRADE => continue,

            &CONTENT_LENGTH if skip_len => continue,
            &DATE => has_date = true,

            // omit HTTP/1.x only headers according to:
            // https://www.rfc-editor.org/info/rfc7540/#section-8.1.2.2
            hdr if hdr == HeaderName::from_static("keep-alive")
                || hdr == HeaderName::from_static("proxy-connection") =>
            {
                continue
            }

            _ => {}
        }

        res.headers_mut().append(key, value.clone());
    }

    // set date header
    if !has_date {
        let mut bytes = BytesMut::with_capacity(29);
        config.write_date_header_value(&mut bytes);
        res.headers_mut().insert(
            DATE,
            // SAFETY: serialized date-times are known ASCII strings
            unsafe { HeaderValue::from_maybe_shared_unchecked(bytes.freeze()) },
        );
    }

    res
}

#[cfg(all(feature = "http2-next", not(feature = "http2")))]
fn prepare_response(
    config: ServiceConfig,
    head: &ResponseHead,
    size: &mut BodySize,
) -> http_1::Response<()> {
    prepare_response_next(config, head, size)
}

#[cfg(any(
    all(feature = "http2-next", not(feature = "http2")),
    all(test, feature = "http2-next")
))]
fn prepare_response_next(
    config: ServiceConfig,
    head: &ResponseHead,
    size: &mut BodySize,
) -> http_1::Response<()> {
    let mut has_date = false;
    let mut skip_len = size != &BodySize::Stream;

    let mut res = http_1::Response::new(());
    *res.status_mut() =
        http_1::StatusCode::from_u16(head.status.as_u16()).expect("valid HTTP status code");
    *res.version_mut() = http_1::Version::HTTP_2;

    // Content length
    match head.status {
        http::StatusCode::NO_CONTENT
        | http::StatusCode::CONTINUE
        | http::StatusCode::PROCESSING => *size = BodySize::None,
        http::StatusCode::SWITCHING_PROTOCOLS => {
            skip_len = true;
            *size = BodySize::Stream;
        }
        _ => {}
    }

    match size {
        BodySize::None | BodySize::Stream => {}

        BodySize::Sized(0) => {
            #[allow(clippy::declare_interior_mutable_const)]
            const HV_ZERO: http_1::HeaderValue = http_1::HeaderValue::from_static("0");
            res.headers_mut()
                .insert(http_1::header::CONTENT_LENGTH, HV_ZERO);
        }

        BodySize::Sized(len) => {
            let mut buf = itoa::Buffer::new();

            res.headers_mut().insert(
                http_1::header::CONTENT_LENGTH,
                http_1::HeaderValue::from_str(buf.format(*len)).unwrap(),
            );
        }
    };

    // copy headers
    for (key, value) in head.headers.iter() {
        match key {
            // omit HTTP/1.x only headers according to:
            // https://www.rfc-editor.org/info/rfc7540/#section-8.1.2.2
            &CONNECTION | &TRANSFER_ENCODING | &UPGRADE => continue,

            &CONTENT_LENGTH if skip_len => continue,
            &DATE => has_date = true,

            // omit HTTP/1.x only headers according to:
            // https://www.rfc-editor.org/info/rfc7540/#section-8.1.2.2
            hdr if hdr == HeaderName::from_static("keep-alive")
                || hdr == HeaderName::from_static("proxy-connection") =>
            {
                continue
            }

            _ => {}
        }

        let name = http_1::header::HeaderName::from_bytes(key.as_str().as_bytes())
            .expect("valid HTTP header name");
        let mut val =
            http_1::HeaderValue::from_bytes(value.as_bytes()).expect("valid HTTP header value");

        if value.is_sensitive() {
            val.set_sensitive(true);
        }

        res.headers_mut().append(name, val);
    }

    // set date header
    if !has_date {
        let mut bytes = BytesMut::with_capacity(29);
        config.write_date_header_value(&mut bytes);
        res.headers_mut().insert(
            http_1::header::DATE,
            // SAFETY: serialized date-times are known ASCII strings
            unsafe { http_1::HeaderValue::from_maybe_shared_unchecked(bytes.freeze()) },
        );
    }

    res
}

#[cfg(all(test, feature = "http2-next"))]
mod tests {
    use super::*;

    #[test]
    fn apply_request_parts_next_preserves_head_and_multivalue_headers() {
        let mut sensitive = http_1::HeaderValue::from_static("secret-token");
        sensitive.set_sensitive(true);

        let req = http_1::Request::builder()
            .method(http_1::Method::POST)
            .uri("/items/42?sort=asc")
            .version(http_1::Version::HTTP_2)
            .header("x-multi", "first")
            .header("x-multi", "second")
            .header("authorization", sensitive)
            .body(())
            .unwrap();

        let (parts, ()) = req.into_parts();
        let mut head = crate::RequestHead::default();

        apply_request_parts_next(&mut head, parts);

        assert_eq!(head.method, Method::POST);
        assert_eq!(head.uri, "/items/42?sort=asc");
        assert_eq!(head.version, crate::Version::HTTP_2);

        let values: Vec<&str> = head
            .headers
            .get_all("x-multi")
            .map(|val| val.to_str().unwrap())
            .collect();
        assert_eq!(values, vec!["first", "second"]);

        let auth = head.headers.get("authorization").unwrap();
        assert_eq!(auth, "secret-token");
        assert!(auth.is_sensitive());
    }

    #[tokio::test(flavor = "local")]
    async fn prepare_response_next_strips_hop_by_hop_and_sets_content_length_and_date() {
        let config = ServiceConfig::default();
        let mut head = ResponseHead::new(crate::StatusCode::CREATED);

        head.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        head.headers_mut()
            .insert(TRANSFER_ENCODING, HeaderValue::from_static("chunked"));
        head.headers_mut()
            .insert(UPGRADE, HeaderValue::from_static("h2c"));
        head.headers_mut().insert(
            HeaderName::from_static("keep-alive"),
            HeaderValue::from_static("timeout=5"),
        );
        head.headers_mut().insert(
            HeaderName::from_static("proxy-connection"),
            HeaderValue::from_static("keep-alive"),
        );
        head.headers_mut().append(
            HeaderName::from_static("set-cookie"),
            HeaderValue::from_static("a=1"),
        );
        head.headers_mut().append(
            HeaderName::from_static("set-cookie"),
            HeaderValue::from_static("b=2"),
        );

        let mut size = BodySize::Sized(12);
        let res = prepare_response_next(config, &head, &mut size);

        assert_eq!(res.status(), http_1::StatusCode::CREATED);
        assert_eq!(res.version(), http_1::Version::HTTP_2);
        assert_eq!(
            res.headers().get(http_1::header::CONTENT_LENGTH).unwrap(),
            "12"
        );
        assert!(res.headers().contains_key(http_1::header::DATE));
        assert!(!res.headers().contains_key(http_1::header::CONNECTION));
        assert!(!res
            .headers()
            .contains_key(http_1::header::TRANSFER_ENCODING));
        assert!(!res.headers().contains_key(http_1::header::UPGRADE));
        assert!(!res.headers().contains_key("keep-alive"));
        assert!(!res.headers().contains_key("proxy-connection"));

        let cookies: Vec<&str> = res
            .headers()
            .get_all(http_1::header::SET_COOKIE)
            .iter()
            .map(|val| val.to_str().unwrap())
            .collect();
        assert_eq!(cookies, vec!["a=1", "b=2"]);
    }

    #[tokio::test(flavor = "local")]
    async fn prepare_response_next_no_content_clears_body_size() {
        let config = ServiceConfig::default();
        let head = ResponseHead::new(crate::StatusCode::NO_CONTENT);
        let mut size = BodySize::Sized(5);

        let res = prepare_response_next(config, &head, &mut size);

        assert_eq!(res.status(), http_1::StatusCode::NO_CONTENT);
        assert_eq!(size, BodySize::None);
        assert!(!res.headers().contains_key(http_1::header::CONTENT_LENGTH));
    }
}
