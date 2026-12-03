use std::{future::Future, pin::pin};

use actix_http::{
    body::{BodySize, MessageBody},
    header::HeaderMap,
    Payload, RequestHeadType, ResponseHead,
};
use actix_utils::future::poll_fn;
use bytes::Bytes;
#[cfg(feature = "http2")]
use h2 as backend;
#[cfg(not(feature = "http2"))]
use h2_04 as backend;
#[cfg(feature = "http2")]
use http as wire;
use http::{
    header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING},
    Method,
};
#[cfg(not(feature = "http2"))]
use http_1 as wire;
use log::trace;
use wire::{header::HeaderValue, request::Request, Version};

pub(super) use self::backend::client::{Connection, SendRequest};
use self::backend::{client::Builder, SendStream};
use super::{
    config::ConnectorConfig,
    connection::{ConnectionIo, H2Connection},
    error::{ConnectError, SendRequestError},
};
use crate::BoxError;

#[cfg(feature = "http2")]
pub(super) fn connect_error(err: backend::Error) -> ConnectError {
    ConnectError::H2(err)
}

#[cfg(not(feature = "http2"))]
pub(super) fn connect_error(err: backend::Error) -> ConnectError {
    ConnectError::Http2(actix_http::error::Http2Error::__from_backend(err))
}

#[cfg(feature = "http2")]
fn send_error(err: backend::Error) -> SendRequestError {
    SendRequestError::H2(err)
}

#[cfg(not(feature = "http2"))]
fn send_error(err: backend::Error) -> SendRequestError {
    SendRequestError::Http2(actix_http::error::Http2Error::__from_backend(err))
}

pub(super) fn empty_request() -> Request<()> {
    Request::new(())
}

#[cfg(feature = "http2")]
fn request_head(head: &RequestHeadType) -> Result<Request<()>, SendRequestError> {
    let mut req = Request::new(());
    *req.uri_mut() = head.as_ref().uri.clone();
    *req.method_mut() = head.as_ref().method.clone();
    *req.version_mut() = Version::HTTP_2;
    Ok(req)
}

#[cfg(not(feature = "http2"))]
fn request_head(head: &RequestHeadType) -> Result<Request<()>, SendRequestError> {
    let mut req = Request::new(());
    *req.uri_mut() = head
        .as_ref()
        .uri
        .to_string()
        .parse()
        .map_err(|err: wire::uri::InvalidUri| conversion_error(err))?;
    *req.method_mut() = head
        .as_ref()
        .method
        .as_str()
        .parse()
        .map_err(|err: wire::method::InvalidMethod| conversion_error(err))?;
    *req.version_mut() = Version::HTTP_2;
    Ok(req)
}

#[cfg(not(feature = "http2"))]
fn conversion_error<E: Into<BoxError>>(err: E) -> SendRequestError {
    SendRequestError::Custom(err.into(), Box::new("HTTP/2 message conversion"))
}

#[cfg(feature = "http2")]
fn append_header(
    headers: &mut wire::HeaderMap,
    key: &http::header::HeaderName,
    value: &http::header::HeaderValue,
) -> Result<(), SendRequestError> {
    headers.append(key, value.clone());
    Ok(())
}

#[cfg(not(feature = "http2"))]
fn append_header(
    headers: &mut wire::HeaderMap,
    key: &http::header::HeaderName,
    value: &http::header::HeaderValue,
) -> Result<(), SendRequestError> {
    let name =
        wire::header::HeaderName::from_bytes(key.as_str().as_bytes()).map_err(conversion_error)?;
    let mut converted =
        wire::header::HeaderValue::from_bytes(value.as_bytes()).map_err(conversion_error)?;
    converted.set_sensitive(value.is_sensitive());
    headers.append(name, converted);
    Ok(())
}

#[cfg(feature = "http2")]
fn response_head(
    parts: wire::response::Parts,
    body: backend::RecvStream,
    head_req: bool,
) -> Result<(ResponseHead, Payload), SendRequestError> {
    let payload = if head_req { Payload::None } else { body.into() };

    let mut head = ResponseHead::new(parts.status);
    head.version = parts.version;
    head.headers = parts.headers.into();
    Ok((head, payload))
}

#[cfg(not(feature = "http2"))]
fn response_head(
    parts: wire::response::Parts,
    body: backend::RecvStream,
    head_req: bool,
) -> Result<(ResponseHead, Payload), SendRequestError> {
    let payload = if head_req {
        Payload::None
    } else {
        Payload::Stream {
            payload: Box::pin(Http2Body { stream: body }) as actix_http::BoxedPayloadStream,
        }
    };

    let status = http::StatusCode::from_u16(parts.status.as_u16()).map_err(conversion_error)?;
    let mut head = ResponseHead::new(status);
    head.version = http::Version::HTTP_2;

    for (name, value) in &parts.headers {
        let name = http::header::HeaderName::from_bytes(name.as_str().as_bytes())
            .map_err(conversion_error)?;
        let mut converted =
            http::header::HeaderValue::from_bytes(value.as_bytes()).map_err(conversion_error)?;
        converted.set_sensitive(value.is_sensitive());
        head.headers.append(name, converted);
    }

    Ok((head, payload))
}

#[cfg(not(feature = "http2"))]
struct Http2Body {
    stream: backend::RecvStream,
}

#[cfg(not(feature = "http2"))]
impl futures_core::Stream for Http2Body {
    type Item = Result<Bytes, actix_http::error::PayloadError>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;

        use actix_http::error::{Http2Error, PayloadError};

