//! HTTP/2 client requests.
//!
//! [`send_request()`] polls the response head and the upload together. If the response starts
//! first, the returned payload also drives the rest of the upload.

use std::{
    cell::RefCell,
    future::Future,
    io,
    pin::{pin, Pin},
    rc::Rc,
    task::{Context, Poll},
};

use actix_http::{
    body::{BodySize, MessageBody},
    error::PayloadError,
    header::HeaderMap,
    Payload, RequestHeadType, ResponseHead,
};
use actix_utils::future::poll_fn;
use bytes::Bytes;
use futures_core::{future::LocalBoxFuture, ready, Stream as _};
use futures_util::stream;
use h2::{
    client::{Builder, Connection, SendRequest},
    Reason, RecvStream, SendStream,
};
use http::{
    header::{HeaderValue, CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING},
    request::Request,
    Method, StatusCode, Version,
};
use log::trace;

use super::{
    config::ConnectorConfig,
    connection::{ConnectionIo, H2Connection},
    error::SendRequestError,
};
use crate::BoxError;

/// Body upload that is still in progress.
struct Upload {
    /// Fails only if the body itself fails.
    fut: LocalBoxFuture<'static, Result<(), SendRequestError>>,
    send: Rc<RefCell<SendStream<Bytes>>>,
}

impl Upload {
    /// Returns unused send capacity to the connection, which shares it between all of its streams.
    ///
    /// Call this whenever the upload may not be polled for a while. The next poll reserves again.
    fn release_capacity(&self) {
        self.send.borrow_mut().reserve_capacity(0);
    }
}

