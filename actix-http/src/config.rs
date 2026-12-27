use std::{
    fmt,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    rc::Rc,
    sync::OnceLock,
    time::{Duration, Instant},
};

use bytes::BytesMut;

use crate::{
    date::{DateService, DATE_VALUE_LENGTH},
    KeepAlive,
};

pub(crate) type GracefulShutdownFuture = Pin<Box<dyn Future<Output = ()>>>;

#[derive(Clone)]
pub(crate) struct GracefulShutdownSignal(Rc<dyn Fn() -> GracefulShutdownFuture>);

impl GracefulShutdownSignal {
    pub(crate) fn new<F, Fut>(signal: F) -> Self
    where
        F: Fn() -> Fut + 'static,
        Fut: Future<Output = ()> + 'static,
    {
        Self(Rc::new(move || Box::pin(signal())))
    }

    fn notified(&self) -> GracefulShutdownFuture {
        (self.0)()
    }
}

impl fmt::Debug for GracefulShutdownSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GracefulShutdownSignal")
            .finish_non_exhaustive()
    }
}

/// Default HTTP/2 initial connection-level flow control window size.
///
/// Matches awc's defaults to avoid poor throughput on high-BDP links.
pub(crate) const DEFAULT_H2_CONN_WINDOW_SIZE: u32 = 1024 * 1024 * 2; // 2MiB

/// Default HTTP/2 initial stream-level flow control window size.
///
/// Matches awc's defaults to avoid poor throughput on high-BDP links.
pub(crate) const DEFAULT_H2_STREAM_WINDOW_SIZE: u32 = 1024 * 1024; // 1MiB

/// Default HTTP/1 response write buffer size.
pub(crate) const DEFAULT_H1_WRITE_BUFFER_SIZE: usize = 32_768;

/// A builder for creating a [`ServiceConfig`]
#[derive(Default, Debug)]
pub struct ServiceConfigBuilder {
    inner: Inner,
}

impl ServiceConfigBuilder {
    /// Creates a new, default, [`ServiceConfigBuilder`]
    ///
    /// It uses the following default values:
    ///
    /// - [`KeepAlive::default`] for the connection keep-alive setting
    /// - 5 seconds for the client request timeout
    /// - 0 seconds for the client shutdown timeout
    /// - secure value of `false`
    /// - [`None`] for the local address setting
    /// - Allow for half closed HTTP/1 connections
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the `secure` attribute for this configuration
    pub fn secure(mut self, secure: bool) -> Self {
        self.inner.secure = secure;
        self
    }

    /// Sets the local address for this configuration
    pub fn local_addr(mut self, local_addr: Option<SocketAddr>) -> Self {
        self.inner.local_addr = local_addr;
        self
    }

