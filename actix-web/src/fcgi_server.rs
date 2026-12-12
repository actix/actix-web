#[cfg(unix)]
use std::os::fd::{FromRawFd, IntoRawFd, RawFd};
use std::{
    fmt,
    future::Future,
    io,
    marker::PhantomData,
    net::{self, IpAddr},
};

use actix_http::{body::MessageBody, Request, Response};
use actix_server::{Server, ServerBuilder};
use actix_service::{
    fn_service, map_config, IntoServiceFactory, ServiceFactory, ServiceFactoryExt,
};

use crate::{config::AppConfig, fcgi::FcgiService, server::bind_addrs, Error};

/// A FastCGI server.
///
/// `FcgiServer` accepts the same application factory as [`HttpServer`](crate::HttpServer) and
/// translates FastCGI requests into ordinary Actix Web requests. It can either bind its own
/// sockets or take over a listening socket inherited from a web server's process manager.
///
/// This type is available when the `fcgi` crate feature is enabled.
///
/// # Modes
///
/// - [`bind`](Self::bind) / [`listen`](Self::listen) — listen on a TCP socket (useful with Apache's
///   `FastCgiExternalServer` or nginx's `fastcgi_pass`).
/// - [`bind_uds`](Self::bind_uds) / [`listen_uds`](Self::listen_uds) — listen on a Unix domain
///   socket (Unix only).
/// - [`listen_fd`](Self::listen_fd) / [`listen_stdio`](Self::listen_stdio) — use a listening socket
///   inherited from a FastCGI process manager such as Apache's `mod_fcgid`. `listen_stdio()` uses
///   file descriptor 0, which the FastCGI specification calls `FCGI_LISTENSOCK_FILENO`.
///
/// The `FCGI_WEB_SERVER_ADDRS` environment variable is honored in inherited-socket mode: when set,
/// connections from addresses outside its comma-separated list are rejected.
///
/// Each connection handles one request at a time (`FCGI_MPXS_CONNS=0`), and request bodies are
/// streamed from FastCGI `STDIN` records to the application payload.
///
/// # Example
///
/// ```no_run
/// use actix_web::{web, App, FcgiServer, HttpResponse};
///
/// #[actix_web::main]
/// async fn main() -> std::io::Result<()> {
///     FcgiServer::new(|| {
///         App::new().service(web::resource("/hello").to(|| async { HttpResponse::Ok().body("hi") }))
///     })
///     .bind(("127.0.0.1", 9000))?
///     .run()
///     .await
/// }
/// ```
#[must_use]
#[cfg_attr(docsrs, doc(cfg(feature = "fcgi")))]
pub struct FcgiServer<F, I, S, B>
where
    F: Fn() -> I + Send + Clone + 'static,
    I: IntoServiceFactory<S, Request>,
    S: ServiceFactory<Request, Config = AppConfig>,
    S::Error: Into<Error>,
    S::InitError: fmt::Debug,
    S::Response: Into<Response<B>>,
    B: MessageBody,
{
    factory: F,
    host: Option<String>,
    backlog: u32,
    sockets: Vec<net::SocketAddr>,
    builder: ServerBuilder,
    _phantom: PhantomData<(S, B)>,
}

