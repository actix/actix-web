use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll},
};

use actix_codec::{AsyncRead, AsyncWrite, Framed};
use actix_service::{IntoService, Service};
use pin_project_lite::pin_project;

use super::{Codec, Frame, Message};

pin_project! {
    pub struct Dispatcher<S, T>
    where
        S: Service<Frame, Response = Message>,
        S: 'static,
        T: AsyncRead,
        T: AsyncWrite,
    {
        #[pin]
        inner: inner::Dispatcher<S, T, Codec, Message>,
    }
}

impl<S, T> Dispatcher<S, T>
where
    T: AsyncRead + AsyncWrite,
    S: Service<Frame, Response = Message>,
    S::Future: 'static,
    S::Error: 'static,
{
    pub fn new<F: IntoService<S, Frame>>(io: T, service: F) -> Self {
        Dispatcher {
            inner: inner::Dispatcher::new(Framed::new(io, Codec::new()), service),
        }
    }

    pub fn with<F: IntoService<S, Frame>>(framed: Framed<T, Codec>, service: F) -> Self {
        Dispatcher {
            inner: inner::Dispatcher::new(framed, service),
        }
    }
}

impl<S, T> Future for Dispatcher<S, T>
where
    T: AsyncRead + AsyncWrite,
    S: Service<Frame, Response = Message>,
    S::Future: 'static,
    S::Error: 'static,
{
    type Output = Result<(), inner::DispatcherError<S::Error, Codec, Message>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.project().inner.poll(cx)
    }
}

/// Framed dispatcher service and related utilities.
mod inner {
    // allow dead code since this mod was ripped from actix-utils
    #![allow(dead_code)]

    use core::{
        fmt,
        future::Future,
        mem,
        pin::Pin,
        task::{Context, Poll},
    };

    use actix_codec::Framed;
    use actix_service::{IntoService, Service};
    use futures_core::stream::Stream;
    use local_channel::mpsc;
    use pin_project_lite::pin_project;
    use tokio::{
        io::{AsyncRead, AsyncWrite},
        task::spawn_local,
    };
    use tokio_util::codec::{Decoder, Encoder};
    use tracing::debug;

    use crate::{body::BoxBody, Response};

    /// Limit active service calls and queued replies per connection.
    pub(super) const MAX_IN_FLIGHT: usize = 16;

    /// Framed transport errors
    pub enum DispatcherError<E, U, I>
    where
        U: Encoder<I> + Decoder,
    {
        /// Inner service error.
        Service(E),

        /// Frame encoding error.
        Encoder(<U as Encoder<I>>::Error),

        /// Frame decoding error.
        Decoder(<U as Decoder>::Error),
    }

    impl<E, U, I> From<E> for DispatcherError<E, U, I>
    where
        U: Encoder<I> + Decoder,
    {
        fn from(err: E) -> Self {
            DispatcherError::Service(err)
        }
    }