    /// Sets connection keep-alive setting
    pub fn keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.inner.keep_alive = keep_alive.normalize();
        self
    }

    /// Sets the timeout for the client to finish sending a request head.
    pub fn client_request_timeout(mut self, timeout: Duration) -> Self {
        self.inner.client_request_timeout = timeout;
        self
    }

    /// Sets the timeout for cleanly disconnecting from the client after connection shutdown has
    /// started
    pub fn client_disconnect_timeout(mut self, timeout: Duration) -> Self {
        self.inner.client_disconnect_timeout = timeout;
        self
    }

    /// Sets `TCP_NODELAY` preference for accepted TCP connections.
    ///
    /// Defaults to `Some(true)`. Use `None` to keep the socket setting unchanged.
    pub fn tcp_nodelay(mut self, nodelay: Option<bool>) -> Self {
        self.inner.tcp_nodelay = nodelay;
        self
    }

    /// Sets whether HTTP/1 connections should support half-closures.
    ///
    /// Clients can choose to shutdown their writer-side of the connection after completing their
    /// request and while waiting for the server response. Setting this to `false` will cause the
    /// server to abort the connection handling as soon as it detects an EOF from the client
    pub fn h1_allow_half_closed(mut self, allow: bool) -> Self {
        self.inner.h1_allow_half_closed = allow;
        self
    }

    /// Sets the maximum response write buffer size for HTTP/1 connections.
    ///
    /// Once the response buffer reaches this size, the dispatcher flushes it to the I/O stream.
    ///
    /// The default value is 32 KiB.
    ///
    /// # Panics
    ///
    /// Panics if `size` is 0.
    pub fn h1_write_buffer_size(mut self, size: usize) -> Self {
        assert!(
            size > 0,
            "HTTP/1 write buffer size must be greater than zero"
        );

        self.inner.h1_write_buffer_size = size;
        self
    }

    pub(crate) fn graceful_shutdown_signal(
        mut self,
        signal: Option<GracefulShutdownSignal>,
    ) -> Self {
        self.inner.graceful_shutdown_signal = signal;
        self
    }

    /// Sets initial stream-level flow control window size for HTTP/2 connections.
    ///
    /// Higher values can improve upload performance on high-latency links at the cost of higher
    /// worst-case memory usage per connection.
    ///
    /// The default value is 1MiB.
    pub fn h2_initial_window_size(mut self, size: u32) -> Self {
        self.inner.h2_stream_window_size = size;
        self
    }

    /// Sets initial connection-level flow control window size for HTTP/2 connections.
    ///
    /// Higher values can improve upload performance on high-latency links at the cost of higher
    /// worst-case memory usage per connection.
    ///
    /// The default value is 2MiB.
    pub fn h2_initial_connection_window_size(mut self, size: u32) -> Self {
        self.inner.h2_conn_window_size = size;
        self
    }

    /// Sets the maximum header list size (in bytes) that a client can send over HTTP/2.
    ///
    /// The server advertises this limit in `SETTINGS_MAX_HEADER_LIST_SIZE` and rejects larger
    /// header lists. Each field counts as the uncompressed length of its name and value plus
    /// 32 bytes of overhead. See [RFC 9113 §6.5.2].
    ///
    /// Defaults to `None`, which leaves the setting unset and uses the `h2` crate's limit.
    ///
    /// [RFC 9113 §6.5.2]: https://www.rfc-editor.org/info/rfc9113#section-6.5.2
    pub fn h2_max_header_list_size(mut self, size: Option<u32>) -> Self {
        self.inner.h2_max_header_list_size = size;
        self
    }

    /// Sets the maximum number of concurrent streams a client can open per HTTP/2 connection.
    ///
    /// The server advertises this limit in `SETTINGS_MAX_CONCURRENT_STREAMS` and rejects
    /// new streams that would exceed it.
    ///
    /// Defaults to `None`, which leaves the setting unset and applies no limit.
    pub fn h2_max_concurrent_streams(mut self, max: Option<u32>) -> Self {
        self.inner.h2_max_concurrent_streams = max;
        self
    }

    /// Builds a [`ServiceConfig`] from this [`ServiceConfigBuilder`] instance
    pub fn build(self) -> ServiceConfig {
        ServiceConfig(Rc::new(self.inner))
    }
}

/// HTTP service configuration.
#[derive(Debug, Clone, Default)]
pub struct ServiceConfig(Rc<Inner>);

#[derive(Debug)]
struct Inner {
    keep_alive: KeepAlive,
    client_request_timeout: Duration,
    client_disconnect_timeout: Duration,
    secure: bool,
    local_addr: Option<SocketAddr>,
    tcp_nodelay: Option<bool>,
    date_service: DateService,
    h1_allow_half_closed: bool,
    h1_write_buffer_size: usize,
    h2_conn_window_size: u32,
    h2_stream_window_size: u32,
    h2_max_header_list_size: Option<u32>,
    h2_max_concurrent_streams: Option<u32>,
    graceful_shutdown_signal: Option<GracefulShutdownSignal>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            keep_alive: KeepAlive::default(),
            client_request_timeout: Duration::from_secs(5),
            client_disconnect_timeout: Duration::ZERO,
            secure: false,
            local_addr: None,
            tcp_nodelay: Some(true),
            date_service: DateService::new(),
            h1_allow_half_closed: true,
            h1_write_buffer_size: DEFAULT_H1_WRITE_BUFFER_SIZE,
            h2_conn_window_size: DEFAULT_H2_CONN_WINDOW_SIZE,
            h2_stream_window_size: DEFAULT_H2_STREAM_WINDOW_SIZE,
            h2_max_header_list_size: None,
            h2_max_concurrent_streams: None,
            graceful_shutdown_signal: None,
        }
    }
}

