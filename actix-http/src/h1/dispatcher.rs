use std::{
    cmp,
    collections::VecDeque,
    fmt,
    future::Future,
    io, mem, net,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use actix_codec::{Framed, FramedParts};
use actix_service::Service;
use bitflags::bitflags;
use bytes::{Buf, Bytes, BytesMut};
use futures_core::ready;
use pin_project_lite::pin_project;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::sleep_until,
};
use tokio_util::codec::{Decoder as _, Encoder as _};
use tracing::{error, trace};

use super::{
    codec::Codec,
    decoder::MAX_BUFFER_SIZE,
    payload::{Payload, PayloadSender, PayloadStatus},
    timer::TimerState,
    Message, MessageType,
};
use crate::{
    body::{BodySize, BoxBody, MessageBody},
    config::ServiceConfig,
    error::{DispatchError, ParseError, PayloadError},
    service::HttpFlow,
    ConnectionType, Error, Extensions, HttpMessage, OnConnectData, Request, Response, StatusCode,
};

const LW_BUFFER_SIZE: usize = 1024;
const HW_BUFFER_SIZE: usize = 1024 * 8;
const MAX_PIPELINED_MESSAGES: usize = 16;

/// Write buffer capacity at which we reallocate it after flushing.
const WRITE_BUFFER_RETENTION_LIMIT: usize = 1024 * 128;

bitflags! {
    #[derive(Debug, Clone, Copy)]
    pub struct Flags: u8 {
        /// Set when stream is read for first time.
        const STARTED          = 0b0000_0001;

        /// Set when full request-response cycle has occurred.
        const FINISHED         = 0b0000_0010;

        /// Set if connection is in keep-alive (inactive) state.
        const KEEP_ALIVE       = 0b0000_0100;

        /// Set if in shutdown procedure.
        const SHUTDOWN         = 0b0000_1000;

        /// Stop reading from the socket. At EOF, buffered requests can still be decoded.
        const READ_DISCONNECT  = 0b0001_0000;

        /// Set if write-half is disconnected.
        const WRITE_DISCONNECT = 0b0010_0000;

        /// Set while gracefully closing a connection after an early response.
        const LINGER           = 0b0100_0000;

        /// Set when the server is draining this connection during graceful shutdown.
        ///
        /// Unlike [`SHUTDOWN`](Self::SHUTDOWN), this state continues polling the current request
        /// and response. It prevents queued requests from starting and transitions to `SHUTDOWN`
        /// after the current response finishes. [`LINGER`](Self::LINGER) remains separate and is
        /// used only to close cleanly after a response to an unread request payload.
        const DRAINING         = 0b1000_0000;
    }
}

// there's 2 versions of Dispatcher state because of:
// https://github.com/taiki-e/pin-project-lite/issues/3
//
// tl;dr: pin-project-lite doesn't play well with other attribute macros

#[cfg(not(test))]
pin_project! {
    /// Dispatcher for HTTP/1.1 protocol
    pub struct Dispatcher<T, S, B, X, U>
    where
        S: Service<Request>,
        S::Error: Into<Response<BoxBody>>,

        B: MessageBody,

        X: Service<Request, Response = Request>,
        X::Error: Into<Response<BoxBody>>,

        U: Service<(Request, Framed<T, Codec>), Response = ()>,
        U::Error: fmt::Display,
    {
        #[pin]
        inner: DispatcherState<T, S, B, X, U>,
    }
}

#[cfg(test)]
pin_project! {
    /// Dispatcher for HTTP/1.1 protocol
    pub struct Dispatcher<T, S, B, X, U>
    where
        S: Service<Request>,
        S::Error: Into<Response<BoxBody>>,

        B: MessageBody,

        X: Service<Request, Response = Request>,
        X::Error: Into<Response<BoxBody>>,

        U: Service<(Request, Framed<T, Codec>), Response = ()>,
        U::Error: fmt::Display,
    {
        #[pin]
        pub(super) inner: DispatcherState<T, S, B, X, U>,

        // used in tests
        pub(super) poll_count: u64,
    }
}

