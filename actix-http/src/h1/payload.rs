//! Payload stream

use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt,
    pin::Pin,
    rc::{Rc, Weak},
    task::{Context, Poll, Waker},
};

use bytes::Bytes;
use futures_core::Stream;

use crate::error::PayloadError;

/// max buffer size 32k
pub(crate) const MAX_BUFFER_SIZE: u128 = 32_768;

#[derive(Debug, PartialEq, Eq)]
pub enum PayloadStatus {
    Read,
    Pause,
    Dropped,
}

/// Buffered stream of bytes chunks
///
/// Payload stores chunks in a vector. First chunk can be received with `poll_next`. Payload does
/// not notify current task when new data is available.
///
/// Payload can be used as `Response` body stream.
pub struct Payload {
    inner: Rc<RefCell<Inner>>,
}

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Ok(inner) = self.inner.try_borrow() else {
            return f.write_str("Payload { inner: <borrowed> }");
        };

        let len = inner.len;
        let eof = inner.eof;
        let has_error = inner.err.is_some();
        let sender_closed = inner.sender_closed;
        let need_read = inner.need_read;

        // The writer can call back into the sender during formatting.
        drop(inner);

        f.debug_struct("Payload")
            .field("len", &len)
            .field("eof", &eof)
            .field("has_error", &has_error)
            .field("sender_closed", &sender_closed)
            .field("need_read", &need_read)
            .finish_non_exhaustive()
    }
}

impl Payload {
    /// Creates a payload stream.
    ///
    /// This method construct two objects responsible for bytes stream generation:
    /// - `PayloadSender` - *Sender* side of the stream
    /// - `Payload` - *Receiver* side of the stream
    pub fn create(eof: bool) -> (PayloadSender, Payload) {
        let shared = Rc::new(RefCell::new(Inner::new(eof)));

        (
            PayloadSender::new(Rc::downgrade(&shared)),
            Payload { inner: shared },
        )
    }

    /// Creates an empty payload.
    pub(crate) fn empty() -> Payload {
        Payload {
            inner: Rc::new(RefCell::new(Inner::new(true))),
        }
    }

    /// Length of the data in this payload
    #[cfg(test)]
    pub fn len(&self) -> usize {
        usize::try_from(self.inner.borrow().len).unwrap_or(usize::MAX)
    }

    /// Is payload empty
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.inner.borrow().len == 0
    }

    /// Put unused data back to payload
    #[inline]
    pub fn unread_data(&mut self, data: Bytes) {
        self.inner.borrow_mut().unread_data(data);
    }
}

impl Stream for Payload {
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, PayloadError>>> {
        Pin::new(&mut *self.inner.borrow_mut()).poll_next(cx)
    }
}

/// Sender part of the payload stream
pub struct PayloadSender {
    inner: Weak<RefCell<Inner>>,
}

impl PayloadSender {
    fn new(inner: Weak<RefCell<Inner>>) -> Self {
        Self { inner }
    }

    #[inline]
    pub fn set_error(&mut self, err: PayloadError) {
        if let Some(shared) = self.inner.upgrade() {
            shared.borrow_mut().set_error(err)
        }
    }

    #[inline]
    pub fn feed_eof(&mut self) {
        if let Some(shared) = self.inner.upgrade() {
            shared.borrow_mut().feed_eof()
        }
    }

    #[inline]
    pub fn feed_data(&mut self, data: Bytes) {
        if let Some(shared) = self.inner.upgrade() {
            shared.borrow_mut().feed_data(data)
        }
    }

    #[allow(clippy::needless_pass_by_ref_mut)]
    #[inline]
    pub fn need_read(&self, cx: &mut Context<'_>) -> PayloadStatus {
        // we check need_read only if Payload (other side) is alive,
        // otherwise always return true (consume payload)
        if let Some(shared) = self.inner.upgrade() {
            if shared.borrow().need_read {
                PayloadStatus::Read
            } else {
                shared.borrow_mut().register_io(cx);
                PayloadStatus::Pause
            }
        } else {
            PayloadStatus::Dropped
        }
    }

    #[inline]
    pub fn is_dropped(&self) -> bool {
        self.inner.strong_count() == 0
    }
}

impl Drop for PayloadSender {
    fn drop(&mut self) {
        if let Some(shared) = self.inner.upgrade() {
            shared.borrow_mut().close_sender();
        }
    }
}