    impl<E, U, I> fmt::Debug for DispatcherError<E, U, I>
    where
        E: fmt::Debug,
        U: Encoder<I> + Decoder,
        <U as Encoder<I>>::Error: fmt::Debug,
        <U as Decoder>::Error: fmt::Debug,
    {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            match *self {
                DispatcherError::Service(ref err) => {
                    write!(fmt, "DispatcherError::Service({err:?})")
                }
                DispatcherError::Encoder(ref err) => {
                    write!(fmt, "DispatcherError::Encoder({err:?})")
                }
                DispatcherError::Decoder(ref err) => {
                    write!(fmt, "DispatcherError::Decoder({err:?})")
                }
            }
        }
    }

    impl<E, U, I> fmt::Display for DispatcherError<E, U, I>
    where
        E: fmt::Display,
        U: Encoder<I> + Decoder,
        <U as Encoder<I>>::Error: fmt::Debug,
        <U as Decoder>::Error: fmt::Debug,
    {
        fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            match *self {
                DispatcherError::Service(ref err) => write!(fmt, "{err}"),
                DispatcherError::Encoder(ref err) => write!(fmt, "{err:?}"),
                DispatcherError::Decoder(ref err) => write!(fmt, "{err:?}"),
            }
        }
    }

    impl<E, U, I> From<DispatcherError<E, U, I>> for Response<BoxBody>
    where
        E: fmt::Debug + fmt::Display,
        U: Encoder<I> + Decoder,
        <U as Encoder<I>>::Error: fmt::Debug,
        <U as Decoder>::Error: fmt::Debug,
    {
        fn from(err: DispatcherError<E, U, I>) -> Self {
            Response::internal_server_error().set_body(BoxBody::new(err.to_string()))
        }
    }

    /// Message type wrapper for signalling end of message stream.
    pub enum Message<T> {
        /// Message item.
        Item(T),

        /// The service task ended without a reply.
        Cancelled,

        /// Signal from service to flush all messages and stop processing.
        Close,
    }

    struct ServiceCall<I, E> {
        tx: mpsc::Sender<Result<Message<I>, E>>,
        completed: bool,
    }

    impl<I, E> ServiceCall<I, E> {
        fn complete(mut self, result: Result<I, E>) {
            self.completed = true;
            let _ = self.tx.send(result.map(Message::Item));
        }
    }

    impl<I, E> Drop for ServiceCall<I, E> {
        fn drop(&mut self) {
            // Wake the dispatcher to release the slot if the service future panics or is dropped.
            if !self.completed {
                let _ = self.tx.send(Ok(Message::Cancelled));
            }
        }
    }

    pin_project! {
        /// A future that reads frames from a [`Framed`] object and passes them to a [`Service`].
        pub struct Dispatcher<S, T, U, I>
        where
            S: Service<<U as Decoder>::Item, Response = I>,
            S::Error: 'static,
            S::Future: 'static,
            T: AsyncRead,
            T: AsyncWrite,
            U: Encoder<I>,
            U: Decoder,
            I: 'static,
            <U as Encoder<I>>::Error: fmt::Debug,
        {
            service: S,
            in_flight: usize,
            state: State<S, U, I>,
            #[pin]
            framed: Framed<T, U>,
            rx: mpsc::Receiver<Result<Message<I>, S::Error>>,
            tx: mpsc::Sender<Result<Message<I>, S::Error>>,
        }
    }

    enum State<S, U, I>
    where
        S: Service<<U as Decoder>::Item>,
        U: Encoder<I> + Decoder,
    {
        Processing,
        Error(DispatcherError<S::Error, U, I>),
        FramedError(DispatcherError<S::Error, U, I>),
        FlushAndStop,
        Draining,
        Stopping,
    }

    impl<S, U, I> State<S, U, I>
    where
        S: Service<<U as Decoder>::Item>,
        U: Encoder<I> + Decoder,
    {
        fn take_error(&mut self) -> DispatcherError<S::Error, U, I> {
            match mem::replace(self, State::Processing) {
                State::Error(err) => err,
                _ => panic!(),
            }
        }

        fn take_framed_error(&mut self) -> DispatcherError<S::Error, U, I> {
            match mem::replace(self, State::Processing) {
                State::FramedError(err) => err,
                _ => panic!(),
            }
        }
    }

    impl<S, T, U, I> Dispatcher<S, T, U, I>
    where
        S: Service<<U as Decoder>::Item, Response = I>,
        S::Error: 'static,
        S::Future: 'static,
        T: AsyncRead + AsyncWrite,
        U: Decoder + Encoder<I>,
        I: 'static,
        <U as Decoder>::Error: fmt::Debug,
        <U as Encoder<I>>::Error: fmt::Debug,
    {
        /// Create new `Dispatcher`.
        pub fn new<F>(framed: Framed<T, U>, service: F) -> Self
        where
            F: IntoService<S, <U as Decoder>::Item>,
        {
            let (tx, rx) = mpsc::channel();
            Dispatcher {
                framed,
                rx,
                tx,
                service: service.into_service(),
                in_flight: 0,
                state: State::Processing,
            }
        }

        /// Construct new `Dispatcher` instance with customer `mpsc::Receiver`
        pub fn with_rx<F>(
            framed: Framed<T, U>,
            service: F,
            rx: mpsc::Receiver<Result<Message<I>, S::Error>>,
        ) -> Self
        where
            F: IntoService<S, <U as Decoder>::Item>,
        {
            let tx = rx.sender();
            Dispatcher {
                framed,
                rx,
                tx,
                service: service.into_service(),
                in_flight: 0,
                state: State::Processing,
            }
        }

        /// Get sender handle.
        pub fn tx(&self) -> mpsc::Sender<Result<Message<I>, S::Error>> {
            self.tx.clone()
        }

        /// Get reference to a service wrapped by `Dispatcher` instance.
        pub fn service(&self) -> &S {
            &self.service
        }

        /// Get mutable reference to a service wrapped by `Dispatcher` instance.
        pub fn service_mut(&mut self) -> &mut S {
            &mut self.service
        }

        /// Get reference to a framed instance wrapped by `Dispatcher` instance.
        pub fn framed(&self) -> &Framed<T, U> {
            &self.framed
        }

        /// Get mutable reference to a framed instance wrapped by `Dispatcher` instance.
        pub fn framed_mut(&mut self) -> &mut Framed<T, U> {
            &mut self.framed
        }

        fn read_blocked(&self) -> bool {
            self.in_flight >= MAX_IN_FLIGHT || self.framed.is_write_buf_full()
        }

        /// Reads frames and dispatches them to the service.
        ///
        /// Returns `true` if EOF or an error changed the dispatcher state. Restart the dispatch
        /// loop immediately to handle the new state. On `false`, reads are pending or blocked. Call
        /// `poll_write()` next, even if this call dispatched frames.
        fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> bool
        where
            S: Service<<U as Decoder>::Item, Response = I>,
            S::Error: 'static,
            S::Future: 'static,
            T: AsyncRead + AsyncWrite,
            U: Decoder + Encoder<I>,
            I: 'static,
            <U as Encoder<I>>::Error: fmt::Debug,
        {
            loop {
                if self.read_blocked() {
                    return false;
                }

                let this = self.as_mut().project();
                match this.service.poll_ready(cx) {
                    Poll::Ready(Ok(_)) => {
                        let item = match this.framed.next_item(cx) {
                            Poll::Ready(Some(Ok(el))) => el,
                            Poll::Ready(Some(Err(err))) => {
                                *this.state = State::FramedError(DispatcherError::Decoder(err));
                                return true;
                            }
                            Poll::Pending => return false,
                            Poll::Ready(None) => {
                                *this.state = State::Draining;
                                return true;
                            }
                        };

                        let fut = this.service.call(item);
                        let call = ServiceCall {
                            tx: this.tx.clone(),
                            completed: false,
                        };

                        *this.in_flight += 1;
                        spawn_local(async move {
                            call.complete(fut.await);
                        });
                    }
                    Poll::Pending => return false,
                    Poll::Ready(Err(err)) => {
                        *this.state = State::Error(DispatcherError::Service(err));
                        return true;
                    }
                }
            }
        }

        /// Encodes service replies and flushes the transport.
        ///
        /// Returns `true` if the dispatcher changed state or writes unblocked reads. Restart the
        /// dispatch loop immediately in either case. On `false`, return `Poll::Pending` and wait
        /// for a wake-up, even if this call wrote replies.
        fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> bool
        where
            S: Service<<U as Decoder>::Item, Response = I>,
            S::Error: 'static,
            S::Future: 'static,
            T: AsyncRead + AsyncWrite,
            U: Decoder + Encoder<I>,
            I: 'static,
            <U as Encoder<I>>::Error: fmt::Debug,
        {
            let was_blocked = self.read_blocked();

            loop {
                let mut this = self.as_mut().project();
                while !this.framed.is_write_buf_full() {
                    match Pin::new(&mut this.rx).poll_next(cx) {
                        Poll::Ready(Some(Ok(Message::Item(msg)))) => {
                            if let Err(err) = this.framed.as_mut().write(msg) {
                                *this.state = State::FramedError(DispatcherError::Encoder(err));
                                return true;
                            }

                            *this.in_flight -= 1;
                        }
                        Poll::Ready(Some(Ok(Message::Cancelled))) => {
                            *this.in_flight -= 1;
                        }
                        Poll::Ready(Some(Ok(Message::Close))) => {
                            *this.state = State::FlushAndStop;
                            return true;
                        }
                        Poll::Ready(Some(Err(err))) => {
                            *this.state = State::Error(DispatcherError::Service(err));
                            return true;
                        }
                        Poll::Ready(None) | Poll::Pending => break,
                    }
                }

                // After EOF, flush the transport once all replies have been encoded.
                if matches!(this.state, State::Draining) && *this.in_flight == 0 {
                    *this.state = State::Stopping;
                    return true;
                }

                if !this.framed.is_write_buf_empty() {
                    match this.framed.flush(cx) {
                        Poll::Pending => break,
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(err)) => {
                            debug!("Error sending data: {:?}", err);
                            *this.state = State::FramedError(DispatcherError::Encoder(err));
                            return true;
                        }
                    }
                } else {
                    break;
                }
            }

            // Retry reads now if they stopped before registering a read waker.
            was_blocked && !self.read_blocked()
        }
    }

    impl<S, T, U, I> Future for Dispatcher<S, T, U, I>
    where
        S: Service<<U as Decoder>::Item, Response = I>,
        S::Error: 'static,
        S::Future: 'static,
        T: AsyncRead + AsyncWrite,
        U: Decoder + Encoder<I>,
        I: 'static,
        <U as Encoder<I>>::Error: fmt::Debug,
        <U as Decoder>::Error: fmt::Debug,
    {
        type Output = Result<(), DispatcherError<S::Error, U, I>>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            loop {
                let this = self.as_mut().project();

                return match this.state {
                    State::Processing => {
                        if self.as_mut().poll_read(cx) || self.as_mut().poll_write(cx) {
                            continue;
                        } else {
                            Poll::Pending
                        }
                    }
                    State::Error(_) => {
                        // flush write buffer
                        if !this.framed.is_write_buf_empty() && this.framed.flush(cx).is_pending() {
                            return Poll::Pending;
                        }
                        Poll::Ready(Err(this.state.take_error()))
                    }
                    State::FlushAndStop => {
                        if !this.framed.is_write_buf_empty() {
                            this.framed.flush(cx).map(|res| {
                                if let Err(err) = res {
                                    debug!("Error sending data: {:?}", err);
                                }

                                Ok(())
                            })
                        } else {
                            Poll::Ready(Ok(()))
                        }
                    }
                    State::FramedError(_) => Poll::Ready(Err(this.state.take_framed_error())),
                    State::Draining => {
                        if self.as_mut().poll_write(cx) {
                            continue;
                        }

                        Poll::Pending
                    }
                    State::Stopping => this.framed.flush(cx).map_err(DispatcherError::Encoder),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        future::{poll_fn, Future},
        io,
        pin::pin,
        rc::Rc,
        task::{Context, Poll},
        time::Duration,
    };

    use actix_codec::Framed;
    use actix_service::fn_service;
    use bytes::Bytes;
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{duplex, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
    use tokio_util::future::FutureExt as _;

    use super::inner::MAX_IN_FLIGHT;
    use crate::ws::{Codec, Dispatcher, Frame, Message};

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn dispatcher_resumes_reading_after_service_panics() {
        let (server, client) = duplex(1024);
        let mut client = Framed::new(client, Codec::new().client_mode());
        let service = fn_service(|frame| async move {
            let Frame::Ping(payload) = frame else {
                panic!("expected a ping");
            };

            assert!(!payload.is_empty(), "intentional service panic");
            Ok::<_, io::Error>(Message::Pong(payload))
        });

        tokio::task::spawn_local(Dispatcher::new(server, service));

        for _ in 0..MAX_IN_FLIGHT {
            client.send(Message::Ping(Bytes::new())).await.unwrap();
        }

        client.send(Message::Ping("hello".into())).await.unwrap();

        let reply = client
            .next()
            .timeout(Duration::from_secs(1))
            .await
            .expect("dispatcher stopped reading after service panics");

        assert!(matches!(reply, Some(Ok(Frame::Pong(payload))) if payload == "hello"));
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn dispatcher_writes_replies_before_finishing_on_eof() {
        let (mut peer, io) = duplex(64);

        // Send three masked, empty pings and close only the peer's write side.
        peer.write_all(&[0x89, 0x80, 0, 0, 0, 0].repeat(3))
            .await
            .unwrap();
        peer.shutdown().await.unwrap();

        let service = fn_service(|_| async { Ok::<_, io::Error>(Message::Pong(Bytes::new())) });

        Dispatcher::new(io, service)
            .timeout(Duration::from_secs(1))
            .await
            .expect("dispatcher did not finish after EOF")
            .unwrap();

        let mut replies = Vec::new();
        peer.read_to_end(&mut replies).await.unwrap();
        assert_eq!(replies, [0x8a, 0].repeat(3));
    }

    /// Transport that always accepts reads and never accepts writes.
    struct SilentWrite {
        data: Bytes,
        read: usize,
    }

    impl AsyncRead for SilentWrite {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if this.read == this.data.len() {
                return Poll::Pending;
            }

            let end = this.data.len().min(this.read + buf.remaining());
            buf.put_slice(&this.data[this.read..end]);
            this.read = end;
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for SilentWrite {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    // A peer that sends frames but never reads replies must not make the dispatcher queue
    // every reply and keep reading.
    #[tokio::test(flavor = "local")]
    async fn dispatcher_stops_reading_when_peer_does_not_read() {
        const FRAMES: usize = 200;

        let mut data = Vec::with_capacity(FRAMES * 131);
        for _ in 0..FRAMES {
            // FIN + ping, masked, length 125, then the payload.
            data.extend_from_slice(&[0x89, 0xfd, 0, 0, 0, 0]);
            data.extend_from_slice(&[0; 125]);
        }

        let called = Rc::new(Cell::new(0));
        let service = fn_service({
            let called = Rc::clone(&called);
            move |_| {
                called.set(called.get() + 1);
                async { Ok::<_, io::Error>(Message::Pong(Bytes::new())) }
            }
        });

        let mut dispatcher = pin!(Dispatcher::new(
            SilentWrite {
                data: Bytes::from(data),
                read: 0,
            },
            service,
        ));

        // One poll must leave some frames unread while the write side is blocked.
        poll_fn(|cx| {
            let _ = Future::poll(dispatcher.as_mut(), cx);
            Poll::Ready(())
        })
        .await;

        assert!(
            called.get() < FRAMES,
            "dispatcher read {} of {FRAMES} frames from a peer that never read",
            called.get()
        );
    }
}