impl<F, I, S, B> FcgiServer<F, I, S, B>
where
    F: Fn() -> I + Send + Clone + 'static,
    I: IntoServiceFactory<S, Request>,

    S: ServiceFactory<Request, Config = AppConfig> + 'static,
    S::Error: Into<Error> + 'static,
    S::InitError: fmt::Debug,
    S::Response: Into<Response<B>> + 'static,
    S::Future: 'static,
    <S::Service as actix_service::Service<Request>>::Future: 'static,
    S::Service: 'static,

    B: MessageBody + 'static,
{
    /// Create a new FastCGI server with an application factory.
    ///
    /// The factory is instantiated once per worker, per listener, just as with `HttpServer`.
    pub fn new(factory: F) -> Self {
        Self {
            factory,
            host: None,
            backlog: 1024,
            sockets: Vec::new(),
            builder: ServerBuilder::default(),
            _phantom: PhantomData,
        }
    }

    /// Sets number of workers to start (per listener).
    pub fn workers(mut self, num: usize) -> Self {
        self.builder = self.builder.workers(num);
        self
    }

    /// Sets the connection backlog used by [`bind`](Self::bind).
    pub fn backlog(mut self, backlog: u32) -> Self {
        self.backlog = backlog;
        self
    }

    /// Sets the per-worker maximum number of concurrent connections.
    pub fn max_connections(mut self, num: usize) -> Self {
        self.builder = self.builder.max_concurrent_connections(num);
        self
    }

    /// Sets the maximum number of blocking threads per worker.
    pub fn worker_max_blocking_threads(mut self, num: usize) -> Self {
        self.builder = self.builder.worker_max_blocking_threads(num);
        self
    }

    /// Sets the server host name used for URL generation.
    pub fn server_hostname<T: AsRef<str>>(mut self, val: T) -> Self {
        self.host = Some(val.as_ref().to_owned());
        self
    }

    /// Flags the `System` to exit after server shutdown.
    pub fn system_exit(mut self) -> Self {
        self.builder = self.builder.system_exit();
        self
    }

    /// Disables signal handling.
    ///
    /// This is usually not appropriate when running under a process manager, which uses signals
    /// to control application processes.
    pub fn disable_signals(mut self) -> Self {
        self.builder = self.builder.disable_signals();
        self
    }

    /// Specify a shutdown signal from a future.
    ///
    /// Using this method will prevent OS signal handlers from being set up.
    pub fn shutdown_signal<Fut>(mut self, shutdown_signal: Fut) -> Self
    where
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.builder = self.builder.shutdown_signal(shutdown_signal);
        self
    }

    /// Sets the timeout for graceful worker shutdown, in seconds.
    pub fn shutdown_timeout(mut self, sec: u64) -> Self {
        self.builder = self.builder.shutdown_timeout(sec);
        self
    }

    /// Returns the addresses of bound TCP sockets.
    pub fn addrs(&self) -> Vec<net::SocketAddr> {
        self.sockets.clone()
    }

    /// Returns the addresses of bound sockets and their scheme (`"fcgi"`).
    pub fn addrs_with_scheme(&self) -> Vec<(net::SocketAddr, &str)> {
        self.sockets.iter().map(|addr| (*addr, "fcgi")).collect()
    }

    /// Resolves socket addresses and binds FastCGI TCP listeners to them.
    pub fn bind<A: net::ToSocketAddrs>(mut self, addrs: A) -> io::Result<Self> {
        let listeners = bind_addrs(addrs, self.backlog)?;

        for listener in listeners {
            self = self.listen(listener)?;
        }

        Ok(self)
    }

    /// Registers an existing TCP listener as a FastCGI endpoint.
    pub fn listen(self, listener: net::TcpListener) -> io::Result<Self> {
        self.listen_with_addrs(listener, None)
    }

    fn listen_with_addrs(
        mut self,
        listener: net::TcpListener,
        allowed_addrs: Option<Vec<IpAddr>>,
    ) -> io::Result<Self> {
        let addr = listener.local_addr()?;
        let host = self.host.clone().unwrap_or_else(|| addr.to_string());
        let factory = self.factory.clone();

        self.sockets.push(addr);

        self.builder =
            self.builder
                .listen(format!("actix-fcgi-service-{addr}"), listener, move || {
                    let app_config = AppConfig::new(false, host.clone(), addr);
                    let fac = map_config(
                        factory()
                            .into_factory()
                            .map_err(|err| err.into().error_response()),
                        move |_| app_config.clone(),
                    );
                    let svc = FcgiService::new(fac, allowed_addrs.clone());

                    fn_service(move |io: tokio::net::TcpStream| {
                        let peer_addr = io.peer_addr().ok();
                        async move { Ok::<_, ()>((io, peer_addr)) }
                    })
                    .and_then(svc)
                })?;

        Ok(self)
    }

    /// Binds a Unix domain socket as a FastCGI endpoint.
    #[cfg(unix)]
    pub fn bind_uds<A>(self, path: A) -> io::Result<Self>
    where
        A: AsRef<std::path::Path>,
    {
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        self.listen_uds(listener)
    }

    /// Registers an existing Unix domain socket listener as a FastCGI endpoint.
    #[cfg(unix)]
    pub fn listen_uds(mut self, listener: std::os::unix::net::UnixListener) -> io::Result<Self> {
        let name = format!("actix-fcgi-service-{:?}", listener.local_addr()?);
        let host = self.host.clone().unwrap_or_else(|| "localhost".to_owned());
        let factory = self.factory.clone();
        let addr: net::SocketAddr = "127.0.0.1:8080".parse().unwrap();

        self.sockets.push(addr);

        self.builder = self.builder.listen_uds(name, listener, move || {
            let app_config = AppConfig::new(false, host.clone(), addr);
            let fac = map_config(
                factory()
                    .into_factory()
                    .map_err(|err| err.into().error_response()),
                move |_| app_config.clone(),
            );
            let svc = FcgiService::new(fac, None);

            fn_service(|io: tokio::net::UnixStream| async move { Ok::<_, ()>((io, None)) })
                .and_then(svc)
        })?;

        Ok(self)
    }

    /// Registers a listening socket inherited from a FastCGI process manager.
    ///
    /// The socket's family is detected automatically, so both TCP and Unix domain sockets work.
    /// Apache's `mod_fcgid` and `mod_fastcgi` pass this socket on file descriptor 0; use
    /// [`listen_stdio`](Self::listen_stdio) for that common case.
    ///
    /// When the `FCGI_WEB_SERVER_ADDRS` environment variable is set, only connections from the
    /// listed addresses are accepted.
    #[cfg(unix)]
    pub fn listen_fd(self, fd: RawFd) -> io::Result<Self> {
        use socket2::Domain;

        // SAFETY: the caller provides a valid, still-open file descriptor (normally fd 0) that
        // remains owned by this listener after it is consumed below.
        let socket = unsafe { socket2::Socket::from_raw_fd(fd) };
        let domain = socket.local_addr()?.domain();

        match domain {
            Domain::IPV4 | Domain::IPV6 => {
                let fd = socket.into_raw_fd();
                // SAFETY: `fd` is a listening TCP socket, as determined above.
                let listener = unsafe { net::TcpListener::from_raw_fd(fd) };
                self.listen_with_addrs(listener, web_server_addrs())
            }
            Domain::UNIX => {
                let fd = socket.into_raw_fd();
                // SAFETY: `fd` is a listening Unix domain socket, as determined above.
                let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
                self.listen_uds(listener)
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported socket family for inherited FastCGI listener: {other:?}"),
            )),
        }
    }

    /// Registers the FastCGI listening socket on file descriptor 0 (`FCGI_LISTENSOCK_FILENO`).
    ///
    /// This is the mode used when Apache's FastCGI process manager spawns the application.
    #[cfg(unix)]
    pub fn listen_stdio(self) -> io::Result<Self> {
        self.listen_fd(0)
    }
}

