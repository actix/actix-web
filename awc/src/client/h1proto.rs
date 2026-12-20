use std::{
    io::Write,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use actix_codec::Framed;
use actix_http::{
    body::{BodySize, BoxBody, MessageBody},
    h1,
    header::{HeaderMap, TryIntoHeaderValue, EXPECT, HOST},
    Payload, RequestHeadType, ResponseHead, StatusCode, Version,
};
use actix_utils::future::poll_fn;
use bytes::{buf::BufMut, BytesMut};
use futures_core::ready;
use futures_util::SinkExt as _;
use tokio_util::future::FutureExt as _;

use super::{
    connection::{ConnectionIo, H1Connection},
    error::{ConnectError, SendRequestError},
};
use crate::BoxError;

pub(crate) async fn send_request<Io, B>(
    io: H1Connection<Io>,
    mut head: RequestHeadType,
    body: B,
) -> Result<(ResponseHead, Payload), SendRequestError>
where
    Io: ConnectionIo,
    B: MessageBody + 'static,
    B::Error: Into<BoxError>,
{
    let mut body = body.boxed();
    let mut length = body.size();
    let mut first_chunk = None;

    // This avoids sending `Transfer-Encoding: chunked` for requests with an empty body stream.
    // https://github.com/actix/actix-web/issues/2320
    if matches!(length, BodySize::Stream) {
        match poll_fn(|cx| Poll::Ready(Pin::new(&mut body).poll_next(cx))).await {
            Poll::Pending => {}
            Poll::Ready(None) => length = BodySize::Sized(0),
            Poll::Ready(Some(Ok(chunk))) => first_chunk = Some(chunk),
            Poll::Ready(Some(Err(err))) => return Err(SendRequestError::Body(err)),
        }
    }

    // set request host header
    if !head.as_ref().headers.contains_key(HOST)
        && !head.extra_headers().iter().any(|h| h.contains_key(HOST))
    {
        if let Some(host) = head.as_ref().uri.host() {
            let mut wrt = BytesMut::with_capacity(host.len() + 5).writer();

            match head.as_ref().uri.port_u16() {
                None | Some(80) | Some(443) => write!(wrt, "{}", host)?,
                Some(port) => write!(wrt, "{}:{}", host, port)?,
            };

            match wrt.get_mut().split().freeze().try_into_value() {
                Ok(value) => match head {
                    RequestHeadType::Owned(ref mut head) => {
                        head.headers.insert(HOST, value);
                    }
                    RequestHeadType::Rc(_, ref mut extra_headers) => {
                        let headers = extra_headers.get_or_insert(HeaderMap::new());
                        headers.insert(HOST, value);
                    }
                },
                Err(err) => log::error!("Can not set HOST header {err}"),
            }
        }
    }

    // create Framed and prepare sending request
    let mut framed = Framed::new(io, h1::ClientCodec::default());

    let headers = head
        .extra_headers()
        .filter(|headers| headers.contains_key(EXPECT))
        .unwrap_or(&head.as_ref().headers);
    let expect = head.as_ref().version == Version::HTTP_11
        && headers.get_all(EXPECT).any(|value| {
            value
                .as_bytes()
                .trim_ascii()
                .eq_ignore_ascii_case(b"100-continue")
        });

    if length.is_eof() {
        if expect {
            // TODO: Use a dedicated error for Expect: 100-continue without a request body.
            return Err(SendRequestError::Connect(ConnectError::Disconnected));
        }

        framed.send((head, length).into()).await?;
        let head = poll_fn(|cx| poll_response(&mut framed, cx, false)).await?;
        return Ok(response_payload(framed, head, Upload::Complete));
    }

    if expect {
        framed.send((head, length).into()).await?;

        // A server can send hints before 100 Continue or omit the 100 altogether.
        // https://www.rfc-editor.org/info/rfc9110#section-10.1.1
        let wait = poll_fn(|cx| poll_response(&mut framed, cx, true));

        if let Ok(response) = wait.timeout(Duration::from_secs(1)).await {
            let head = response?;

            // If a final response arrives before 100 Continue, skip the request body.
            if head.status != StatusCode::CONTINUE {
                return Ok(response_payload(framed, head, Upload::Stopped));
            }
        }
    } else {
        framed.feed((head, length).into()).await?;
    }

    if let Some(chunk) = first_chunk {
        Pin::new(&mut framed).write(h1::Message::Chunk(Some(chunk)))?;
    }

    let mut upload = Upload::Sending(body);
    let head = poll_fn(|cx| {
        if let Poll::Ready(head) = poll_response(&mut framed, cx, false) {
            return Poll::Ready(head);
        }

        if let Poll::Ready(Err(err)) = upload.poll(&mut framed, cx) {
            // A response can arrive between the read and a failed write.
            upload = Upload::Stopped;
            if let Poll::Ready(Ok(head)) = poll_response(&mut framed, cx, false) {
                return Poll::Ready(Ok(head));
            }
            return Poll::Ready(Err(err));
        }

        Poll::Pending
    })
    .await?;

    // A persistent server can still be consuming the upload while producing its response.
    // https://www.rfc-editor.org/info/rfc9110#section-7.5
    if !head.keep_alive() {
        upload = Upload::Stopped;
    }

    Ok(response_payload(framed, head, upload))
}

fn poll_response<Io: ConnectionIo>(
    framed: &mut Framed<Io, h1::ClientCodec>,
    cx: &mut Context<'_>,
    waiting_for_continue: bool,
) -> Poll<Result<ResponseHead, SendRequestError>> {
    // Bound work per poll even if the peer keeps sending informational responses.
    for _ in 0..16 {
        let head =
            ready!(Pin::new(&mut *framed).next_item(cx)).ok_or(ConnectError::Disconnected)??;

        if !head.status.is_informational()
            || head.status == StatusCode::SWITCHING_PROTOCOLS
            || (waiting_for_continue && head.status == StatusCode::CONTINUE)
        {
            return Poll::Ready(Ok(head));
        }
    }

    cx.waker().wake_by_ref();
    Poll::Pending
}

pub(crate) async fn open_tunnel<Io>(
    io: Io,
    head: RequestHeadType,
) -> Result<(ResponseHead, Framed<Io, h1::ClientCodec>), SendRequestError>
where
    Io: ConnectionIo,
{
    let mut framed = Framed::new(io, h1::ClientCodec::default());
    framed.send((head, BodySize::None).into()).await?;

    let head = poll_fn(|cx| poll_response(&mut framed, cx, false)).await?;
    Ok((head, framed))
}

enum Upload {
    Sending(BoxBody),
    Flushing,
    Complete,
    Stopped,
}

impl Upload {
    fn poll<Io: ConnectionIo>(
        &mut self,
        framed: &mut Framed<Io, h1::ClientCodec>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), SendRequestError>> {
        if matches!(self, Self::Complete | Self::Stopped) {
            return Poll::Ready(Ok(()));
        }

        let mut framed = Pin::new(framed);
        while let Self::Sending(body) = self {
            if framed.is_write_buf_full() {
                break;
            }

            match Pin::new(body).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    framed.as_mut().write(h1::Message::Chunk(Some(chunk)))?;
                }
                Poll::Ready(Some(Err(err))) => {
                    return Poll::Ready(Err(SendRequestError::Body(err)))
                }
                Poll::Ready(None) => {
                    framed.as_mut().write(h1::Message::Chunk(None))?;
                    *self = Self::Flushing;
                }
                Poll::Pending => {
                    // The producer may need a response before it supplies the next chunk.
                    ready!(framed.flush(cx))?;
                    return Poll::Pending;
                }
            }
        }

        ready!(framed.flush(cx))?;
        if matches!(self, Self::Flushing) {
            *self = Self::Complete;
            return Poll::Ready(Ok(()));
        }

        // Check for an early response before filling the next buffer.
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

fn response_payload<Io: ConnectionIo>(
    mut framed: Framed<H1Connection<Io>, h1::ClientCodec>,
    head: ResponseHead,
    mut upload: Upload,
) -> (ResponseHead, Payload) {
    if matches!(framed.codec_ref().message_type(), h1::MessageType::None) {
        let keep_alive = matches!(upload, Upload::Complete) && framed.codec_ref().keep_alive();
        framed.io_mut().on_release(keep_alive);
        return (head, Payload::None);
    }

    let mut framed = Some(framed.into_map_codec(h1::ClientCodec::into_payload_codec));
    let payload = futures_util::stream::poll_fn(move |cx| {
        let Some(io) = framed.as_mut() else {
            return Poll::Ready(None);
        };

        let item = match Pin::new(&mut *io).next_item(cx) {
            Poll::Ready(Some(Ok(Some(bytes)))) => Poll::Ready(Some(Ok(bytes))),
            Poll::Ready(Some(Ok(None))) => {
                let keep_alive = matches!(upload, Upload::Complete) && io.codec_ref().keep_alive();
                io.io_mut().on_release(keep_alive);
                framed = None;
                return Poll::Ready(None);
            }
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
            Poll::Pending => Poll::Pending,
        };

        if matches!(upload, Upload::Sending(_) | Upload::Flushing) {
            // Both codec views retain the same encoder, decoder and buffered bytes.
            let io = framed.take().unwrap();
            let mut writer = io.into_map_codec(h1::ClientPayloadCodec::into_message_codec);

            if let Poll::Ready(Err(_)) = upload.poll(&mut writer, cx) {
                // Preserve the response but never reuse a partially written request.
                upload = Upload::Stopped;
            }

            framed = Some(writer.into_map_codec(h1::ClientCodec::into_payload_codec));
        }

        item
    });

    (
        head,
        Payload::Stream {
            payload: Box::pin(payload),
        },
    )
}