impl ServiceConfig {
    /// Create instance of `ServiceConfig`.
    pub fn new(
        keep_alive: KeepAlive,
        client_request_timeout: Duration,
        client_disconnect_timeout: Duration,
        secure: bool,
        local_addr: Option<SocketAddr>,
    ) -> ServiceConfig {
        ServiceConfig(Rc::new(Inner {
            keep_alive: keep_alive.normalize(),
            client_request_timeout,
            client_disconnect_timeout,
            secure,
            local_addr,
            tcp_nodelay: Some(true),
            date_service: DateService::new(),
            h1_allow_half_closed: true,
            h1_write_buffer_size: DEFAULT_H1_WRITE_BUFFER_SIZE,
            h2_conn_window_size: DEFAULT_H2_CONN_WINDOW_SIZE,
            h2_stream_window_size: DEFAULT_H2_STREAM_WINDOW_SIZE,
            h2_max_header_list_size: None,
            h2_max_concurrent_streams: None,
            graceful_shutdown_signal: None,
        }))
    }

    /// Returns `true` if connection is secure (i.e., using TLS / HTTPS).
    #[inline]
    pub fn secure(&self) -> bool {
        self.0.secure
    }

    /// Returns the local address that this server is bound to.
    ///
    /// Returns `None` for connections via UDS (Unix Domain Socket).
    #[inline]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.0.local_addr
    }

    /// Connection keep-alive setting.
    #[inline]
    pub fn keep_alive(&self) -> KeepAlive {
        self.0.keep_alive
    }

    /// Returns the deadline for this connection's keep-alive period.
    ///
    /// Returns `None` for [`KeepAlive::Os`] or [`KeepAlive::Disabled`]. Excessive timeouts saturate at
    /// the latest deadline the timer can use.
    pub fn keep_alive_deadline(&self) -> Option<Instant> {
        match self.keep_alive() {
            KeepAlive::Timeout(dur) => Some(self.saturating_deadline(dur)),
            KeepAlive::Os => None,
            KeepAlive::Disabled => None,
        }
    }

    #[cfg(feature = "http2")]
    pub(crate) fn request_head_timeout(&self) -> Duration {
        self.0.client_request_timeout
    }

    /// Returns the deadline for the client to finish sending a request head.
    ///
    /// Returns `None` if the timeout is zero. Excessive timeouts saturate at the latest deadline the
    /// timer can use.
    pub fn client_request_deadline(&self) -> Option<Instant> {
        let timeout = self.0.client_request_timeout;
        (!timeout.is_zero()).then(|| self.saturating_deadline(timeout))
    }

    /// Returns the deadline for the client to disconnect.
    ///
    /// Returns `None` if the timeout is zero. Excessive timeouts saturate at the latest deadline the
    /// timer can use.
    pub fn client_disconnect_deadline(&self) -> Option<Instant> {
        let timeout = self.0.client_disconnect_timeout;
        (!timeout.is_zero()).then(|| self.saturating_deadline(timeout))
    }

    fn saturating_deadline(&self, timeout: Duration) -> Instant {
        // Tokio rounds deadlines up to the next millisecond when it registers a timer.
        const ROUNDING: Duration = Duration::from_millis(1);

        let now = self.now();

        if let Some(deadline) = now
            .checked_add(timeout)
            .filter(|deadline| deadline.checked_add(ROUNDING).is_some())
        {
            return deadline;
        }

        // Instant has no MAX. Find the platform limit once, only on overflow.
        static MAX_DEADLINE: OnceLock<Instant> = OnceLock::new();
        *MAX_DEADLINE.get_or_init(|| {
            let mut low = Duration::ZERO;
            let mut high = Duration::MAX;

            while high - low > Duration::from_nanos(1) {
                let mid = low + (high - low) / 2;
                if now.checked_add(mid).is_some() {
                    low = mid;
                } else {
                    high = mid;
                }
            }

            now + low.saturating_sub(ROUNDING)
        })
    }

    /// Whether HTTP/1 connections should support half-closures.
    ///
    /// Clients can choose to shutdown their writer-side of the connection after completing their
    /// request and while waiting for the server response. If this configuration is `false`, the
    /// server will abort the connection handling as soon as it detects an EOF from the client
    pub fn h1_allow_half_closed(&self) -> bool {
        self.0.h1_allow_half_closed
    }

    /// HTTP/1 response write buffer size (in bytes).
    pub fn h1_write_buffer_size(&self) -> usize {
        self.0.h1_write_buffer_size
    }

    pub(crate) fn graceful_shutdown(&self) -> Option<GracefulShutdownFuture> {
        self.0
            .graceful_shutdown_signal
            .as_ref()
            .map(GracefulShutdownSignal::notified)
    }

    /// Returns configured `TCP_NODELAY` setting for accepted TCP connections.
    pub fn tcp_nodelay(&self) -> Option<bool> {
        self.0.tcp_nodelay
    }

    /// HTTP/2 initial stream-level flow control window size (in bytes).
    pub fn h2_initial_window_size(&self) -> u32 {
        self.0.h2_stream_window_size
    }

    /// HTTP/2 initial connection-level flow control window size (in bytes).
    pub fn h2_initial_connection_window_size(&self) -> u32 {
        self.0.h2_conn_window_size
    }

    /// HTTP/2 maximum header list size (in bytes), if set.
    pub fn h2_max_header_list_size(&self) -> Option<u32> {
        self.0.h2_max_header_list_size
    }

    /// HTTP/2 maximum number of concurrent streams per connection, if set.
    pub fn h2_max_concurrent_streams(&self) -> Option<u32> {
        self.0.h2_max_concurrent_streams
    }

    pub(crate) fn now(&self) -> Instant {
        self.0.date_service.now()
    }

    /// Writes date header to `dst` buffer.
    ///
    /// Low-level method that utilizes the built-in efficient date service, requiring fewer syscalls
    /// than normal. Note that a CRLF (`\r\n`) is included in what is written.
    #[doc(hidden)]
    pub fn write_date_header(&self, dst: &mut BytesMut, camel_case: bool) {
        const PREFIX_LEN: usize = 6;
        const CRLF_LEN: usize = 2;
        const DATE_HEADER_LEN: usize = PREFIX_LEN + DATE_VALUE_LENGTH + CRLF_LEN;

        let mut buf: [u8; DATE_HEADER_LEN] = [0; DATE_HEADER_LEN];

        buf[..PREFIX_LEN].copy_from_slice(if camel_case { b"Date: " } else { b"date: " });

        self.0.date_service.with_date(|date| {
            buf[PREFIX_LEN..PREFIX_LEN + DATE_VALUE_LENGTH].copy_from_slice(&date.bytes)
        });

        buf[PREFIX_LEN + DATE_VALUE_LENGTH..].copy_from_slice(b"\r\n");
        dst.extend_from_slice(&buf);
    }

    #[allow(unused)] // used with `http2` feature flag
    pub(crate) fn write_date_header_value(&self, dst: &mut BytesMut) {
        self.0
            .date_service
            .with_date(|date| dst.extend_from_slice(&date.bytes));
    }
}