/// Sends a request and returns the response head and payload as soon as the head is available.
///
/// An upload that is still in progress then advances only while the returned payload is polled, and
/// dropping the payload cancels it. A response that is already complete leaves no payload to poll,
/// so the upload finishes first unless the server rejected the request.
pub(crate) async fn send_request<Io, B>(
    mut io: H2Connection<Io>,
    head: RequestHeadType,
    body: B,
) -> Result<(ResponseHead, Payload), SendRequestError>
where
    Io: ConnectionIo,
    B: MessageBody + 'static,
    B::Error: Into<BoxError>,
{
    trace!("Sending client request: {:?} {:?}", head, body.size());

    let head_req = head.as_ref().method == Method::HEAD;
    let length = body.size();
    let eof = matches!(length, BodySize::None | BodySize::Sized(0));

    let mut req = Request::new(());
    *req.uri_mut() = head.as_ref().uri.clone();
    *req.method_mut() = head.as_ref().method.clone();
    *req.version_mut() = Version::HTTP_2;

    let mut skip_len = true;
    // let mut has_date = false;

    // Content length
    let _ = match length {
        BodySize::None => None,

        BodySize::Sized(0) => {
            #[allow(clippy::declare_interior_mutable_const)]
            const HV_ZERO: HeaderValue = HeaderValue::from_static("0");
            req.headers_mut().insert(CONTENT_LENGTH, HV_ZERO)
        }

        BodySize::Sized(len) => {
            let mut buf = itoa::Buffer::new();

            req.headers_mut().insert(
                CONTENT_LENGTH,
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
            //       https://www.rfc-editor.org/info/rfc7540/#section-8.1.2.2
            // omit HTTP/1.x only headers
            CONNECTION | TRANSFER_ENCODING | HOST => continue,
            CONTENT_LENGTH if skip_len => continue,
            // DATE => has_date = true,
            _ => {}
        }
        req.headers_mut().append(key, value.clone());
    }

    let res = poll_fn(|cx| io.poll_ready(cx)).await;
    if let Err(err) = res {
        io.on_release(err.is_io() || err.is_go_away());
        return Err(SendRequestError::from(err));
    }

    let (mut response, mut upload) = match io.send_request(req, eof) {
        Ok((response, send)) => {
            io.on_release(false);

            let upload = (!eof).then(|| {
                let send = Rc::new(RefCell::new(send));

                Upload {
                    fut: Box::pin(send_body(body, Rc::clone(&send))),
                    send,
                }
            });
            (response, upload)
        }
        Err(err) => {
            io.on_release(err.is_io() || err.is_go_away());
            return Err(err.into());
        }
    };

    let res = poll_fn(|cx| {
        if let Poll::Ready(res) = Pin::new(&mut response).poll(cx) {
            return Poll::Ready(res.map_err(SendRequestError::from));
        }

        if let Poll::Ready(Err(err)) = poll_upload(&mut upload, cx) {
            return Poll::Ready(Err(err));
        }

        Poll::Pending
    })
    .await?;

    let (parts, body) = res.into_parts();
    let rejected = parts.status.is_client_error() || parts.status.is_server_error();

    if let Some(upload) = &upload {
        upload.release_capacity();
    }

    if head_req || body.is_end_stream() {
        if !rejected {
            poll_fn(|cx| poll_upload(&mut upload, cx)).await?;
        }

        upload = None;
    }

    let payload = if head_req {
        Payload::None
    } else if eof {
        body.into()
    } else {
        let length = match parts.status {
            // these never have a body, even with a `Content-Length`
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED => Some(0),
            _ => parts
                .headers
                .get(CONTENT_LENGTH)
                .and_then(|len| len.to_str().ok()?.parse().ok()),
        };

        response_payload(body, length, upload, rejected)
    };

    let mut head = ResponseHead::new(parts.status);
    head.version = parts.version;
    head.headers = parts.headers.into();
    Ok((head, payload))
}

/// Polls the upload, if any, and drops it once it has finished.
fn poll_upload(
    upload: &mut Option<Upload>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), SendRequestError>> {
    if let Some(pending) = upload {
        let res = ready!(pending.fut.as_mut().poll(cx));
        *upload = None;
        return Poll::Ready(res);
    }

    Poll::Ready(Ok(()))
}

/// Reads the response body and drives the rest of the upload.
///
/// The payload ends once both are complete. A rejected request ends with the response body because
/// the server does not need the rest of the upload.
///
/// A server can send a complete response and then reset the stream with `NO_ERROR` to stop the
/// upload. That reset ends the response body only if all of its `length` was received. Without a
/// length it stays an error, because `h2` does not report whether the response had ended.
/// See <https://www.rfc-editor.org/info/rfc9113#section-8.1>.
fn response_payload(
    body: RecvStream,
    length: Option<u64>,
    mut upload: Option<Upload>,
    rejected: bool,
) -> Payload {
    let mut body = Some(<Payload>::from(body));
    let mut received = 0;

    let payload = stream::poll_fn(move |cx| {
        if let Some(payload) = body.as_mut() {
            match Pin::new(payload).poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    received += bytes.len() as u64;

                    if let Some(upload) = &upload {
                        upload.release_capacity();
                    }

                    return Poll::Ready(Some(Ok(bytes)));
                }
                Poll::Ready(Some(Err(PayloadError::Http2Payload(err))))
                    if err.reason() == Some(Reason::NO_ERROR) && length == Some(received) =>
                {
                    body = None;
                    upload = None;
                }
                Poll::Ready(Some(Err(err))) => {
                    body = None;
                    upload = None;
                    return Poll::Ready(Some(Err(err)));
                }
                Poll::Ready(None) => {
                    body = None;

                    if rejected {
                        upload = None;
                    }
                }
                Poll::Pending => {}
            }
        }

        match poll_upload(&mut upload, cx) {
            // `send_body` has reset the stream, so the response cannot complete either
            Poll::Ready(Err(err)) => {
                body = None;
                Poll::Ready(Some(Err(io::Error::other(err.to_string()).into())))
            }
            Poll::Ready(Ok(())) if body.is_none() => Poll::Ready(None),
            _ => Poll::Pending,
        }
    });

    Payload::Stream {
        payload: Box::pin(payload),
    }
}