struct Inner {
    // Shared chunks can represent more bytes than fit in the address space.
    len: u128,
    eof: bool,
    err: Option<PayloadError>,
    sender_closed: bool,
    need_read: bool,
    items: VecDeque<Bytes>,
    task: Option<Waker>,
    io_task: Option<Waker>,
}

impl Inner {
    fn new(eof: bool) -> Self {
        Inner {
            eof,
            len: 0,
            err: None,
            sender_closed: eof,
            items: VecDeque::new(),
            need_read: true,
            task: None,
            io_task: None,
        }
    }

    /// Wake up future waiting for payload data to be available.
    fn wake(&mut self) {
        if let Some(waker) = self.task.take() {
            waker.wake();
        }
    }

    /// Wake up future feeding data to Payload.
    fn wake_io(&mut self) {
        if let Some(waker) = self.io_task.take() {
            waker.wake();
        }
    }

    /// Register future waiting data from payload.
    /// Waker would be used in `Inner::wake`
    fn register(&mut self, cx: &Context<'_>) {
        if self.task.as_ref().is_none_or(|w| !cx.waker().will_wake(w)) {
            self.task = Some(cx.waker().clone());
        }
    }

    // Register future feeding data to payload.
    /// Waker would be used in `Inner::wake_io`
    fn register_io(&mut self, cx: &Context<'_>) {
        if self
            .io_task
            .as_ref()
            .is_none_or(|w| !cx.waker().will_wake(w))
        {
            self.io_task = Some(cx.waker().clone());
        }
    }

    #[inline]
    fn set_error(&mut self, err: PayloadError) {
        self.sender_closed = true;
        self.err = Some(err);
        self.wake();
    }

    fn close_sender(&mut self) {
        if !self.sender_closed {
            self.err = Some(PayloadError::Incomplete(None));
        }

        self.feed_eof();
    }

    #[inline]
    fn feed_eof(&mut self) {
        self.sender_closed = true;
        self.eof = true;
        self.wake();
    }

    #[inline]
    fn feed_data(&mut self, data: Bytes) {
        self.len += data.len() as u128;
        self.items.push_back(data);
        self.need_read = self.len < MAX_BUFFER_SIZE;
        self.wake();
    }

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &Context<'_>,
    ) -> Poll<Option<Result<Bytes, PayloadError>>> {
        if let Some(data) = self.items.pop_front() {
            self.len -= data.len() as u128;
            self.need_read = self.len < MAX_BUFFER_SIZE;

            if self.need_read && !self.eof {
                self.register(cx);
            }
            self.wake_io();
            Poll::Ready(Some(Ok(data)))
        } else if let Some(err) = self.err.take() {
            Poll::Ready(Some(Err(err)))
        } else if self.eof {
            Poll::Ready(None)
        } else {
            self.need_read = true;
            self.register(cx);
            self.wake_io();
            Poll::Pending
        }
    }

    fn unread_data(&mut self, data: Bytes) {
        self.len += data.len() as u128;
        self.items.push_front(data);
        self.need_read = self.len < MAX_BUFFER_SIZE;
    }
}

#[cfg(test)]
mod tests {
    use std::{task::Poll, time::Duration};

    use actix_utils::future::poll_fn;
    use futures_test::task::noop_context;
    use futures_util::{FutureExt, StreamExt};
    use static_assertions::{assert_impl_all, assert_not_impl_any};
    use tokio::{
        sync::oneshot,
        task::{spawn_local, JoinHandle},
        time::timeout,
    };
    use tokio_test::{assert_pending, assert_ready};

    use super::*;

    assert_impl_all!(Payload: Unpin);
    assert_not_impl_any!(Payload: Send, Sync);

    assert_impl_all!(Inner: Unpin, Send, Sync);

    const WAKE_TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn debug_allows_reentrant_feed_data() {
        use std::fmt::Write as _;

        struct PayloadWriter(PayloadSender);

        impl fmt::Write for PayloadWriter {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                self.0.feed_data(Bytes::copy_from_slice(s.as_bytes()));
                Ok(())
            }
        }

        let (sender, payload) = Payload::create(false);