#[cfg(test)]
mod tests {
    use memchr::memmem;
    use tokio::{
        task::{yield_now, LocalSet},
        time::{sleep, sleep_until},
    };
    use tokio_test::assert_pending;

    use super::*;
    use crate::{date::DATE_VALUE_LENGTH, notify_on_drop};

    #[tokio::test(start_paused = true)]
    async fn idle_date_service_does_not_wake_worker() {
        let local = LocalSet::new();
        let settings = {
            let _guard = local.enter();
            ServiceConfig::default()
        };

        // Track wakeups from the worker separately from the test's own timer.
        let mut worker = tokio_test::task::spawn(local);
        assert_pending!(worker.poll());

        sleep(Duration::from_secs(5)).await;
        assert!(!worker.is_woken());

        settings.write_date_header(&mut BytesMut::new(), false);
        assert!(worker.is_woken());
        assert_pending!(worker.poll());

        // Let the cache expire, then check that the timer stays off.
        sleep(Duration::from_millis(600)).await;
        assert!(worker.is_woken());
        assert_pending!(worker.poll());

        sleep(Duration::from_secs(5)).await;
        assert!(!worker.is_woken());
    }

    #[tokio::test(flavor = "local")]
    async fn builder_zero_timeout_disables_keep_alive() {
        use tokio_util::codec::Decoder as _;

        let settings = ServiceConfigBuilder::new()
            .keep_alive(KeepAlive::Timeout(Duration::ZERO))
            .build();

        assert_eq!(settings.keep_alive(), KeepAlive::Disabled);

        let mut codec = crate::h1::Codec::new(settings);
        assert!(!codec.keep_alive_enabled());

        let mut request = BytesMut::from("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        codec.decode(&mut request).unwrap().unwrap();
        assert!(!codec.keep_alive());
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn overflowing_timeouts_saturate() {
        let settings = ServiceConfig::new(
            KeepAlive::Timeout(Duration::MAX),
            Duration::MAX,
            Duration::MAX,
            false,
            None,
        );

        let deadline = settings.keep_alive_deadline().unwrap();
        assert!(deadline > settings.now());
        assert!(deadline.checked_add(Duration::from_millis(2)).is_none());
        assert_eq!(settings.client_request_deadline(), Some(deadline));
        assert_eq!(settings.client_disconnect_deadline(), Some(deadline));

        // Tokio must still be able to round up and register the timer.
        let mut timer = tokio_test::task::spawn(sleep_until(deadline.into()));
        assert_pending!(timer.poll());
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn representable_and_disabled_timeouts_keep_their_deadlines() {
        let century = Duration::from_secs(100 * 365 * 24 * 60 * 60);
        let settings = ServiceConfigBuilder::new()
            .keep_alive(KeepAlive::Os)
            .client_request_timeout(century)
            .client_disconnect_timeout(Duration::ZERO)
            .build();

        assert_eq!(settings.keep_alive_deadline(), None);
        assert_eq!(settings.client_disconnect_deadline(), None);

        if let Some(expected) = settings.now().checked_add(century) {
            assert_eq!(settings.client_request_deadline(), Some(expected));
        }
    }

    #[tokio::test(flavor = "local", start_paused = true)]
    async fn keep_alive_deadline_refreshes_during_traffic_and_after_idle() {
        let timeout = Duration::from_secs(5);
        let settings = ServiceConfigBuilder::new()
            .keep_alive(KeepAlive::Timeout(timeout))
            .build();

        let first = settings.keep_alive_deadline().unwrap();
        sleep(Duration::from_millis(250)).await;
        assert_eq!(settings.keep_alive_deadline().unwrap(), first);

        // During traffic the timer updates the cache before the next read.
        sleep(Duration::from_millis(350)).await;
        let second = settings.keep_alive_deadline().unwrap();
        assert!(second > first);
        assert!(second < tokio::time::Instant::now().into_std() + timeout);

        // The first request after idle must get the full timeout.
        sleep(Duration::from_secs(10)).await;
        assert_eq!(
            settings.keep_alive_deadline().unwrap(),
            tokio::time::Instant::now().into_std() + timeout
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_date_service_update() {
        let settings =
            ServiceConfig::new(KeepAlive::Os, Duration::ZERO, Duration::ZERO, false, None);

        yield_now().await;

        let mut buf1 = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf1, false);
        let now1 = settings.now();

        sleep_until((Instant::now() + Duration::from_secs(2)).into()).await;
        yield_now().await;

        // Read the header first so a deadline lookup cannot refresh it for us.
        let mut buf2 = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf2, false);
        let now2 = settings.now();

        assert_ne!(now1, now2);

        assert_ne!(buf1, buf2);

        drop(settings);

        // Ensure the task will drop eventually
        let mut times = 0;
        while !notify_on_drop::is_dropped() {
            sleep(Duration::from_millis(100)).await;
            times += 1;
            assert!(times < 10, "Timeout waiting for task drop");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_date_service_drop() {
        let service = Rc::new(DateService::new());

        // yield so date service have a chance to register the spawned timer update task.
        yield_now().await;

        let clone1 = service.clone();
        let clone2 = service.clone();
        let clone3 = service.clone();

        drop(clone1);
        assert!(!notify_on_drop::is_dropped());
        drop(clone2);
        assert!(!notify_on_drop::is_dropped());
        drop(clone3);
        assert!(!notify_on_drop::is_dropped());

        drop(service);

        // Ensure the task will drop eventually
        let mut times = 0;
        while !notify_on_drop::is_dropped() {
            sleep(Duration::from_millis(100)).await;
            times += 1;
            assert!(times < 10, "Timeout waiting for task drop");
        }
    }

    #[test]
    fn test_date_len() {
        assert_eq!(DATE_VALUE_LENGTH, "Sun, 06 Nov 1994 08:49:37 GMT".len());
    }

    #[tokio::test(flavor = "local")]
    async fn test_date() {
        let settings = ServiceConfig::default();

        let mut buf1 = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf1, false);

        let mut buf2 = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf2, false);

        assert_eq!(buf1, buf2);
    }

    #[tokio::test(flavor = "local")]
    async fn test_date_camel_case() {
        let settings = ServiceConfig::default();

        let mut buf = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf, false);
        assert!(memmem::find(&buf, b"date:").is_some());

        let mut buf = BytesMut::with_capacity(DATE_VALUE_LENGTH + 10);
        settings.write_date_header(&mut buf, true);
        assert!(memmem::find(&buf, b"Date:").is_some());
    }
}