        let this = self.get_mut();

        match futures_core::ready!(this.stream.poll_data(cx)) {
            Some(Ok(chunk)) => match this.stream.flow_control().release_capacity(chunk.len()) {
                Ok(()) => Poll::Ready(Some(Ok(chunk))),
                Err(err) => Poll::Ready(Some(Err(PayloadError::Http2(
                    Http2Error::__from_backend(err),
                )))),
            },
            Some(Err(err)) => Poll::Ready(Some(Err(PayloadError::Http2(
                Http2Error::__from_backend(err),
            )))),
            None => Poll::Ready(None),
        }
    }
}

pub(crate) async fn send_request<Io, B>(
    mut io: H2Connection<Io>,
    head: RequestHeadType,
    body: B,
) -> Result<(ResponseHead, Payload), SendRequestError>
where
    Io: ConnectionIo,
    B: MessageBody,
    B::Error: Into<BoxError>,
{
    trace!("Sending client request: {:?} {:?}", head, body.size());

    let head_req = head.as_ref().method == Method::HEAD;
    let length = body.size();
    let eof = matches!(length, BodySize::None | BodySize::Sized(0));

    let mut req = request_head(&head)?;

    let mut skip_len = true;
    // let mut has_date = false;

    // Content length
    let _ = match length {
        BodySize::None => None,

        BodySize::Sized(0) => {
            #[allow(clippy::declare_interior_mutable_const)]
            const HV_ZERO: HeaderValue = HeaderValue::from_static("0");
            req.headers_mut()
                .insert(wire::header::CONTENT_LENGTH, HV_ZERO)
        }

        BodySize::Sized(len) => {
            let mut buf = itoa::Buffer::new();

            req.headers_mut().insert(
                wire::header::CONTENT_LENGTH,
                HeaderValue::from_str(buf.format(len)).unwrap(),
            )
        }

        BodySize::Stream => {
            skip_len = false;
            None
        }
    };

    // Extracting extra headers from RequestHeadType. HeaderMap::new() does not allocate.
    let (head, extra_headers) = match head {
        RequestHeadType::Owned(head) => (RequestHeadType::Owned(head), HeaderMap::new()),
        RequestHeadType::Rc(head, extra_headers) => (
            RequestHeadType::Rc(head, None),
            extra_headers.unwrap_or_else(HeaderMap::new),
        ),
    };

    // merging headers from head and extra headers.
    let headers = head
        .as_ref()
        .headers
        .iter()
        .filter(|(name, _)| !extra_headers.contains_key(*name))
        .chain(extra_headers.iter());

    // copy headers
    for (key, value) in headers {
        match *key {
            // TODO: consider skipping other headers according to:
            //       https://datatracker.ietf.org/doc/html/rfc7540#section-8.1.2.2
            // omit HTTP/1.x only headers
            CONNECTION | TRANSFER_ENCODING | HOST => continue,
            CONTENT_LENGTH if skip_len => continue,
            // DATE => has_date = true,
            _ => {}
        }
        append_header(req.headers_mut(), key, value)?;
    }

    let res = poll_fn(|cx| io.sender_mut().poll_ready(cx)).await;
    if let Err(err) = res {
        io.on_release(err.is_io() || err.is_go_away());
        return Err(send_error(err));
    }

    let resp = match io.sender_mut().send_request(req, eof) {
        Ok((fut, send)) => {
            io.on_release(false);

            if !eof {
                send_body(body, send).await?;
            }
            fut.await.map_err(send_error)?
        }
        Err(err) => {
            io.on_release(err.is_io() || err.is_go_away());
            return Err(send_error(err));
        }
    };

    let (parts, body) = resp.into_parts();
    response_head(parts, body, head_req)
}

async fn send_body<B>(body: B, mut send: SendStream<Bytes>) -> Result<(), SendRequestError>
where
    B: MessageBody,
    B::Error: Into<BoxError>,
{
    let mut buf = None;

    let mut body = pin!(body);

    loop {
        if buf.is_none() {
            match poll_fn(|cx| body.as_mut().poll_next(cx)).await {
                Some(Ok(b)) => {
                    send.reserve_capacity(b.len());
                    buf = Some(b);
                }
                Some(Err(err)) => return Err(SendRequestError::Body(err.into())),
                None => {
                    if let Err(err) = send.send_data(Bytes::new(), true) {
                        return Err(send_error(err));
                    }
                    send.reserve_capacity(0);
                    return Ok(());
                }
            }
        }

        match poll_fn(|cx| send.poll_capacity(cx)).await {
            None => return Ok(()),
            Some(Ok(cap)) => {
                let b = buf.as_mut().unwrap();
                let len = b.len();
                let bytes = b.split_to(std::cmp::min(cap, len));

                if let Err(err) = send.send_data(bytes, false) {
                    return Err(send_error(err));
                }
                if !b.is_empty() {
                    send.reserve_capacity(b.len());
                } else {
                    buf = None;
                }
                continue;
            }
            Some(Err(err)) => return Err(send_error(err)),
        }
    }
}

pub(crate) fn handshake<Io: ConnectionIo>(
    io: Io,
    config: &ConnectorConfig,
) -> impl Future<Output = Result<(SendRequest<Bytes>, Connection<Io, Bytes>), ConnectError>> {
    let mut builder = Builder::new();
    builder
        .initial_window_size(config.stream_window_size)
        .initial_connection_window_size(config.conn_window_size)
        .enable_push(false);
    async move { builder.handshake(io).await.map_err(connect_error) }
}