        write!(PayloadWriter(sender), "{payload:?}").unwrap();
        assert!(!payload.is_empty());
    }

    fn prepare_waking_test(
        mut payload: Payload,
        expected: Option<Result<(), ()>>,
    ) -> (oneshot::Receiver<()>, JoinHandle<()>) {
        let (tx, rx) = oneshot::channel();

        let handle = spawn_local(async move {
            // Make sure to poll once to set the waker
            poll_fn(|cx| {
                assert_pending!(payload.poll_next_unpin(cx));
                Poll::Ready(())
            })
            .await;
            tx.send(()).unwrap();

            // The test runtime is single-threaded, so this won't race with `rx.await`.
            let mut pend_once = false;
            poll_fn(|_| {
                if pend_once {
                    Poll::Ready(())
                } else {
                    // Return pending without storing wakers, we already did on the previous
                    // `poll_fn`, now this task will only continue if the `sender` wakes us
                    pend_once = true;
                    Poll::Pending
                }
            })
            .await;

            let got = payload.next().now_or_never().unwrap();
            match expected {
                Some(Ok(_)) => assert!(got.unwrap().is_ok()),
                Some(Err(_)) => assert!(got.unwrap().is_err()),
                None => assert!(got.is_none()),
            }
        });
        (rx, handle)
    }

    #[tokio::test(flavor = "local")]
    async fn wake_on_error() {
        let (mut sender, payload) = Payload::create(false);
        let (rx, handle) = prepare_waking_test(payload, Some(Err(())));

        rx.await.unwrap();
        sender.set_error(PayloadError::Incomplete(None));
        timeout(WAKE_TIMEOUT, handle).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn wake_on_eof() {
        let (mut sender, payload) = Payload::create(false);
        let (rx, handle) = prepare_waking_test(payload, None);

        rx.await.unwrap();
        sender.feed_eof();
        timeout(WAKE_TIMEOUT, handle).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn wake_on_sender_drop() {
        let (sender, payload) = Payload::create(false);
        let (rx, handle) = prepare_waking_test(payload, Some(Err(())));

        rx.await.unwrap();
        drop(sender);
        timeout(WAKE_TIMEOUT, handle).await.unwrap().unwrap();
    }

    #[test]
    fn sender_drop_ends_payload_after_incomplete_error() {
        let (sender, mut payload) = Payload::create(false);
        let mut cx = noop_context();

        drop(sender);

        assert!(matches!(
            payload.poll_next_unpin(&mut cx),
            Poll::Ready(Some(Err(PayloadError::Incomplete(None))))
        ));
        assert!(assert_ready!(payload.poll_next_unpin(&mut cx)).is_none());
    }

    #[test]
    fn sender_drop_ends_payload_after_explicit_error() {
        let (mut sender, mut payload) = Payload::create(false);
        let mut cx = noop_context();

        sender.set_error(PayloadError::Overflow);
        drop(sender);

        assert!(matches!(
            payload.poll_next_unpin(&mut cx),
            Poll::Ready(Some(Err(PayloadError::Overflow)))
        ));
        assert!(assert_ready!(payload.poll_next_unpin(&mut cx)).is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn backpressure_tracks_more_than_four_gibibytes() {
        let (mut sender, mut payload) = Payload::create(false);
        let chunk = Bytes::from(vec![0; 1 << 20]);
        let mut cx = noop_context();

        for _ in 0..4096 {
            sender.feed_data(chunk.clone());
        }
        assert_eq!(sender.need_read(&mut cx), PayloadStatus::Pause);

        payload.unread_data(chunk.clone());
        for _ in 0..4096 {
            payload.next().await.unwrap().unwrap();
        }
        assert_eq!(sender.need_read(&mut cx), PayloadStatus::Pause);

        payload.next().await.unwrap().unwrap();
        assert_eq!(sender.need_read(&mut cx), PayloadStatus::Read);
    }

    #[tokio::test(flavor = "local")]
    async fn unread_data_applies_backpressure() {
        let (sender, mut payload) = Payload::create(false);
        let mut cx = noop_context();

        payload.unread_data(Bytes::from(vec![0; 40_000]));
        assert_eq!(sender.need_read(&mut cx), PayloadStatus::Pause);

        payload.next().await.unwrap().unwrap();
        assert_eq!(sender.need_read(&mut cx), PayloadStatus::Read);
    }

    #[tokio::test(flavor = "local")]
    async fn test_unread_data() {
        let (_, mut payload) = Payload::create(false);

        payload.unread_data(Bytes::from("data"));
        assert!(!payload.is_empty());
        assert_eq!(payload.len(), 4);

        assert_eq!(
            Bytes::from("data"),
            poll_fn(|cx| Pin::new(&mut payload).poll_next(cx))
                .await
                .unwrap()
                .unwrap()
        );
    }
}
