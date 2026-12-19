use std::{
    io::Write,
    pin::{pin, Pin},
    task::{Context, Poll},
    time::Duration,
};

use actix_codec::Framed;
use actix_http::{
    body::{BodySize, MessageBody},
    h1,
    header::{HeaderMap, TryIntoHeaderValue, EXPECT, HOST},
    Payload, RequestHeadType, ResponseHead, StatusCode, Version,
};
use actix_utils::future::poll_fn;
use bytes::{buf::BufMut, Bytes, BytesMut};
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
    B: MessageBody,
    B::Error: Into<BoxError>,
{
    let mut body = pin!(body);

    let orig_length = body.size();
    let mut length = orig_length;
    let mut first_chunk = None;

    // This avoids sending `Transfer-Encoding: chunked` for requests with an empty body stream.
    // https://github.com/actix/actix-web/issues/2320
    if matches!(orig_length, BodySize::Stream) {
        enum Peek<E> {
            Pending,
            Item(Result<Bytes, E>),
            Eof,
        }

        match poll_fn(|cx| match body.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Ready(Peek::Pending),
            Poll::Ready(Some(res)) => Poll::Ready(Peek::Item(res)),
            Poll::Ready(None) => Poll::Ready(Peek::Eof),
        })
        .await
        {
            Peek::Pending => {}
            Peek::Eof => length = BodySize::Sized(0),
            Peek::Item(Ok(chunk)) => first_chunk = Some(chunk),
            Peek::Item(Err(err)) => return Err(SendRequestError::Body(err.into())),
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

    send_body(body.as_mut(), Pin::new(&mut framed), first_chunk).await?;
    let head = poll_fn(|cx| poll_response(&mut framed, cx, false)).await?;
    Ok(response_payload(framed, head, Upload::Complete))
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

/// send request body to the peer
pub(crate) async fn send_body<Io, B>(
    mut body: Pin<&mut B>,
    mut framed: Pin<&mut Framed<Io, h1::ClientCodec>>,
    first_chunk: Option<Bytes>,
) -> Result<(), SendRequestError>
where
    Io: ConnectionIo,
    B: MessageBody,
    B::Error: Into<BoxError>,
{
    if let Some(chunk) = first_chunk {
        framed.as_mut().write(h1::Message::Chunk(Some(chunk)))?;
    }

    let mut eof = false;
    while !eof {
        while !eof && !framed.as_ref().is_write_buf_full() {
            match poll_fn(|cx| body.as_mut().poll_next(cx)).await {
                Some(Ok(chunk)) => {
                    framed.as_mut().write(h1::Message::Chunk(Some(chunk)))?;
                }
                Some(Err(err)) => return Err(SendRequestError::Body(err.into())),
                None => {
                    eof = true;
                    framed.as_mut().write(h1::Message::Chunk(None))?;
                }
            }
        }

        if !framed.as_ref().is_write_buf_empty() {
            poll_fn(|cx| match framed.as_mut().flush(cx) {
                Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => {
                    if !framed.as_ref().is_write_buf_full() {
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                }
            })
            .await?;
        }
    }

    framed.get_mut().flush().await?;
    Ok(())
}

enum Upload {
    Complete,
    Stopped,
}

fn response_payload<Io: ConnectionIo>(
    mut framed: Framed<H1Connection<Io>, h1::ClientCodec>,
    head: ResponseHead,
    upload: Upload,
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

        match Pin::new(&mut *io).next_item(cx) {
            Poll::Ready(Some(Ok(Some(bytes)))) => Poll::Ready(Some(Ok(bytes))),
            Poll::Ready(Some(Ok(None))) => {
                let keep_alive = matches!(upload, Upload::Complete) && io.codec_ref().keep_alive();
                io.io_mut().on_release(keep_alive);
                framed = None;
                Poll::Ready(None)
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Pending => Poll::Pending,
        }
    });

    (
        head,
        Payload::Stream {
            payload: Box::pin(payload),
        },
    )
}