impl<F, I, S, B> FcgiServer<F, I, S, B>
where
    F: Fn() -> I + Send + Clone + 'static,
    I: IntoServiceFactory<S, Request>,
    S: ServiceFactory<Request, Config = AppConfig>,
    S::Error: Into<Error>,
    S::InitError: fmt::Debug,
    S::Response: Into<Response<B>>,
    S::Service: 'static,
    B: MessageBody,
{
    /// Start listening for FastCGI connections.
    ///
    /// The server does not accept connections until the returned [`Server`] future is polled.
    pub fn run(self) -> Server {
        self.builder.run()
    }
}

#[cfg(unix)]
fn web_server_addrs() -> Option<Vec<IpAddr>> {
    let value = std::env::var("FCGI_WEB_SERVER_ADDRS").ok()?;
    let addrs: Vec<_> = value
        .split(',')
        .filter_map(|entry| {
            let entry = entry.trim();
            if entry.is_empty() {
                return None;
            }

            match entry.parse::<IpAddr>() {
                Ok(addr) => Some(addr),
                Err(_) => {
                    tracing::warn!("ignoring invalid FCGI_WEB_SERVER_ADDRS entry: {entry}");
                    None
                }
            }
        })
        .collect();

    (!addrs.is_empty()).then_some(addrs)
}