pin_project! {
    #[project = DispatcherStateProj]
    pub(super) enum DispatcherState<T, S, B, X, U>
    where
        S: Service<Request>,
        S::Error: Into<Response<BoxBody>>,

        B: MessageBody,

        X: Service<Request, Response = Request>,
        X::Error: Into<Response<BoxBody>>,

        U: Service<(Request, Framed<T, Codec>), Response = ()>,
        U::Error: fmt::Display,
    {
        Normal { #[pin] inner: InnerDispatcher<T, S, B, X, U> },
        Upgrade { #[pin] fut: U::Future },
    }
}

pin_project! {
    #[project = InnerDispatcherProj]
    pub(super) struct InnerDispatcher<T, S, B, X, U>
    where
        S: Service<Request>,
        S::Error: Into<Response<BoxBody>>,

        B: MessageBody,

        X: Service<Request, Response = Request>,
        X::Error: Into<Response<BoxBody>>,

        U: Service<(Request, Framed<T, Codec>), Response = ()>,
        U::Error: fmt::Display,
    {
        flow: Rc<HttpFlow<S, X, U>>,
        pub(super) flags: Flags,
        peer_addr: Option<net::SocketAddr>,
        conn_data: Option<Rc<Extensions>>,
        config: ServiceConfig,
        error: Option<DispatchError>,

        #[pin]
        pub(super) state: State<S, B, X>,
        // when Some(_) dispatcher is in state of receiving request payload
        payload: Option<PayloadSender>,
        // true when current request uses chunked transfer encoding (drainable when payload is dropped)
        payload_drainable: bool,
        messages: VecDeque<DispatcherMessage>,

        head_timer: TimerState,
        ka_timer: TimerState,
        shutdown_timer: TimerState,
        graceful_shutdown: Option<crate::config::GracefulShutdownFuture>,

        pub(super) io: Option<T>,
        read_buf: BytesMut,

        // Encoded response heads and buffered body chunks, in wire order.
        //
        // Includes small fixed-length chunks and chunks from chunked or close-delimited bodies.
        // Encoding one head or chunk can grow this buffer beyond `h1_write_buffer_size`.
        // These bytes are written before any pending bytes in `write_body`.
        write_buf: BytesMut,

        // Unwritten bytes of one large fixed-length body chunk, sent after `write_buf`.
        //
        // Chunks at least `h1_write_buffer_size` bytes long can be stored here without copying them
        // into `write_buf` if the connection supports vectored writes. Uniquely owned chunks with
        // spare capacity are copied into `write_buf` instead (see `prepare_chunk`).
        //
        // This can be the entire body or one chunk from a stream with a known total length. The
        // slice is limited to the remaining declared body length.
        //
        // Partial writes advance the slice. The next body chunk is not polled while this field is
        // `Some`. Continue responses and upgrades copy any remaining bytes into `write_buf` to
        // preserve write order.
        write_body: Option<Bytes>,

        // Number of bytes to busy-buffer before flushing.
        h1_write_buffer_size: usize,

        // True if backing allocation of `write_buf` needs to be released.
        write_buf_needs_reset: bool,

        codec: Codec,
    }
}

impl<T, S, B, X, U> InnerDispatcherProj<'_, T, S, B, X, U>
where
    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,

    B: MessageBody,

    X: Service<Request, Response = Request>,
    X::Error: Into<Response<BoxBody>>,

    U: Service<(Request, Framed<T, Codec>), Response = ()>,
    U::Error: fmt::Display,
{
    /// Copies any pending body bytes into `write_buf` and clears `write_body`.
    fn ensure_body_buffered(&mut self) {
        if let Some(body) = self.write_body.take() {
            self.write_buf.extend_from_slice(&body);
        }
    }
}

enum DispatcherMessage {
    Item(Request),
    Upgrade(Request),
    Error(Response<()>),
}

pin_project! {
    #[project = StateProj]
    pub(super) enum State<S, B, X>
    where
        S: Service<Request>,
        X: Service<Request, Response = Request>,
        B: MessageBody,
    {
        /// No service call or response body is in progress. The dispatcher can still have
        /// requests in the queue, undecoded input, or response bytes waiting to be written.
        NoActiveRequest,
        ExpectCall { #[pin] fut: X::Future },
        ServiceCall { #[pin] fut: S::Future },
        SendPayload { #[pin] body: B },
        SendErrorPayload { #[pin] body: BoxBody },
    }
}

impl<S, B, X> State<S, B, X>
where
    S: Service<Request>,
    X: Service<Request, Response = Request>,
    B: MessageBody,
{
    pub(super) fn has_no_active_request(&self) -> bool {
        matches!(self, State::NoActiveRequest)
    }
}

impl<S, B, X> fmt::Debug for State<S, B, X>
where
    S: Service<Request>,
    X: Service<Request, Response = Request>,
    B: MessageBody,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoActiveRequest => write!(f, "State::NoActiveRequest"),
            Self::ExpectCall { .. } => f.debug_struct("State::ExpectCall").finish_non_exhaustive(),
            Self::ServiceCall { .. } => {
                f.debug_struct("State::ServiceCall").finish_non_exhaustive()
            }
            Self::SendPayload { .. } => {
                f.debug_struct("State::SendPayload").finish_non_exhaustive()
            }
            Self::SendErrorPayload { .. } => f
                .debug_struct("State::SendErrorPayload")
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Debug)]
enum PollResponse {
    Upgrade(Request),
    DoNothing,
    DrainWriteBuf,
}

impl<T, S, B, X, U> Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,

    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Response: Into<Response<B>>,

    B: MessageBody,

    X: Service<Request, Response = Request>,
    X::Error: Into<Response<BoxBody>>,

    U: Service<(Request, Framed<T, Codec>), Response = ()>,
    U::Error: fmt::Display,
{
    /// Create HTTP/1 dispatcher.
    pub(crate) fn new(
        io: T,
        flow: Rc<HttpFlow<S, X, U>>,
        config: ServiceConfig,
        peer_addr: Option<net::SocketAddr>,
        conn_data: OnConnectData,
    ) -> Self {
        Dispatcher {
            inner: DispatcherState::Normal {
                inner: InnerDispatcher {
                    flow,
                    flags: Flags::empty(),
                    peer_addr,
                    conn_data: conn_data.0.map(Rc::new),
                    config: config.clone(),
                    error: None,

                    state: State::NoActiveRequest,
                    payload: None,
                    payload_drainable: false,
                    messages: VecDeque::new(),

                    head_timer: TimerState::new(config.client_request_deadline().is_some()),
                    ka_timer: TimerState::new(config.keep_alive().enabled()),
                    shutdown_timer: TimerState::new(config.client_disconnect_deadline().is_some()),
                    graceful_shutdown: config.graceful_shutdown(),

                    io: Some(io),
                    read_buf: BytesMut::with_capacity(HW_BUFFER_SIZE),
                    write_buf: BytesMut::with_capacity(HW_BUFFER_SIZE),
                    write_body: None,
                    h1_write_buffer_size: config.h1_write_buffer_size(),
                    write_buf_needs_reset: false,
                    codec: Codec::new(config),
                },
            },

            #[cfg(test)]
            poll_count: 0,
        }
    }
}

impl<T, S, B, X, U> InnerDispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,

    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Response: Into<Response<B>>,

    B: MessageBody,

    X: Service<Request, Response = Request>,
    X::Error: Into<Response<BoxBody>>,

    U: Service<(Request, Framed<T, Codec>), Response = ()>,
    U::Error: fmt::Display,
{
    fn pipeline_needs_flush(&self) -> bool {
        self.state.has_no_active_request() && self.write_buf.len() >= self.h1_write_buffer_size
    }

    /// Returns true if an upgrade ends the HTTP pipeline.
    ///
    /// If so, callers should leave buffered bytes and further reads to the upgrade service while
    /// earlier responses finish.
    fn upgrade_pending(&self) -> bool {
        matches!(self.messages.back(), Some(DispatcherMessage::Upgrade(_)))
    }

    /// Returns true if the HTTP decoder can consume bytes from the read buffer.
    ///
    /// Stop decoding after an error or a queued upgrade. In the latter case, all remaining bytes
    /// belong to the upgrade service, even if an earlier request is still being processed.
    ///
    /// If a request payload is active, respect its backpressure. A dropped payload can still be
    /// decoded and discarded.
    fn can_decode(&self, cx: &mut Context<'_>) -> bool {
        if self.error.is_some() || self.upgrade_pending() || self.codec.http_input_closed() {
            false
        } else if let Some(ref info) = self.payload {
            matches!(
                info.need_read(cx),
                PayloadStatus::Read | PayloadStatus::Dropped
            )
        } else {
            true
        }
    }

    #[cold]
    fn client_disconnected(self: Pin<&mut Self>) {
        let this = self.project();

        this.flags
            .insert(Flags::READ_DISCONNECT | Flags::WRITE_DISCONNECT);

        if let Some(mut payload) = this.payload.take() {
            payload.set_error(PayloadError::Incomplete(None));
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        let InnerDispatcherProj {
            io,
            write_buf,
            write_body,
            h1_write_buffer_size,
            write_buf_needs_reset,
            ..
        } = self.project();

        let mut io = Pin::new(io.as_mut().unwrap());

        // Allow normal buffer growth, but do not retain allocations caused by large response
        // chunks on idle connections.
        let retention_limit = (*h1_write_buffer_size).max(WRITE_BUFFER_RETENTION_LIMIT);

        if write_buf.capacity() > retention_limit {
            // Needs stored flag because `write_buf.advance(n)` reduces reported capacity without
            // releasing the backing allocation.
            *write_buf_needs_reset = true;
        }

        let write_buf_len = write_buf.len();
        let mut write_buf_written = 0;

        loop {
            let head = &write_buf[write_buf_written..];
            let head_len = head.len();

            let polled = match (head, write_body.as_deref()) {
                // Both segments are drained. Avoid an empty write that could return zero.
                ([], None | Some([])) => break,

                // The buffered prefix is drained, so write the remaining body bytes.
                ([], Some(body)) => io.as_mut().poll_write(cx, body)?,

                // Write the buffered prefix and body in order with one vectored write.
                (head, Some(body @ [_, ..])) if io.is_write_vectored() => io
                    .as_mut()
                    .poll_write_vectored(cx, &[io::IoSlice::new(head), io::IoSlice::new(body)])?,

                // Keep buffered bytes ahead of the body when writing one slice at a time.
                (head, _) => io.as_mut().poll_write(cx, head)?,
            };

            match polled {
                Poll::Ready(0) => {
                    error!("write zero; closing");
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::WriteZero, "")));
                }

                Poll::Ready(n) => {
                    // Advance cursors of write_buf and write_body buffers according to how much was
                    // written to the socket for each ready for next loop iteration.

                    let from_head = cmp::min(n, head_len);
                    write_buf_written += from_head;

                    if let Some(body) = write_body.as_mut() {
                        let from_body = n - from_head;
                        body.advance(from_body);
                    }
                }

                Poll::Pending => {
                    // `write_buf_written` counts only buffered bytes and cannot exceed
                    // `write_buf.len()`
                    write_buf.advance(write_buf_written);

                    return Poll::Pending;
                }
            }
        }

        debug_assert_eq!(
            write_buf_written, write_buf_len,
            "All buffered bytes should be written before leaving the write loop"
        );

        // All bytes have been accepted by the I/O stream, so the buffer can be reused or released.
        if *write_buf_needs_reset {
            *write_buf = BytesMut::with_capacity(HW_BUFFER_SIZE);
            *write_buf_needs_reset = false;
        } else {
            write_buf.clear();
        }

        // `write_body` is either absent or fully consumed, so clear it.
        *write_body = None;

        // flush the I/O and check if get blocked
        io.poll_flush(cx)
    }

    fn enter_linger(flags: &mut Flags) {
        flags.remove(Flags::KEEP_ALIVE);
        flags.insert(Flags::LINGER | Flags::FINISHED);
    }

    fn ensure_linger_timer(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> bool {
        let this = self.as_mut().project();

        if matches!(this.shutdown_timer, TimerState::Active { .. }) {
            return true;
        }

        if let Some(deadline) = this.config.client_disconnect_deadline() {
            this.shutdown_timer
                .set_and_init(cx, sleep_until(deadline.into()), line!());
            true
        } else {
            false
        }
    }

    #[cold]
    fn poll_linger(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<Poll<()>, DispatchError> {
        if self.as_mut().poll_flush(cx)?.is_pending() {
            return Ok(Poll::Pending);
        }

        if !self.as_mut().ensure_linger_timer(cx) {
            let this = self.as_mut().project();
            this.flags.remove(Flags::LINGER);
            this.flags.insert(Flags::SHUTDOWN);
            return Ok(Poll::Ready(()));
        }

        loop {
            let should_disconnect = self.as_mut().read_available(cx)?;
            let this = self.as_mut().project();
            let mut progressed = false;

            if !this.read_buf.is_empty() {
                this.read_buf.clear();
                progressed = true;
            }

            if should_disconnect {
                this.flags.remove(Flags::LINGER);
                this.flags.insert(Flags::READ_DISCONNECT | Flags::SHUTDOWN);
                return Ok(Poll::Ready(()));
            }

            if !progressed {
                return Ok(Poll::Pending);
            }
        }
    }

    fn send_response_inner(
        self: Pin<&mut Self>,
        res: Response<()>,
        body: &impl MessageBody,
    ) -> Result<BodySize, DispatchError> {
        let this = self.project();

        let size = res.head().body_size(body.size());

        this.codec
            .encode(Message::Item((res, size)), this.write_buf)
            .map_err(|err| {
                if let Some(mut payload) = this.payload.take() {
                    payload.set_error(PayloadError::Incomplete(None));
                }

                DispatchError::Io(err)
            })?;

        Ok(size)
    }

    fn send_response(
        mut self: Pin<&mut Self>,
        mut res: Response<()>,
        body: B,
    ) -> Result<(), DispatchError> {
        let is_upgrade = res.upgrade()
            && (!self.codec.has_close_upgrade_intent()
                || res.status() == StatusCode::SWITCHING_PROTOCOLS);
        let (draining, close_for_unread_payload) = {
            let this = self.as_mut().project();
            (
                this.flags.contains(Flags::DRAINING),
                !is_upgrade
                    // with a pipelined request queued, `payload` is not this response's payload
                    && this.messages.is_empty()
                    && should_close_for_unread_payload(
                        this.payload.as_ref(),
                        *this.payload_drainable,
                    ),
            )
        };
        let close_after_response = (!is_upgrade && draining) || close_for_unread_payload;

        if close_after_response {
            res.head_mut().set_connection_type(ConnectionType::Close);
        }

        let size = self.as_mut().send_response_inner(res, &body)?;
        match size {
            BodySize::None | BodySize::Sized(0) => {
                let mut this = self.as_mut().project();

                if close_for_unread_payload {
                    if this.config.client_disconnect_deadline().is_some() {
                        Self::enter_linger(this.flags);
                    } else {
                        this.flags.insert(Flags::SHUTDOWN | Flags::FINISHED);
                    }
                } else {
                    this.flags.insert(Flags::FINISHED);
                }

                this.state.set(State::NoActiveRequest);
            }
            _ => self
                .as_mut()
                .project()
                .state
                .set(State::SendPayload { body }),
        }

        Ok(())
    }

    #[cold]
    fn send_error_response(
        mut self: Pin<&mut Self>,
        mut res: Response<()>,
        body: BoxBody,
    ) -> Result<(), DispatchError> {
        let is_upgrade = res.upgrade()
            && (!self.codec.has_close_upgrade_intent()
                || res.status() == StatusCode::SWITCHING_PROTOCOLS);
        let (draining, close_for_unread_payload) = {
            let this = self.as_mut().project();
            (
                this.flags.contains(Flags::DRAINING),
                !is_upgrade
                    // with a pipelined request queued, `payload` is not this response's payload
                    && this.messages.is_empty()
                    && should_close_for_unread_payload(
                        this.payload.as_ref(),
                        *this.payload_drainable,
                    ),
            )
        };
        let close_after_response = (!is_upgrade && draining) || close_for_unread_payload;

        if close_after_response {
            res.head_mut().set_connection_type(ConnectionType::Close);
        }

        let size = self.as_mut().send_response_inner(res, &body)?;
        match size {
            BodySize::None | BodySize::Sized(0) => {
                let mut this = self.as_mut().project();

                if close_for_unread_payload {
                    if this.config.client_disconnect_deadline().is_some() {
                        Self::enter_linger(this.flags);
                    } else {
                        this.flags.insert(Flags::SHUTDOWN | Flags::FINISHED);
                    }
                } else {
                    this.flags.insert(Flags::FINISHED);
                }

                this.state.set(State::NoActiveRequest);
            }
            _ => self
                .as_mut()
                .project()
                .state
                .set(State::SendErrorPayload { body }),
        }

        Ok(())
    }

    #[cold]
    fn send_continue(self: Pin<&mut Self>) {
        let mut this = self.project();

        this.ensure_body_buffered();

        this.write_buf
            .extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
    }

    fn poll_response(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<PollResponse, DispatchError> {
        'res: loop {
            let mut this = self.as_mut().project();
            match this.state.as_mut().project() {
                StateProj::NoActiveRequest if this.flags.contains(Flags::DRAINING) => {
                    this.messages.clear();
                    this.flags.remove(Flags::KEEP_ALIVE);

                    if !this.flags.contains(Flags::LINGER) {
                        this.flags.insert(Flags::SHUTDOWN);
                    }

                    return Ok(PollResponse::DoNothing);
                }

                // For a response without a body, encoding the status line and headers returns
                // us to State::NoActiveRequest. This skips the watermark check in the payload loop.
                // Check here before taking another request from the queue so that a series of
                // empty responses cannot keep growing the write buffer while writes are blocked.
                StateProj::NoActiveRequest
                    if this.write_buf.len() >= *this.h1_write_buffer_size =>
                {
                    return Ok(PollResponse::DrainWriteBuf);
                }

                // The dispatcher can now start the next queued request.
                StateProj::NoActiveRequest => match this.messages.pop_front() {
                    // handle request message
                    Some(DispatcherMessage::Item(req)) => {
                        this.codec.restore_closing_upgrade_context(&req);

                        // Handle `EXPECT: 100-Continue` header
                        if req.head().expect() {
                            // set InnerDispatcher state and continue loop to poll it
                            let fut = this.flow.expect.call(req);
                            this.state.set(State::ExpectCall { fut });
                        } else {
                            // set InnerDispatcher state and continue loop to poll it
                            let fut = this.flow.service.call(req);
                            this.state.set(State::ServiceCall { fut });
                        };
                    }

                    // handle error message
                    Some(DispatcherMessage::Error(res)) => {
                        // This error response has an empty body. The next iteration checks
                        // the watermark before taking another message from the queue.
                        self.as_mut().send_error_response(res, BoxBody::new(()))?;
                    }

                    // return with upgrade request and poll it exclusively
                    Some(DispatcherMessage::Upgrade(req)) => return Ok(PollResponse::Upgrade(req)),

                    // all messages are dealt with
                    None => {
                        // start keep-alive only if request payload is fully read/drained
                        this.flags.set(
                            Flags::KEEP_ALIVE,
                            this.payload.is_none() && this.codec.keep_alive(),
                        );

                        return Ok(PollResponse::DoNothing);
                    }
                },

                StateProj::ServiceCall { fut } => {
                    match fut.poll(cx) {
                        // service call resolved. send response.
                        Poll::Ready(Ok(res)) => {
                            let (res, body) = res.into().replace_body(());
                            self.as_mut().send_response(res, body)?;
                        }

                        // send service call error as response
                        Poll::Ready(Err(err)) => {
                            let res: Response<BoxBody> = err.into();
                            let (res, body) = res.replace_body(());
                            self.as_mut().send_error_response(res, body)?;
                        }

                        // service call pending and could be waiting for more chunk messages
                        // (pipeline message limit and/or payload can_read limit)
                        Poll::Pending => {
                            // no new message is decoded and no new payload is fed
                            // nothing to do except waiting for new incoming data from client
                            if !self.as_mut().poll_request(cx)? {
                                return Ok(PollResponse::DoNothing);
                            }
                            // else loop
                        }
                    }
                }

                StateProj::SendPayload { mut body } => {
                    // keep populate writer buffer until buffer size limit hit,
                    // get blocked or finished.
                    while this.write_buf.len() < *this.h1_write_buffer_size
                        && this.write_body.is_none()
                    {
                        match body.as_mut().poll_next(cx) {
                            Poll::Ready(Some(Ok(chunk))) => {
                                let write_vectored =
                                    this.io.as_ref().is_some_and(|io| io.is_write_vectored());

                                if let ChunkDisposition::NeedsBuffering(item) = prepare_chunk(
                                    this.codec,
                                    this.write_body,
                                    write_vectored,
                                    *this.h1_write_buffer_size,
                                    chunk,
                                ) {
                                    this.codec
                                        .encode(Message::Chunk(Some(item)), this.write_buf)?;
                                }
                            }

                            Poll::Ready(None) => {
                                this.codec.encode(Message::Chunk(None), this.write_buf)?;

                                // if we have not yet pipelined to the next request, then
                                // this.payload was the payload for the request we just finished
                                // responding to. We can check to see if we finished reading it
                                // yet, and if not, shutdown the connection.
                                let close_for_unread_payload = should_close_for_unread_payload(
                                    this.payload.as_ref(),
                                    *this.payload_drainable,
                                );
                                let not_pipelined = this.messages.is_empty();

                                this.state.set(State::NoActiveRequest);

                                if not_pipelined && close_for_unread_payload {
                                    if this.config.client_disconnect_deadline().is_some() {
                                        Self::enter_linger(this.flags);
                                    } else {
                                        this.flags.insert(Flags::SHUTDOWN | Flags::FINISHED);
                                    }
                                } else {
                                    this.flags.insert(Flags::FINISHED);
                                }

                                continue 'res;
                            }

                            Poll::Ready(Some(Err(err))) => {
                                let err = err.into();
                                tracing::error!("Response payload stream error: {err:?}");
                                this.flags.insert(Flags::FINISHED);
                                return Err(DispatchError::Body(err));
                            }

                            Poll::Pending => return Ok(PollResponse::DoNothing),
                        }
                    }

                    // buffer is beyond max size
                    // return and try to write the whole buffer to I/O stream.
                    return Ok(PollResponse::DrainWriteBuf);
                }

                StateProj::SendErrorPayload { .. } => {
                    if let Some(res) = self.as_mut().poll_send_error_payload(cx)? {
                        return Ok(res);
                    }
                    continue 'res;
                }

                StateProj::ExpectCall { .. } => {
                    if let Some(res) = self.as_mut().poll_expect_call(cx)? {
                        return Ok(res);
                    }
                }
            }
        }
    }

    /// Polls the active error response payload stream and encodes chunks into the write buffer.
    ///
    /// # Return values
    ///
    /// - `Ok(None)`: The error payload stream finished. The caller must continue the response loop
    ///   in `State::NoActiveRequest` to check the watermark and process queued messages.
    /// - `Ok(Some(PollResponse::DoNothing))`: The error payload stream returned `Poll::Pending`.
    /// - `Ok(Some(PollResponse::DrainWriteBuf))`: The write buffer reached its limit or a direct
    ///   body chunk is queued, so the caller must drain buffered output to the I/O stream.
    /// - `Err(err)`: Chunk or EOF encoding failed, or the error payload stream returned an error.
    #[cold]
    fn poll_send_error_payload(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<Option<PollResponse>, DispatchError> {
        // TODO: de-dupe impl with SendPayload

        let mut this = self.project();
        let StateProj::SendErrorPayload { mut body } = this.state.as_mut().project() else {
            unreachable!("poll_send_error_payload called outside SendErrorPayload state");
        };

        // keep populate writer buffer until buffer size limit hit,
        // get blocked or finished.
        while this.write_buf.len() < *this.h1_write_buffer_size && this.write_body.is_none() {
            match body.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let write_vectored = this.io.as_ref().is_some_and(|io| io.is_write_vectored());

                    if let ChunkDisposition::NeedsBuffering(item) = prepare_chunk(
                        this.codec,
                        this.write_body,
                        write_vectored,
                        *this.h1_write_buffer_size,
                        chunk,
                    ) {
                        this.codec
                            .encode(Message::Chunk(Some(item)), this.write_buf)?;
                    }
                }

                Poll::Ready(None) => {
                    this.codec.encode(Message::Chunk(None), this.write_buf)?;

                    // if we have not yet pipelined to the next request, then
                    // this.payload was the payload for the request we just finished
                    // responding to. We can check to see if we finished reading it
                    // yet, and if not, shutdown the connection.
                    let close_for_unread_payload = should_close_for_unread_payload(
                        this.payload.as_ref(),
                        *this.payload_drainable,
                    );
                    let not_pipelined = this.messages.is_empty();

                    this.state.set(State::NoActiveRequest);

                    if not_pipelined && close_for_unread_payload {
                        if this.config.client_disconnect_deadline().is_some() {
                            Self::enter_linger(this.flags);
                        } else {
                            this.flags.insert(Flags::SHUTDOWN | Flags::FINISHED);
                        }
                    } else {
                        this.flags.insert(Flags::FINISHED);
                    }

                    return Ok(None);
                }

                Poll::Ready(Some(Err(err))) => {
                    tracing::error!("Response payload stream error: {err:?}");
                    this.flags.insert(Flags::FINISHED);
                    return Err(DispatchError::Body(
                        Error::new_body().with_cause(err).into(),
                    ));
                }

                Poll::Pending => return Ok(Some(PollResponse::DoNothing)),
            }
        }

        // buffer is beyond max size
        // return and try to write the whole buffer to stream
        Ok(Some(PollResponse::DrainWriteBuf))
    }

    /// Polls the active `Expect: 100-continue` service future and advances dispatcher state.
    ///
    /// # Return values
    ///
    /// - `Ok(None)`: The expect service completed. On success, the dispatcher writes `100 Continue`
    ///   and enters `State::ServiceCall`. On error, it enters `State::SendErrorPayload` if there is
    ///   a body or `State::NoActiveRequest` otherwise. The caller must poll the new state.
    /// - `Ok(Some(PollResponse::DoNothing))`: The expect service returned `Poll::Pending`.
    /// - `Err(err)`: Encoding the error response head failed.
    #[cold]
    fn poll_expect_call(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<Option<PollResponse>, DispatchError> {
        let mut this = self.as_mut().project();
        let StateProj::ExpectCall { fut } = this.state.as_mut().project() else {
            unreachable!("poll_expect_call called outside ExpectCall state");
        };

        trace!("  calling expect service");

        match fut.poll(cx) {
            // expect resolved. write continue to buffer and set InnerDispatcher state
            // to service call.
            Poll::Ready(Ok(req)) => {
                this.ensure_body_buffered();

                this.write_buf
                    .extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");

                let fut = this.flow.service.call(req);
                this.state.set(State::ServiceCall { fut });
                Ok(None)
            }

            // send expect error as response
            Poll::Ready(Err(err)) => {
                let res: Response<BoxBody> = err.into();
                let (res, body) = res.replace_body(());
                self.as_mut().send_error_response(res, body)?;
                Ok(None)
            }

            // expect must be solved before progress can be made.
            Poll::Pending => Ok(Some(PollResponse::DoNothing)),
        }
    }

    fn handle_request(
        mut self: Pin<&mut Self>,
        req: Request,
        cx: &mut Context<'_>,
    ) -> Result<(), DispatchError> {
        // initialize dispatcher state
        {
            let mut this = self.as_mut().project();

            // Handle `EXPECT: 100-Continue` header
            if req.head().expect() {
                // set dispatcher state to call expect handler
                let fut = this.flow.expect.call(req);
                this.state.set(State::ExpectCall { fut });
            } else {
                // set dispatcher state to call service handler
                let fut = this.flow.service.call(req);
                this.state.set(State::ServiceCall { fut });
            };
        };

        // eagerly poll the future once (or twice if expect is resolved immediately).
        loop {
            match self.as_mut().project().state.project() {
                StateProj::ExpectCall { fut } => {
                    match fut.poll(cx) {
                        // expect is resolved; continue loop and poll the service call branch.
                        Poll::Ready(Ok(req)) => {
                            self.as_mut().send_continue();

                            let mut this = self.as_mut().project();
                            let fut = this.flow.service.call(req);
                            this.state.set(State::ServiceCall { fut });

                            continue;
                        }

                        // future is error; send response and return a result
                        // on success to notify the dispatcher a new state is set and the outer loop
                        // should be continued
                        Poll::Ready(Err(err)) => {
                            let res: Response<BoxBody> = err.into();
                            let (res, body) = res.replace_body(());
                            return self.send_error_response(res, body);
                        }

                        // future is pending; return Ok(()) to notify that a new state is
                        // set and the outer loop should be continue.
                        Poll::Pending => return Ok(()),
                    }
                }

                StateProj::ServiceCall { fut } => {
                    // return no matter the service call future's result.
                    return match fut.poll(cx) {
                        // Future is resolved. Send response and return a result. On success
                        // to notify the dispatcher a new state is set and the outer loop
                        // should be continue.
                        Poll::Ready(Ok(res)) => {
                            let (res, body) = res.into().replace_body(());
                            self.as_mut().send_response(res, body)
                        }

                        // see the comment on ExpectCall state branch's Pending
                        Poll::Pending => Ok(()),

                        // see the comment on ExpectCall state branch's Ready(Err(_))
                        Poll::Ready(Err(err)) => {
                            let res: Response<BoxBody> = err.into();
                            let (res, body) = res.replace_body(());
                            self.as_mut().send_error_response(res, body)
                        }
                    };
                }

                _ => {
                    unreachable!("State must be set to ServiceCall or ExceptCall in handle_request")
                }
            }
        }
    }

    /// Process buffered requests until the write buffer fills or more input is needed.
    ///
    /// Returns true if any meaningful work was done.
    fn poll_request(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Result<bool, DispatchError> {
        if self.flags.contains(Flags::DRAINING) && self.state.has_no_active_request() {
            return Ok(false);
        }

        let pipeline_queue_full = self.messages.len() >= MAX_PIPELINED_MESSAGES;
        let can_decode = self.can_decode(cx);

        // limit amount of non-processed requests
        if pipeline_queue_full || !can_decode {
            return Ok(false);
        }

        let mut this = self.as_mut().project();

        let mut updated = false;

        // decode from read buf as many full requests as possible
        loop {
            let previous_response_context = this.codec.response_context();
            match this.codec.decode(this.read_buf) {
                Ok(Some(msg)) => {
                    updated = true;

                    match msg {
                        Message::Item(mut req) => {
                            // Stop the head timer before reading the request payload.
                            this.head_timer.clear(line!());

                            req.head_mut().peer_addr = *this.peer_addr;

                            req.conn_data.clone_from(this.conn_data);

                            match this.codec.message_type() {
                                // request has no payload
                                MessageType::None => *this.payload_drainable = false,

                                // Request is upgradable. Add upgrade message and break.
                                // Everything remaining in read buffer will be handed to
                                // upgraded Request.
                                MessageType::Stream if this.flow.upgrade.is_some() => {
                                    *this.payload_drainable = false;

                                    // A closing upgrade is the end of the later request's HTTP
                                    // sequence. Do not use its state to encode earlier responses.
                                    if this.codec.has_close_upgrade_intent()
                                        && (!this.state.has_no_active_request()
                                            || !this.messages.is_empty())
                                    {
                                        this.codec
                                            .restore_response_context(previous_response_context);
                                    }

                                    this.messages.push_back(DispatcherMessage::Upgrade(req));
                                    break;
                                }

                                // request is not upgradable
                                MessageType::Payload | MessageType::Stream => {
                                    // PayloadSender and Payload are smart pointers share the
                                    // same state. PayloadSender is attached to dispatcher and used
                                    // to sink new chunked request data to state. Payload is
                                    // attached to Request and passed to Service::call where the
                                    // state can be collected and consumed.
                                    let (sender, payload) = Payload::create(false);
                                    *req.payload() = crate::Payload::H1 { payload };
                                    *this.payload = Some(sender);
                                    *this.payload_drainable = req.chunked().unwrap_or(false);
                                }
                            }

                            // If no request is active and the queue is empty, we can handle
                            // this request immediately without adding it to the queue.
                            //
                            // A blocked write can leave earlier requests in the queue after
                            // the active request finishes. We must handle those requests first.
                            if this.state.has_no_active_request() && this.messages.is_empty() {
                                self.as_mut().handle_request(req, cx)?;

                                // The service can return an empty response on its first poll.
                                // If encoding it reached the watermark, stop decoding so that
                                // poll_response can request a flush before we add more output.
                                if self.pipeline_needs_flush() {
                                    break;
                                }

                                this = self.as_mut().project();
                            } else {
                                if this.codec.has_close_upgrade_intent() {
                                    this.codec
                                        .restore_response_context(previous_response_context);
                                }

                                this.messages.push_back(DispatcherMessage::Item(req));
                            }
                        }

                        Message::Chunk(Some(chunk)) => {
                            if let Some(ref mut payload) = this.payload {
                                payload.feed_data(chunk);
                            } else {
                                self.as_mut().handle_unexpected_payload_error(
                                    "Internal server error: unexpected payload chunk",
                                );
                                break;
                            }
                        }

                        Message::Chunk(None) => {
                            if let Some(mut payload) = this.payload.take() {
                                payload.feed_eof();
                                *this.payload_drainable = false;
                            } else {
                                self.as_mut().handle_unexpected_payload_error(
                                    "Internal server error: unexpected eof",
                                );
                                break;
                            }
                        }
                    }
                }

                // Decode is partial.
                Ok(None) => {
                    if this.payload.is_none()
                        && this.codec.keep_alive()
                        && !this.read_buf.is_empty()
                        && !matches!(this.head_timer, TimerState::Active { .. })
                    {
                        // Subsequent requests on this connection get client deadlines too.
                        if let Some(deadline) = this.config.client_request_deadline() {
                            this.head_timer
                                .set_and_init(cx, sleep_until(deadline.into()), line!());
                        }
                    }

                    // Needs more bytes read for full head.
                    break;
                }

                Err(err) => {
                    self.as_mut().handle_parse_error(err);
                    break;
                }
            }
        }

        Ok(updated)
    }

    #[cold]
    fn handle_unexpected_payload_error(self: Pin<&mut Self>, msg: &'static str) {
        let this = self.project();
        error!("{msg}");
        this.flags.insert(Flags::READ_DISCONNECT);
        this.messages.push_back(DispatcherMessage::Error(
            Response::internal_server_error().drop_body(),
        ));
        *this.error = Some(DispatchError::InternalError);
    }

    #[cold]
    fn handle_parse_error(mut self: Pin<&mut Self>, err: ParseError) {
        match err {
            ParseError::Io(err) => {
                trace!("I/O error: {}", &err);
                self.as_mut().client_disconnected();
                *self.project().error = Some(DispatchError::Io(err));
            }

            ParseError::TooLarge => {
                trace!("request head was too big; returning 431 response");
                let this = self.project();

                if let Some(mut payload) = this.payload.take() {
                    payload.set_error(PayloadError::Overflow);
                }

                // request heads that overflow buffer size return a 431 error
                this.messages
                    .push_back(DispatcherMessage::Error(Response::with_body(
                        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                        (),
                    )));

                this.flags.insert(Flags::READ_DISCONNECT);
                *this.error = Some(ParseError::TooLarge.into());
            }

            err => {
                trace!("parse error {}", &err);
                let this = self.project();

                if let Some(mut payload) = this.payload.take() {
                    payload.set_error(PayloadError::EncodingCorrupted);
                }

                // malformed requests should be responded with 400
                this.messages.push_back(DispatcherMessage::Error(
                    Response::bad_request().drop_body(),
                ));

                this.flags.insert(Flags::READ_DISCONNECT);
                *this.error = Some(err.into());
            }
        }
    }

    fn poll_head_timer(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<(), DispatchError> {
        let this = self.as_mut().project();

        if let TimerState::Active { timer } = this.head_timer {
            if timer.as_mut().poll(cx).is_ready() {
                // Return 408 when a request head takes too long.

                trace!("timed out on slow request; replying with 408 and closing connection");

                let _ = self.as_mut().send_error_response(
                    Response::with_body(StatusCode::REQUEST_TIMEOUT, ()),
                    BoxBody::new(()),
                );

                self.project().flags.insert(Flags::SHUTDOWN);
            }
        };

        Ok(())
    }

    fn poll_ka_timer(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Result<(), DispatchError> {
        let this = self.as_mut().project();
        if let TimerState::Active { timer } = this.ka_timer {
            debug_assert!(
                this.flags.contains(Flags::KEEP_ALIVE),
                "keep-alive flag should be set when timer is active",
            );
            debug_assert!(
                this.state.has_no_active_request(),
                "keep-alive timer is active while processing a request: {:?}",
                this.state,
            );

            // Assert removed by @robjtede on account of issue #2655. There are cases where an I/O
            // flush can be pending after entering the keep-alive state causing the subsequent flush
            // wake up to panic here. This appears to be a Linux-only problem. Leaving original code
            // below for posterity because a simple and reliable test could not be found to trigger
            // the behavior.
            // debug_assert!(
            //     this.write_buf.is_empty(),
            //     "dispatcher should not be in keep-alive phase if write_buf is not empty",
            // );

            // keep-alive timer has timed out
            if timer.as_mut().poll(cx).is_ready() {
                // no tasks at hand
                trace!("timer timed out; closing connection");
                this.flags.insert(Flags::SHUTDOWN);

                if let Some(deadline) = this.config.client_disconnect_deadline() {
                    // start shutdown timeout if enabled
                    this.shutdown_timer
                        .set_and_init(cx, sleep_until(deadline.into()), line!());
                } else {
                    // no shutdown timeout, drop socket
                    this.flags.insert(Flags::WRITE_DISCONNECT);
                }
            }
        }

        Ok(())
    }

    fn poll_shutdown_timer(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Result<(), DispatchError> {
        let this = self.as_mut().project();
        if let TimerState::Active { timer } = this.shutdown_timer {
            debug_assert!(
                this.flags.intersects(Flags::LINGER | Flags::SHUTDOWN),
                "shutdown or linger flag should be set when timer is active",
            );

            if timer.as_mut().poll(cx).is_ready() {
                if this.flags.contains(Flags::LINGER) {
                    trace!("timed-out during linger; shutting down connection");
                    this.flags.remove(Flags::LINGER);
                    this.flags.insert(Flags::SHUTDOWN);
                    this.shutdown_timer.clear(line!());
                } else {
                    trace!("timed-out during shutdown");
                    return Err(DispatchError::DisconnectTimeout);
                }
            }
        }

        Ok(())
    }

    fn poll_graceful_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) {
        let this = self.as_mut().project();

        let notified = this
            .graceful_shutdown
            .as_mut()
            .is_some_and(|signal| signal.as_mut().poll(cx).is_ready());

        if notified {
            *this.graceful_shutdown = None;
            this.flags.remove(Flags::KEEP_ALIVE);
            this.flags.insert(Flags::DRAINING);

            if this.ka_timer.is_enabled() {
                this.ka_timer.clear(line!());
            }
        }
    }

    /// Poll head, keep-alive, and disconnect timer.
    fn poll_timers(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Result<(), DispatchError> {
        self.as_mut().poll_head_timer(cx)?;
        self.as_mut().poll_ka_timer(cx)?;
        self.as_mut().poll_shutdown_timer(cx)?;

        Ok(())
    }

    /// Reads available bytes into the read buffer. Returns `true` on EOF. A connection reset also
    /// returns `true` if this call read any bytes before the reset.
    ///
    /// At EOF, the read buffer can still contain several pipelined requests. The caller stops
    /// reading from the socket and lets `poll_request` continue decoding the buffered bytes.
    #[inline(always)] // TODO: bench this inline
    fn read_available(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Result<bool, DispatchError> {
        let this = self.project();

        if this.flags.contains(Flags::READ_DISCONNECT) || this.codec.http_input_closed() {
            return Ok(false);
        };

        let mut io = Pin::new(this.io.as_mut().unwrap());

        let mut read_some = false;

        loop {
            // Return early when read buf exceed decoder's max buffer size.
            if this.read_buf.len() >= MAX_BUFFER_SIZE {
                // At this point it's not known IO stream is still scheduled to be waked up so
                // force wake up dispatcher just in case.
                //
                // Reason:
                // AsyncRead mostly would only have guarantee wake up when the poll_read
                // return Poll::Pending.
                //
                // Case:
                // When read_buf is beyond max buffer size the early return could be successfully
                // be parsed as a new Request. This case would not generate ParseError::TooLarge and
                // at this point IO stream is not fully read to Pending and would result in
                // dispatcher stuck until timeout (keep-alive).
                //
                // Note:
                // This is a perf choice to reduce branch on <Request as MessageType>::decode.
                //
                // A Request head too large to parse is only checked on `httparse::Status::Partial`.

                match this.payload.as_ref().map(|p| p.need_read(cx)) {
                    // Payload consumer is alive but applying backpressure. Wait for its waker.
                    Some(PayloadStatus::Pause) => {}

                    // Consumer dropped means drain/discard mode; keep polling to make progress.
                    Some(PayloadStatus::Dropped) | Some(PayloadStatus::Read) | None => {
                        cx.waker().wake_by_ref()
                    }
                }

                return Ok(false);
            }

            // grow buffer if necessary.
            let remaining = this.read_buf.capacity() - this.read_buf.len();
            if remaining < LW_BUFFER_SIZE {
                this.read_buf.reserve(HW_BUFFER_SIZE - remaining);
            }

            match tokio_util::io::poll_read_buf(io.as_mut(), cx, this.read_buf) {
                Poll::Ready(Ok(n)) => {
                    // When draining a dropped request payload, keep FINISHED set so the
                    // disconnect/keep-alive decision can be made once the payload is fully drained.
                    if !this.payload.as_ref().is_some_and(|pl| pl.is_dropped()) {
                        this.flags.remove(Flags::FINISHED);
                    }

                    if n == 0 {
                        return Ok(true);
                    }

                    read_some = true;
                }

                Poll::Pending => {
                    return Ok(false);
                }

                Poll::Ready(Err(err)) => {
                    return match err.kind() {
                        // convert WouldBlock error to the same as Pending return
                        io::ErrorKind::WouldBlock => Ok(false),

                        // connection reset after partial read
                        io::ErrorKind::ConnectionReset if read_some => Ok(true),

                        _ => Err(DispatchError::Io(err)),
                    };
                }
            }
        }
    }

    /// call upgrade service with request.
    #[cold]
    fn upgrade(self: Pin<&mut Self>, req: Request) -> U::Future {
        let mut this = self.project();
        this.codec.restore_closing_upgrade_context(&req);
        let mut parts = FramedParts::with_read_buf(
            this.io.take().unwrap(),
            mem::take(this.codec),
            mem::take(this.read_buf),
        );

        this.ensure_body_buffered();

        parts.write_buf = mem::take(this.write_buf);
        let framed = Framed::from_parts(parts);
        this.flow.upgrade.as_ref().unwrap().call((req, framed))
    }
}

impl<T, S, B, X, U> Future for Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,

    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Response: Into<Response<B>>,

    B: MessageBody,

    X: Service<Request, Response = Request>,
    X::Error: Into<Response<BoxBody>>,

    U: Service<(Request, Framed<T, Codec>), Response = ()>,
    U::Error: fmt::Display,
{
    type Output = Result<(), DispatchError>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().project();

        #[cfg(test)]
        {
            *this.poll_count += 1;
        }

        match this.inner.project() {
            DispatcherStateProj::Upgrade { fut: upgrade } => upgrade.poll(cx).map_err(|err| {
                error!("Upgrade handler error: {}", err);
                DispatchError::Upgrade
            }),

            DispatcherStateProj::Normal { mut inner } => {
                trace!("start flags: {:?}", &inner.flags);

                trace_timer_states(
                    "start",
                    &inner.head_timer,
                    &inner.ka_timer,
                    &inner.shutdown_timer,
                );

                inner.as_mut().poll_graceful_shutdown(cx);
                inner.as_mut().poll_timers(cx)?;

                let poll = if inner.flags.contains(Flags::LINGER) {
                    match inner.as_mut().poll_linger(cx)? {
                        Poll::Ready(()) => {
                            cx.waker().wake_by_ref();
                            Poll::Pending
                        }
                        Poll::Pending => Poll::Pending,
                    }
                } else if inner.flags.contains(Flags::SHUTDOWN) {
                    if inner.flags.contains(Flags::WRITE_DISCONNECT) {
                        Poll::Ready(Ok(()))
                    } else {
                        // flush buffer and wait on blocked
                        ready!(inner.as_mut().poll_flush(cx))?;
                        Pin::new(inner.as_mut().project().io.as_mut().unwrap())
                            .poll_shutdown(cx)
                            .map_err(DispatchError::from)
                    }
                } else {
                    // A previous poll may have blocked while flushing response headers. If the
                    // buffer is still at or above the watermark, retry the write before reading
                    // or decoding more requests. Otherwise each poll could add another response.
                    if inner.pipeline_needs_flush() {
                        ready!(inner.as_mut().poll_flush(cx))?;
                    }

                    if inner.state.has_no_active_request()
                        && inner.messages.len() >= MAX_PIPELINED_MESSAGES
                    {
                        // Let poll_response make room in the queue first. Since we skip the
                        // socket read, arrange another poll ourselves to retry it.
                        cx.waker().wake_by_ref();
                    } else if !inner.upgrade_pending() && inner.as_mut().read_available(cx)? {
                        inner
                            .as_mut()
                            .project()
                            .flags
                            .insert(Flags::READ_DISCONNECT);
                    }

                    // after reading something from stream, clear keep-alive timer
                    if !inner.read_buf.is_empty() && inner.flags.contains(Flags::KEEP_ALIVE) {
                        let inner = inner.as_mut().project();
                        inner.flags.remove(Flags::KEEP_ALIVE);
                        inner.ka_timer.clear(line!());
                    }

                    if !inner.flags.contains(Flags::STARTED) {
                        inner.as_mut().project().flags.insert(Flags::STARTED);

                        if let Some(deadline) = inner.config.client_request_deadline() {
                            inner.as_mut().project().head_timer.set_and_init(
                                cx,
                                sleep_until(deadline.into()),
                                line!(),
                            );
                        }
                    }

                    inner.as_mut().poll_request(cx)?;

                    let drain_pending = loop {
                        // At EOF, the rest of the request body may already be in the read buffer.
                        // If decoding paused at the write watermark, let it resume after the flush
                        // before deciding that the body is incomplete.
                        if inner.flags.contains(Flags::READ_DISCONNECT)
                            && !inner.pipeline_needs_flush()
                        {
                            if let Some(mut payload) = inner.as_mut().project().payload.take() {
                                payload.set_error(PayloadError::Incomplete(None));
                                payload.feed_eof();
                            }
                        }

                        // DrainWriteBuf means we paused work to make room for more output.
                        // DoNothing can also leave bytes to flush, but needs no immediate retry.
                        let drain = match inner.as_mut().poll_response(cx)? {
                            PollResponse::DrainWriteBuf => true,

                            PollResponse::DoNothing => {
                                // KEEP_ALIVE is set in send_response_inner if client allows it
                                // FINISHED is set after writing last chunk of response
                                // A partial head uses its own deadline instead of the idle timeout.
                                if inner.flags.contains(Flags::KEEP_ALIVE | Flags::FINISHED)
                                    && !matches!(inner.head_timer, TimerState::Active { .. })
                                {
                                    if let Some(timer) = inner.config.keep_alive_deadline() {
                                        inner.as_mut().project().ka_timer.set_and_init(
                                            cx,
                                            sleep_until(timer.into()),
                                            line!(),
                                        );
                                    }
                                }

                                false
                            }

                            // upgrade request and goes Upgrade variant of DispatcherState.
                            PollResponse::Upgrade(req) => {
                                let upgrade = inner.upgrade(req);
                                self.as_mut()
                                    .project()
                                    .inner
                                    .set(DispatcherState::Upgrade { fut: upgrade });
                                return self.poll(cx);
                            }
                        };

                        let flush_was_ready = inner.as_mut().poll_flush(cx)?.is_ready();

                        // A successful flush does not guarantee another poll. If poll_response
                        // requested a drain, resume work in this poll or the pipeline can stall.
                        if !flush_was_ready || !drain {
                            break drain;
                        }

                        // One socket read can contain several requests. If an empty response
                        // fills the write buffer to its watermark, poll_request stops before
                        // decoding the next request. Finish any active or queued responses
                        // first, then resume decoding here. The client may be waiting for our
                        // responses or may have closed its write half, so we cannot rely on
                        // more input to wake the dispatcher.
                        if inner.state.has_no_active_request()
                            && inner.messages.is_empty()
                            && !inner.read_buf.is_empty()
                        {
                            inner.as_mut().poll_request(cx)?;
                        }
                    };

                    // client is gone
                    if inner.flags.contains(Flags::WRITE_DISCONNECT) {
                        trace!("client is gone; disconnecting");
                        return Poll::Ready(Ok(()));
                    }

                    let inner_p = inner.as_mut().project();

                    // A blocked drain can leave entire requests in the read buffer with no
                    // active service call or queued message. Use the drain result here because
                    // a partial write can reduce the buffer below the watermark before blocking.
                    //
                    // Do not require an empty read buffer. The decoder leaves a partial request
                    // head in the buffer until more bytes arrive. At EOF, no more bytes can
                    // arrive, so waiting for the buffer to empty would stall shutdown.
                    //
                    // RFC 9112 §8 makes an error response optional for an incomplete request.
                    // We finish responding to the complete requests and close without sending
                    // a 400 for the partial head.
                    let idle = !drain_pending
                        && inner_p.state.has_no_active_request()
                        && inner_p.messages.is_empty();

                    // Shutdown only flushes output we have already produced. If half-closures
                    // are allowed, wait until all requests are processed before starting it.
                    if inner_p.flags.contains(Flags::READ_DISCONNECT)
                        && (!inner_p.config.h1_allow_half_closed() || idle)
                    {
                        trace!("read half closed; start shutdown");
                        inner_p.flags.insert(Flags::SHUTDOWN);
                    }

                    // keep-alive and stream errors
                    if idle && inner_p.write_buf.is_empty() && inner_p.write_body.is_none() {
                        if let Some(err) = inner_p.error.take() {
                            error!("stream error: {}", &err);
                            return Poll::Ready(Err(err));
                        }

                        // disconnect if keep-alive is not enabled
                        if inner_p.flags.contains(Flags::FINISHED)
                            && !inner_p.flags.contains(Flags::KEEP_ALIVE)
                            && inner_p.payload.is_none()
                        {
                            inner_p.flags.remove(Flags::FINISHED);
                            inner_p.flags.insert(Flags::SHUTDOWN);
                            return self.poll(cx);
                        }

                        // disconnect if shutdown
                        if inner_p.flags.contains(Flags::SHUTDOWN) {
                            return self.poll(cx);
                        }
                    }

                    trace_timer_states(
                        "end",
                        inner_p.head_timer,
                        inner_p.ka_timer,
                        inner_p.shutdown_timer,
                    );

                    if inner_p.flags.intersects(Flags::LINGER | Flags::SHUTDOWN) {
                        cx.waker().wake_by_ref();
                    }
                    Poll::Pending
                };

                trace!("end flags: {:?}", &inner.flags);

                poll
            }
        }
    }
}

#[derive(Debug)]
enum ChunkDisposition {
    /// The chunk is stored in `write_body` for direct writing.
    WriteDirectly,

    /// The caller must encode this chunk into `write_buf`.
    NeedsBuffering(Bytes),
}

/// Stores a large chunk of a fixed-length body in `write_body` without copying it into `write_buf`.
///
/// Returns `WriteDirectly` if the chunk was stored, or `NeedsBuffering(chunk)` for the caller to encode
/// into `write_buf`.
///
/// Chunks smaller than `min_len` are always buffered. Connections without vectored writes also use
/// the buffer, so the head and body can be passed to the I/O in one write.
///
/// Uniquely owned chunks with spare capacity are also buffered. For example, the `String` produced
/// by JSON serialization can have more capacity than the body needs. Copying its contents into
/// `write_buf` lets the original allocation be freed instead of retaining that spare capacity while
/// the body is pending.
fn prepare_chunk(
    codec: &mut Codec,
    write_body: &mut Option<Bytes>,
    write_vectored: bool,
    min_len: usize,
    chunk: Bytes,
) -> ChunkDisposition {
    if chunk.len() < min_len || !write_vectored {
        return ChunkDisposition::NeedsBuffering(chunk);
    }

    let chunk = match chunk.try_into_mut() {
        Ok(buf) if buf.capacity() > buf.len() => {
            return ChunkDisposition::NeedsBuffering(buf.freeze());
        }
        Ok(buf) => buf.freeze(),
        Err(chunk) => chunk,
    };

    match codec.encoder.try_take_chunk(&chunk) {
        Some(body) => {
            *write_body = Some(body);
            ChunkDisposition::WriteDirectly
        }
        None => ChunkDisposition::NeedsBuffering(chunk),
    }
}

fn should_close_for_unread_payload(
    payload: Option<&PayloadSender>,
    payload_drainable: bool,
) -> bool {
    let payload_unfinished = payload.is_some();
    let drain_payload = payload.is_some_and(|pl| pl.is_dropped()) && payload_drainable;

    payload_unfinished && !drain_payload
}

#[allow(dead_code)]
fn trace_timer_states(
    label: &str,
    head_timer: &TimerState,
    ka_timer: &TimerState,
    shutdown_timer: &TimerState,
) {
    trace!("{} timers:", label);

    if head_timer.is_enabled() {
        trace!("  head {}", &head_timer);
    }

    if ka_timer.is_enabled() {
        trace!("  keep-alive {}", &ka_timer);
    }

    if shutdown_timer.is_enabled() {
        trace!("  shutdown {}", &shutdown_timer);
    }
}

#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod dispatcher_tests;

#[cfg(test)]
#[path = "dispatcher_buffer_tests.rs"]
mod buffer_tests;