/// Sends the request body.
///
/// Returns early without an error if the server resets the stream or the connection fails, because
/// the response future reports that, or a response that arrived before it.
async fn send_body<B>(body: B, send: Rc<RefCell<SendStream<Bytes>>>) -> Result<(), SendRequestError>
where
    B: MessageBody,
    B::Error: Into<BoxError>,
{
    let mut body = pin!(body);

    loop {
        let chunk = poll_fn(|cx| {
            // the body can stay pending for as long as it likes, so watch for a reset here too
            if send.borrow_mut().poll_reset(cx).is_ready() {
                return Poll::Ready(None);
            }

            body.as_mut().poll_next(cx).map(Some)
        })
        .await;

        let mut chunk = match chunk {
            Some(Some(Ok(chunk))) => chunk,
            Some(Some(Err(err))) => {
                // the response handle keeps the stream open, so dropping `send` is not enough
                send.borrow_mut().send_reset(Reason::CANCEL);
                return Err(SendRequestError::Body(err.into()));
            }
            Some(None) => {
                let _ = send.borrow_mut().send_data(Bytes::new(), true);
                return Ok(());
            }
            None => return Ok(()),
        };

        while !chunk.is_empty() {
            let cap = poll_fn(|cx| {
                let mut send = send.borrow_mut();

                // reserve on every poll because the capacity may have been released since the last
                send.reserve_capacity(chunk.len());
                send.poll_capacity(cx)
            })
            .await;

            let cap = match cap {
                // capacity that was announced and then released
                Some(Ok(0)) => continue,
                Some(Ok(cap)) => cap,
                _ => return Ok(()),
            };

            let bytes = chunk.split_to(cap.min(chunk.len()));

            if send.borrow_mut().send_data(bytes, false).is_err() {
                return Ok(());
            }
        }
    }
}

pub(crate) fn handshake<Io: ConnectionIo>(
    io: Io,
    config: &ConnectorConfig,
) -> impl Future<Output = Result<(SendRequest<Bytes>, Connection<Io, Bytes>), h2::Error>> {
    let mut builder = Builder::new();
    builder
        .initial_window_size(config.stream_window_size)
        .initial_connection_window_size(config.conn_window_size)
        .enable_push(false);
    builder.handshake(io)
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt as _;
    use tokio::io::duplex;

    use super::*;

    /// Reads a response whose stream is reset with `NO_ERROR` after `data`.
    async fn read_reset_response(
        length: Option<u64>,
        data: &'static [u8],
    ) -> Vec<Result<Bytes, PayloadError>> {
        let (client, server) = duplex(4096);

        let server = actix_rt::spawn(async move {
            let mut conn = h2::server::handshake(server).await.unwrap();
            let (_req, mut respond) = conn.accept().await.unwrap().unwrap();

            let mut send = respond
                .send_response(http::Response::new(()), false)
                .unwrap();
            send.send_data(Bytes::from_static(data), false).unwrap();
            // let the data reach the client before the reset discards what is still queued
            let _ = futures_util::poll!(std::pin::pin!(conn.accept()));
            send.send_reset(Reason::NO_ERROR);

            while conn.accept().await.is_some() {}
        });

        let (mut sender, conn) = h2::client::handshake(client).await.unwrap();
        actix_rt::spawn(async move {
            let _ = conn.await;
        });

        let (response, _send) = sender.send_request(Request::new(()), false).unwrap();
        let body = response.await.unwrap().into_body();
        let items = response_payload(body, length, None, false).collect().await;

        server.abort();
        items
    }

    #[tokio::test(flavor = "local")]
    async fn no_error_reset_ends_a_complete_response() {
        let items = read_reset_response(Some(5), b"hello").await;

        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].as_ref().unwrap(), "hello");
    }

    #[tokio::test(flavor = "local")]
    async fn no_error_reset_does_not_hide_an_incomplete_response() {
        // without a length, nothing shows that the response is complete
        for length in [None, Some(10)] {
            let items = read_reset_response(length, b"hello").await;

            assert_eq!(items.len(), 2, "{items:?}");
            assert_eq!(items[0].as_ref().unwrap(), "hello");
            assert!(items[1].is_err());
        }
    }
}
