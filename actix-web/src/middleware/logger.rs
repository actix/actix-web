//! For middleware documentation, see [`Logger`].

use std::{
    borrow::Cow,
    collections::HashSet,
    env,
    fmt::{self, Display as _},
    future::Future,
    marker::PhantomData,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use actix_service::{Service, Transform};
#[expect(deprecated, reason = "preserve the public ready future type")]
use actix_utils::future::{ready, Ready};
use bytes::Bytes;
use futures_core::ready;
use log::{debug, warn, Level};
use pin_project_lite::pin_project;
#[cfg(feature = "unicode")]
use regex::Regex;
#[cfg(not(feature = "unicode"))]
use regex_lite::Regex;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

use crate::{
    body::{BodySize, MessageBody},
    http::{header::HeaderName, StatusCode},
    service::{ServiceRequest, ServiceResponse},
    Error, Result,
};

/// Middleware for logging request and response summaries to the terminal.
///
/// This middleware emits access logs through the `log` crate at the `info` level by default.
/// To display them with [`tracing-subscriber`](https://docs.rs/tracing-subscriber), keep its
/// default features and enable `env-filter`. Set `RUST_LOG=actix_web=info` to show Actix Web logs.
///
/// # Default Format
/// The [`default`](Logger::default) Logger uses the following format:
///
/// ```plain
/// %a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T
///
/// Example Output:
/// 127.0.0.1:54278 "GET /test HTTP/1.1" 404 20 "-" "HTTPie/2.2.0" 0.001074
/// ```
///
/// # Examples
/// ```
/// use actix_web::{middleware::Logger, App};
/// use tracing_subscriber::{filter::LevelFilter, EnvFilter};
///
/// tracing_subscriber::fmt()
///     .with_env_filter(
///         EnvFilter::builder()
///             .with_default_directive(LevelFilter::INFO.into())
///             .from_env_lossy(),
///     )
///     .without_time()
///     .with_writer(std::io::stderr)
///     .init();
///
/// let app = App::new()
///     // .wrap(Logger::default())
///     .wrap(Logger::new("%a %{User-Agent}i"));
/// ```
///
/// # Format
/// Variable | Description
/// -------- | -----------
/// `%%` | The percent sign
/// `%a` | Peer IP address (or IP address of reverse proxy if used)
/// `%t` | Time when the request started processing (in RFC 3339 format)
/// `%r` | First line of request (Example: `GET /test HTTP/1.1`)
/// `%{redacted}r` | First line of request with query parameter values replaced by `***` (Example: `GET /test?a=*** HTTP/1.1`)
/// `%{redacted:FOO}r` | First line of request with query parameter values replaced by `FOO` (Example: `GET /test?a=FOO HTTP/1.1`)
/// `%s` | Response status code
/// `%b` | Size of response in bytes, including HTTP headers
/// `%T` | Time taken to serve the request, in seconds to 6 decimal places
/// `%D` | Time taken to serve the request, in milliseconds
/// `%U` | Request URL
/// `%{redacted}U` | Request URL with query parameter values replaced by `***` (Example: `/test?a=***`)
/// `%{redacted:FOO}U` | Request URL with query parameter values replaced by `FOO` (Example: `/test?a=FOO`)
/// `%{r}a` | "Real IP" remote address **\***
/// `%{FOO}i` | `request.headers["FOO"]`
/// `%{FOO}o` | `response.headers["FOO"]`
/// `%{FOO}e` | `env_var["FOO"]`
/// `%{FOO}xi` | [Custom request replacement](Logger::custom_request_replace) labelled "FOO"
/// `%{FOO}xo` | [Custom response replacement](Logger::custom_response_replace) labelled "FOO"
///
/// # Security
/// **\*** "Real IP" remote address is calculated using
/// [`ConnectionInfo::realip_remote_addr()`](crate::dev::ConnectionInfo::realip_remote_addr())
///
/// If you use this value, ensure that all requests come from trusted hosts. Otherwise, it is
/// trivial for the remote client to falsify their source IP address.
#[derive(Debug)]
pub struct Logger(Rc<Inner>);

#[derive(Debug, Clone)]
struct Inner {
    format: Format,
    exclude: HashSet<String>,
    exclude_regex: Vec<Regex>,
    log_target: Cow<'static, str>,
    log_level: LogLevel,
    error_log_level: LogLevel,
}

#[derive(Clone)]
enum LogLevel {
    Static(Level),
    Dynamic(Rc<dyn Fn(StatusCode) -> Level>),
}

impl LogLevel {
    fn resolve(&self, status: StatusCode) -> Level {
        match self {
            LogLevel::Static(level) => *level,
            LogLevel::Dynamic(level_fn) => level_fn(status),
        }
    }
}

impl fmt::Debug for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogLevel::Static(level) => fmt::Debug::fmt(level, f),
            LogLevel::Dynamic(_) => f.write_str("<function>"),
        }
    }
}

impl Logger {
    /// Create `Logger` middleware with the specified `format`.
    ///
    #[cfg_attr(
        feature = "macros",
        doc = "When the `macros` feature is enabled, use [`logger!`](macro@crate::middleware::logger) to validate literal format strings at compile time."
    )]
    #[cfg_attr(
        not(feature = "macros"),
        doc = "When the `macros` feature is enabled, use `actix_web::middleware::logger!` to validate literal format strings at compile time."
    )]
    pub fn new(format: &str) -> Logger {
        Logger(Rc::new(Inner {
            format: Format::new(format),
            exclude: HashSet::new(),
            exclude_regex: Vec::new(),
            log_target: Cow::Borrowed(module_path!()),
            log_level: LogLevel::Static(Level::Info),
            error_log_level: LogLevel::Static(Level::Debug),
        }))
    }

    /// Ignore and do not log access info for specified path.
    pub fn exclude<T: Into<String>>(mut self, path: T) -> Self {
        Rc::get_mut(&mut self.0)
            .unwrap()
            .exclude
            .insert(path.into());
        self
    }

    /// Ignore and do not log access info for paths that match regex.
    pub fn exclude_regex<T: Into<String>>(mut self, path: T) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();
        inner.exclude_regex.push(Regex::new(&path.into()).unwrap());
        self
    }

    /// Sets the logging target to `target`.
    ///
    /// By default, the log target is `module_path!()` of the log call location. In our case, that
    /// would be `actix_web::middleware::logger`.
    ///
    /// # Examples
    /// Using `.log_target("http_log")` would have this effect on request logs:
    /// ```diff
    /// -  INFO actix_web::middleware::logger: 127.0.0.1 "GET / HTTP/1.1" 200 88 "-" "dmc/1.0" 0.001985
    /// +  INFO http_log: 127.0.0.1 "GET / HTTP/1.1" 200 88 "-" "dmc/1.0" 0.001985
    ///         ^^^^^^^^
    /// ```
    pub fn log_target(mut self, target: impl Into<Cow<'static, str>>) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();
        inner.log_target = target.into();
        self
    }

    /// Sets the log level to `level`.
    ///
    /// By default, the log level is `Level::Info`.
    ///
    /// # Examples
    /// Using `.log_level(Level::Debug)` would have this effect on request logs:
    /// ```diff
    /// - [2015-10-21T07:28:00Z INFO  actix_web::middleware::logger] 127.0.0.1 "GET / HTTP/1.1" 200 88 "-" "dmc/1.0" 0.001985
    /// + [2015-10-21T07:28:00Z DEBUG  actix_web::middleware::logger] 127.0.0.1 "GET / HTTP/1.1" 200 88 "-" "dmc/1.0" 0.001985
    ///                         ^^^^^^
    /// ```
    pub fn log_level(mut self, level: log::Level) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();
        inner.log_level = LogLevel::Static(level);
        self
    }

    /// Sets a function that selects the log level for each access log entry from the response
    /// [`StatusCode`].
    ///
    /// By default, all access logs use [`Level::Info`]. Calling [`log_level`](Self::log_level)
    /// replaces any previously configured custom level function, and vice versa.
    ///
    /// # Examples
    /// ```
    /// use actix_web::{http::StatusCode, middleware::Logger};
    /// use log::Level;
    ///
    /// let logger = Logger::default().log_level_fn(|status| {
    ///     if status.is_server_error() {
    ///         Level::Error
    ///     } else if status == StatusCode::NOT_FOUND {
    ///         Level::Warn
    ///     } else {
    ///         Level::Info
    ///     }
    /// });
    /// ```
    pub fn log_level_fn(mut self, f: impl Fn(StatusCode) -> Level + 'static) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();
        inner.log_level = LogLevel::Dynamic(Rc::new(f));
        self
    }

    /// Selects the log level for the separate `Error in response: ...` entry that contains the
    /// underlying error.
    ///
    /// `Logger` calls this function with the response status code only when
    /// [`HttpResponse::error()`](crate::HttpResponse::error) returns `Some`. For example, a handler
    /// can return HTTP 500 in two ways:
    ///
    /// - `Err(ErrorInternalServerError("boom"))` attaches the error to the response, so `Logger`
    ///   calls this function.
    /// - `HttpResponse::InternalServerError().finish()` has no attached error, so `Logger` skips
    ///   this function and the error entry.
    ///
    /// The error entry defaults to [`Level::Debug`]. Access log exclusions do not suppress it. To
    /// select the level of the access log entry for either response, use
    /// [`log_level_fn`](Self::log_level_fn).
    ///
    /// # Examples
    /// Log the underlying error at [`Level::Error`] for 5xx responses and keep the access log at
    /// its default level of [`Level::Info`].
    ///
    /// ```
    /// use actix_web::middleware::Logger;
    /// use log::Level;
    ///
    /// let logger = Logger::default().error_log_level_fn(|status| {
    ///     if status.is_server_error() {
    ///         Level::Error
    ///     } else {
    ///         Level::Debug
    ///     }
    /// });
    /// ```
    pub fn error_log_level_fn(mut self, f: impl Fn(StatusCode) -> Level + 'static) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();
        inner.error_log_level = LogLevel::Dynamic(Rc::new(f));
        self
    }

    /// Register a function that receives a ServiceRequest and returns a String for use in the
    /// log line. The label passed as the first argument should match a replacement substring in
    /// the logger format like `%{label}xi`.
    ///
    /// It is convention to print "-" to indicate no output instead of an empty string.
    ///
    /// # Examples
    /// ```
    /// # use actix_web::http::{header::HeaderValue};
    /// # use actix_web::middleware::Logger;
    /// # fn parse_jwt_id (_req: Option<&HeaderValue>) -> String { "jwt_uid".to_owned() }
    /// Logger::new("example %{JWT_ID}xi")
    ///     .custom_request_replace("JWT_ID", |req| parse_jwt_id(req.headers().get("Authorization")));
    /// ```
    pub fn custom_request_replace(
        mut self,
        label: &str,
        f: impl Fn(&ServiceRequest) -> String + 'static,
    ) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();

        let replacement = CustomRequestFn {
            inner_fn: Rc::new(f),
        };
        let mut found = false;

        for unit in &mut inner.format.0 {
            if let FormatText::CustomRequest(unit_label, request_fn) = unit {
                if unit_label == label {
                    *request_fn = Some(replacement.clone());
                    found = true;
                }
            }
        }

        if !found {
            debug!(
                "Attempted to register custom request logging function for nonexistent label: {}",
                label
            );
        }

        self
    }

    /// Register a function that receives a `ServiceResponse` and returns a string for use in the
    /// log line.
    ///
    /// The label passed as the first argument should match a replacement substring in
    /// the logger format like `%{label}xo`.
    ///
    /// It is convention to print "-" to indicate no output instead of an empty string.
    ///
    /// The replacement function does not have access to the response body.
    ///
    /// # Examples
    /// ```
    /// # use actix_web::{dev::ServiceResponse, middleware::Logger};
    /// fn log_if_error(res: &ServiceResponse) -> String {
    ///     if res.status().as_u16() >= 400 {
    ///         "ERROR".to_string()
    ///     } else {
    ///         "-".to_string()
    ///     }
    /// }
    ///
    /// Logger::new("example %{ERROR_STATUS}xo")
    ///     .custom_response_replace("ERROR_STATUS", |res| log_if_error(res) );
    /// ```
    pub fn custom_response_replace(
        mut self,
        label: &str,
        f: impl Fn(&ServiceResponse) -> String + 'static,
    ) -> Self {
        let inner = Rc::get_mut(&mut self.0).unwrap();

        let replacement = CustomResponseFn {
            inner_fn: Rc::new(f),
        };
        let mut found = false;

        for unit in &mut inner.format.0 {
            if let FormatText::CustomResponse(unit_label, res_fn) = unit {
                if unit_label == label {
                    *res_fn = Some(replacement.clone());
                    found = true;
                }
            }
        }

        if !found {
            debug!(
                "Attempted to register custom response logging function for non-existent label: {}",
                label
            );
        }

        self
    }
}

impl Default for Logger {
    /// Create `Logger` middleware with format:
    ///
    /// ```plain
    /// %a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T
    /// ```
    fn default() -> Logger {
        Logger(Rc::new(Inner {
            format: Format::default(),
            exclude: HashSet::new(),
            exclude_regex: Vec::new(),
            log_target: Cow::Borrowed(module_path!()),
            log_level: LogLevel::Static(Level::Info),
            error_log_level: LogLevel::Static(Level::Debug),
        }))
    }
}

#[expect(deprecated, reason = "preserve the public ready future type")]
impl<S, B> Transform<S, ServiceRequest> for Logger
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
{
    type Response = ServiceResponse<StreamLog<B>>;
    type Error = Error;
    type Transform = LoggerMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        for unit in &self.0.format.0 {
            if let FormatText::CustomRequest(label, None) = unit {
                warn!(
                    "No custom request replacement function was registered for label: {}",
                    label
                );
            }

            if let FormatText::CustomResponse(label, None) = unit {
                warn!(
                    "No custom response replacement function was registered for label: {}",
                    label
                );
            }
        }

        ready(Ok(LoggerMiddleware {
            service,
            inner: Rc::clone(&self.0),
        }))
    }
}

/// Logger middleware service.
pub struct LoggerMiddleware<S> {
    inner: Rc<Inner>,
    service: S,
}

impl<S, B> Service<ServiceRequest> for LoggerMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    B: MessageBody,
{
    type Response = ServiceResponse<StreamLog<B>>;
    type Error = Error;
    type Future = LoggerResponse<S, B>;

    actix_service::forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let excluded = self.inner.exclude.contains(req.path())
            || self
                .inner
                .exclude_regex
                .iter()
                .any(|r| r.is_match(req.path()));

        if excluded {
            LoggerResponse {
                fut: self.service.call(req),
                format: None,
                time: OffsetDateTime::now_utc(),
                log_target: Cow::Borrowed(""),
                log_level: self.inner.log_level.clone(),
                error_log_level: self.inner.error_log_level.clone(),
                _phantom: PhantomData,
            }
        } else {
            let now = OffsetDateTime::now_utc();
            let mut format = self.inner.format.clone();

            for unit in &mut format.0 {
                unit.render_request(now, &req);
            }

            LoggerResponse {
                fut: self.service.call(req),
                format: Some(format),
                time: now,
                log_target: self.inner.log_target.clone(),
                log_level: self.inner.log_level.clone(),
                error_log_level: self.inner.error_log_level.clone(),
                _phantom: PhantomData,
            }
        }
    }
}

pin_project! {
    pub struct LoggerResponse<S, B>
    where
        B: MessageBody,
        S: Service<ServiceRequest>,
    {
        #[pin]
        fut: S::Future,
        time: OffsetDateTime,
        format: Option<Format>,
        log_target: Cow<'static, str>,
        log_level: LogLevel,
        error_log_level: LogLevel,
        _phantom: PhantomData<B>,
    }
}

impl<S, B> Future for LoggerResponse<S, B>
where
    B: MessageBody,
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    type Output = Result<ServiceResponse<StreamLog<B>>, Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();

        let res = match ready!(this.fut.poll(cx)) {
            Ok(res) => res,
            Err(err) => return Poll::Ready(Err(err)),
        };

        if let Some(error) = res.response().error() {
            let error_level = this.error_log_level.resolve(res.status());
            log::log!(error_level, "Error in response: {:?}", error);
        }

        let res = if let Some(ref mut format) = this.format {
            // to avoid polluting all the Logger types with the body parameter we swap the body
            // out temporarily since it's not usable in custom response functions anyway

            let (req, res) = res.into_parts();
            let (res, body) = res.into_parts();

            let temp_res = ServiceResponse::new(req, res.map_into_boxed_body());

            for unit in &mut format.0 {
                unit.render_response(&temp_res);
            }

            // re-construct original service response
            let (req, res) = temp_res.into_parts();
            ServiceResponse::new(req, res.set_body(body))
        } else {
            res
        };

        let time = *this.time;
        let format = this.format.take();
        let log_target = this.log_target.clone();
        let log_level = if format.is_some() {
            this.log_level.resolve(res.status())
        } else {
            Level::Info
        };

        Poll::Ready(Ok(res.map_body(move |_, body| StreamLog {
            body,
            time,
            format,
            size: 0,
            log_target,
            log_level,
        })))
    }
}

pin_project! {
    pub struct StreamLog<B> {
        #[pin]
        body: B,
        format: Option<Format>,
        size: u64,
        time: OffsetDateTime,
        log_target: Cow<'static, str>,
        log_level: Level
    }

    impl<B> PinnedDrop for StreamLog<B> {
        fn drop(this: Pin<&mut Self>) {
            if let Some(ref format) = this.format {
                let render = |fmt: &mut fmt::Formatter<'_>| {
                    for unit in &format.0 {
                        unit.render(fmt, this.size, this.time)?;
                    }
                    Ok(())
                };

                log::log!(
                    target: this.log_target.as_ref(),
                    this.log_level,
                    "{}", FormatDisplay(&render)
                );
            }
        }
    }
}

impl<B: MessageBody> MessageBody for StreamLog<B> {
    type Error = B::Error;

    #[inline]
    fn size(&self) -> BodySize {
        self.body.size()
    }

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Self::Error>>> {
        let this = self.project();

        match ready!(this.body.poll_next(cx)) {
            Some(Ok(chunk)) => {
                *this.size = this.size.saturating_add(chunk.len() as u64);
                Poll::Ready(Some(Ok(chunk)))
            }
            Some(Err(err)) => Poll::Ready(Some(Err(err))),
            None => Poll::Ready(None),
        }
    }
}

/// A formatting style for the `Logger` consisting of multiple concatenated `FormatText` items.
#[derive(Debug, Clone)]
struct Format(Vec<FormatText>);

impl Default for Format {
    /// Return the default formatting style for the `Logger`:
    fn default() -> Format {
        Format::new(r#"%a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T"#)
    }
}

const DEFAULT_REDACTION: &str = "***";

impl Format {
    /// Create a `Format` from a format string.
    ///
    /// Returns `None` if the format string syntax is incorrect.
    pub fn new(s: &str) -> Format {
        log::trace!("Access log format: {}", s);
        let fmt = Regex::new(
            r"%(\{redacted(?::([^}]*))?\}([rU])|\{([A-Za-z0-9\-_]+)\}([aioerU]|x[io])|[%atrUsbTD])",
        )
        .unwrap();

        let mut idx = 0;
        let mut results = Vec::new();
        for cap in fmt.captures_iter(s) {
            let m = cap.get(0).unwrap();
            let pos = m.start();
            if idx != pos {
                results.push(FormatText::Str(s[idx..pos].to_owned()));
            }
            idx = m.end();

            if let Some(kind) = cap.get(3) {
                let replacement = match cap.get(2) {
                    Some(custom) => Cow::Owned(custom.as_str().to_owned()),
                    None => Cow::Borrowed(DEFAULT_REDACTION),
                };

                results.push(match kind.as_str() {
                    "r" => FormatText::RedactedRequestLine(replacement),
                    "U" => FormatText::RedactedUrlPath(replacement),
                    _ => unreachable!(),
                });
            } else if let Some(key) = cap.get(4) {
                results.push(match cap.get(5).unwrap().as_str() {
                    "a" if key.as_str() == "r" => FormatText::RealIpRemoteAddr,
                    // only `%{r}a` is supported; keep other `%{..}a` sequences as literal text
                    "a" => FormatText::Str(m.as_str().to_owned()),
                    // only `%{redacted}r` and `%{redacted:..}r` are supported; keep others literal
                    "r" => FormatText::Str(m.as_str().to_owned()),
                    // only `%{redacted}U` and `%{redacted:..}U` are supported; keep others literal
                    "U" => FormatText::Str(m.as_str().to_owned()),
                    "i" => FormatText::RequestHeader(HeaderName::try_from(key.as_str()).unwrap()),
                    "o" => FormatText::ResponseHeader(HeaderName::try_from(key.as_str()).unwrap()),
                    "e" => FormatText::EnvironHeader(key.as_str().to_owned()),
                    "xi" => FormatText::CustomRequest(key.as_str().to_owned(), None),
                    "xo" => FormatText::CustomResponse(key.as_str().to_owned(), None),
                    _ => unreachable!(),
                })
            } else {
                results.push(match cap.get(1).unwrap().as_str() {
                    "%" => FormatText::Percent,
                    "a" => FormatText::RemoteAddr,
                    "t" => FormatText::RequestTime,
                    "r" => FormatText::RequestLine,
                    "s" => FormatText::ResponseStatus,
                    "b" => FormatText::ResponseSize,
                    "U" => FormatText::UrlPath,
                    "T" => FormatText::Time,
                    "D" => FormatText::TimeMillis,
                    _ => unreachable!(),
                });
            }
        }
        if idx != s.len() {
            results.push(FormatText::Str(s[idx..].to_owned()));
        }

        Format(results)
    }
}

/// A string of text to be logged.
///
/// This is either one of the data fields supported by the `Logger`, or a custom `String`.
#[non_exhaustive]
#[derive(Debug, Clone)]
enum FormatText {
    Str(String),
    Percent,
    RequestLine,
    RedactedRequestLine(Cow<'static, str>),
    RequestTime,
    ResponseStatus,
    ResponseSize,
    Time,
    TimeMillis,
    RemoteAddr,
    RealIpRemoteAddr,
    UrlPath,
    RedactedUrlPath(Cow<'static, str>),
    RequestHeader(HeaderName),
    ResponseHeader(HeaderName),
    EnvironHeader(String),
    CustomRequest(String, Option<CustomRequestFn>),
    CustomResponse(String, Option<CustomResponseFn>),
}

#[derive(Clone)]
struct CustomRequestFn {
    inner_fn: Rc<dyn Fn(&ServiceRequest) -> String>,
}

impl CustomRequestFn {
    fn call(&self, req: &ServiceRequest) -> String {
        (self.inner_fn)(req)
    }
}

impl fmt::Debug for CustomRequestFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("custom_request_fn")
    }
}

#[derive(Clone)]
struct CustomResponseFn {
    inner_fn: Rc<dyn Fn(&ServiceResponse) -> String>,
}

impl CustomResponseFn {
    fn call(&self, res: &ServiceResponse) -> String {
        (self.inner_fn)(res)
    }
}

impl fmt::Debug for CustomResponseFn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("custom_response_fn")
    }
}

impl FormatText {
    fn render(
        &self,
        fmt: &mut fmt::Formatter<'_>,
        size: u64,
        entry_time: OffsetDateTime,
    ) -> Result<(), fmt::Error> {
        match self {
            FormatText::Str(ref string) => fmt.write_str(string),
            FormatText::Percent => "%".fmt(fmt),
            FormatText::ResponseSize => size.fmt(fmt),
            FormatText::Time => {
                let rt = OffsetDateTime::now_utc() - entry_time;
                let rt = rt.as_seconds_f64();
                fmt.write_fmt(format_args!("{:.6}", rt))
            }
            FormatText::TimeMillis => {
                let rt = OffsetDateTime::now_utc() - entry_time;
                let rt = (rt.whole_nanoseconds() as f64) / 1_000_000.0;
                fmt.write_fmt(format_args!("{:.6}", rt))
            }
            FormatText::EnvironHeader(ref name) => {
                if let Ok(val) = env::var(name) {
                    fmt.write_fmt(format_args!("{}", val))
                } else {
                    "-".fmt(fmt)
                }
            }
            _ => Ok(()),
        }
    }

    fn render_response(&mut self, res: &ServiceResponse) {
        match self {
            FormatText::ResponseStatus => {
                *self = FormatText::Str(format!("{}", res.status().as_u16()))
            }

            FormatText::ResponseHeader(ref name) => {
                let s = if let Some(val) = res.headers().get(name) {
                    String::from_utf8_lossy(val.as_bytes()).into_owned()
                } else {
                    "-".to_owned()
                };
                *self = FormatText::Str(s.to_string())
            }

            FormatText::CustomResponse(_, res_fn) => {
                let text = match res_fn {
                    Some(res_fn) => FormatText::Str(res_fn.call(res)),
                    None => FormatText::Str("-".to_owned()),
                };

                *self = text;
            }

            _ => {}
        }
    }

    fn render_request(&mut self, now: OffsetDateTime, req: &ServiceRequest) {
        match self {
            FormatText::RequestLine => {
                *self = if req.query_string().is_empty() {
                    FormatText::Str(format!(
                        "{} {} {:?}",
                        req.method(),
                        req.path(),
                        req.version()
                    ))
                } else {
                    FormatText::Str(format!(
                        "{} {}?{} {:?}",
                        req.method(),
                        req.path(),
                        req.query_string(),
                        req.version()
                    ))
                };
            }

            FormatText::RedactedRequestLine(ref replacement) => {
                *self = if req.query_string().is_empty() {
                    FormatText::Str(format!(
                        "{} {} {:?}",
                        req.method(),
                        req.path(),
                        req.version()
                    ))
                } else {
                    FormatText::Str(format!(
                        "{} {}?{} {:?}",
                        req.method(),
                        req.path(),
                        RedactedQuery {
                            query: req.query_string(),
                            replacement,
                        },
                        req.version()
                    ))
                };
            }

            FormatText::UrlPath => *self = FormatText::Str(req.path().to_string()),

            FormatText::RedactedUrlPath(ref replacement) => {
                *self = if req.query_string().is_empty() {
                    FormatText::Str(req.path().to_string())
                } else {
                    FormatText::Str(format!(
                        "{}?{}",
                        req.path(),
                        RedactedQuery {
                            query: req.query_string(),
                            replacement,
                        }
                    ))
                };
            }
            FormatText::RequestTime => *self = FormatText::Str(now.format(&Rfc3339).unwrap()),
            FormatText::RequestHeader(ref name) => {
                let s = if let Some(val) = req.headers().get(name) {
                    String::from_utf8_lossy(val.as_bytes()).into_owned()
                } else {
                    "-".to_owned()
                };
                *self = FormatText::Str(s);
            }
            FormatText::RemoteAddr => {
                let s = if let Some(peer) = req.connection_info().peer_addr() {
                    FormatText::Str((*peer).to_string())
                } else {
                    FormatText::Str("-".to_string())
                };
                *self = s;
            }
            FormatText::RealIpRemoteAddr => {
                let s = if let Some(remote) = req.connection_info().realip_remote_addr() {
                    FormatText::Str(remote.to_string())
                } else {
                    FormatText::Str("-".to_string())
                };
                *self = s;
            }
            FormatText::CustomRequest(_, request_fn) => {
                let s = match request_fn {
                    Some(f) => FormatText::Str(f.call(req)),
                    None => FormatText::Str("-".to_owned()),
                };

                *self = s;
            }
            _ => {}
        }
    }
}

/// Formats a query string with all parameter values replaced by `replacement`.
struct RedactedQuery<'a> {
    query: &'a str,
    replacement: &'a str,
}

impl fmt::Display for RedactedQuery<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, pair) in self.query.split('&').enumerate() {
            if idx > 0 {
                f.write_str("&")?;
            }

            match pair.split_once('=') {
                Some((key, _)) => {
                    f.write_str(key)?;
                    f.write_str("=")?;
                    f.write_str(self.replacement)?;
                }
                None => f.write_str(pair)?,
            }
        }

        Ok(())
    }
}

/// Converter to get a String from something that writes to a Formatter.
pub(crate) struct FormatDisplay<'a>(&'a dyn Fn(&mut fmt::Formatter<'_>) -> Result<(), fmt::Error>);

impl fmt::Display for FormatDisplay<'_> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        (self.0)(fmt)
    }
}

#[cfg(test)]
mod tests {
    use std::future::{poll_fn, ready};

    use actix_service::IntoService;
    use futures_util::stream;

    use super::*;
    use crate::{
        http::{header, StatusCode},
        test::{self, TestRequest},
        HttpResponse,
    };

    #[tokio::test(flavor = "local")]
    async fn test_logger() {
        let srv = |req: ServiceRequest| {
            ready(Ok(req.into_response(
                HttpResponse::build(StatusCode::OK)
                    .insert_header(("X-Test", "ttt"))
                    .finish(),
            )))
        };
        let logger = Logger::new("%% %{User-Agent}i %{X-Test}o %{HOME}e %D test");

        let srv = logger.new_transform(srv.into_service()).await.unwrap();

        let req = TestRequest::default()
            .insert_header((
                header::USER_AGENT,
                header::HeaderValue::from_static("ACTIX-WEB"),
            ))
            .to_srv_request();
        let _res = srv.call(req).await;
    }

    #[tokio::test(flavor = "local")]
    async fn logger_counts_four_gibibytes_without_buffering() {
        let srv = |req: ServiceRequest| {
            let chunk = Bytes::from(vec![0; 1 << 20]);
            let stream = stream::iter((0..4096).map(move |_| Ok::<_, Error>(chunk.clone())));

            ready(Ok(req.into_response(HttpResponse::Ok().streaming(stream))))
        };
        let srv = Logger::new("%b")
            .new_transform(srv.into_service())
            .await
            .unwrap();
        let res = srv
            .call(TestRequest::default().to_srv_request())
            .await
            .unwrap();
        let mut body = res.into_body();

        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut body).poll_next(cx)).await {
            chunk.unwrap();
        }

        assert_eq!(body.size, 1_u64 << 32);
    }

    #[tokio::test(flavor = "local")]
    async fn test_logger_exclude_regex() {
        let srv = |req: ServiceRequest| {
            ready(Ok(req.into_response(
                HttpResponse::build(StatusCode::OK)
                    .insert_header(("X-Test", "ttt"))
                    .finish(),
            )))
        };
        let logger =
            Logger::new("%% %{User-Agent}i %{X-Test}o %{HOME}e %D test").exclude_regex("\\w");

        let srv = logger.new_transform(srv.into_service()).await.unwrap();

        let req = TestRequest::default()
            .insert_header((
                header::USER_AGENT,
                header::HeaderValue::from_static("ACTIX-WEB"),
            ))
            .to_srv_request();
        let _res = srv.call(req).await.unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn test_escape_percent() {
        let mut format = Format::new("%%{r}a");

        let req = TestRequest::default()
            .insert_header((
                header::FORWARDED,
                header::HeaderValue::from_static("for=192.0.2.60;proto=http;by=203.0.113.43"),
            ))
            .to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let entry_time = OffsetDateTime::now_utc();
        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, entry_time)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert_eq!(s, "%{r}a");
    }

    #[tokio::test(flavor = "local")]
    async fn test_unknown_remote_addr_key() {
        let mut format = Format::new("%{x}a %s");

        let req = TestRequest::default().to_srv_request();
        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let entry_time = OffsetDateTime::now_utc();
        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, entry_time)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert_eq!(s, "%{x}a 200");
    }

    #[tokio::test(flavor = "local")]
    async fn test_url_path() {
        let mut format = Format::new("%T %U");
        let req = TestRequest::default()
            .insert_header((
                header::USER_AGENT,
                header::HeaderValue::from_static("ACTIX-WEB"),
            ))
            .uri("/test/route/yeah")
            .to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().force_close().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, now)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains("/test/route/yeah"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_default_format() {
        let mut format = Format::default();

        let req = TestRequest::default()
            .insert_header((
                header::USER_AGENT,
                header::HeaderValue::from_static("ACTIX-WEB"),
            ))
            .peer_addr("127.0.0.1:8081".parse().unwrap())
            .to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().force_close().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let entry_time = OffsetDateTime::now_utc();
        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, entry_time)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains("GET / HTTP/1.1"));
        assert!(s.contains("127.0.0.1"));
        assert!(s.contains("200 1024"));
        assert!(s.contains("ACTIX-WEB"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_request_time_format() {
        let mut format = Format::new("%t");
        let req = TestRequest::default().to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().force_close().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, now)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains(&now.format(&Rfc3339).unwrap()));
    }

    #[tokio::test(flavor = "local")]
    async fn test_remote_addr_format() {
        let mut format = Format::new("%{r}a");

        let req = TestRequest::default()
            .insert_header((
                header::FORWARDED,
                header::HeaderValue::from_static("for=192.0.2.60;proto=http;by=203.0.113.43"),
            ))
            .to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(req, HttpResponse::Ok().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let entry_time = OffsetDateTime::now_utc();
        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, entry_time)?;
            }
            Ok(())
        };
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains("192.0.2.60"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_custom_closure_req_log() {
        let mut logger = Logger::new("test %{CUSTOM}xi")
            .custom_request_replace("CUSTOM", |_req: &ServiceRequest| -> String {
                String::from("custom_log")
            });
        let mut unit = Rc::get_mut(&mut logger.0).unwrap().format.0[1].clone();

        let label = match &unit {
            FormatText::CustomRequest(label, _) => label,
            ft => panic!("Expected CustomRequest, found {:?}", ft),
        };

        assert_eq!(label, "CUSTOM");

        let req = TestRequest::default().to_srv_request();
        let now = OffsetDateTime::now_utc();

        unit.render_request(now, &req);

        let render = |fmt: &mut fmt::Formatter<'_>| unit.render(fmt, 1024, now);

        let log_output = FormatDisplay(&render).to_string();
        assert_eq!(log_output, "custom_log");
    }

    #[tokio::test(flavor = "local")]
    async fn test_custom_closure_response_log() {
        let mut logger = Logger::new("test %{CUSTOM}xo").custom_response_replace(
            "CUSTOM",
            |res: &ServiceResponse| -> String {
                if res.status().as_u16() == 200 {
                    String::from("custom_log")
                } else {
                    String::from("-")
                }
            },
        );
        let mut unit = Rc::get_mut(&mut logger.0).unwrap().format.0[1].clone();

        let label = match &unit {
            FormatText::CustomResponse(label, _) => label,
            ft => panic!("Expected CustomResponse, found {:?}", ft),
        };

        assert_eq!(label, "CUSTOM");

        let req = TestRequest::default().to_http_request();
        let resp_ok = ServiceResponse::new(req, HttpResponse::Ok().finish());
        let now = OffsetDateTime::now_utc();
        unit.render_response(&resp_ok);

        let render = |fmt: &mut fmt::Formatter<'_>| unit.render(fmt, 1024, now);

        let log_output = FormatDisplay(&render).to_string();
        assert_eq!(log_output, "custom_log");
    }

    #[tokio::test(flavor = "local")]
    async fn test_repeated_custom_labels() {
        let logger = Logger::new("%{U}xi|%{U}xi %{S}xo|%{S}xo")
            .custom_request_replace("U", |_| "joe".to_owned())
            .custom_response_replace("S", |_| "ok".to_owned());

        assert_eq!(render_units(logger.0.format.clone(), "/"), "joe|joe ok|ok");
    }

    #[tokio::test(flavor = "local")]
    async fn test_closure_logger_in_middleware() {
        let captured = "custom log replacement";

        let logger = Logger::new("%{CUSTOM}xi")
            .custom_request_replace("CUSTOM", move |_req: &ServiceRequest| -> String {
                captured.to_owned()
            });

        let srv = logger.new_transform(test::ok_service()).await.unwrap();

        let req = TestRequest::default().to_srv_request();
        srv.call(req).await.unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn test_log_level_fn() {
        let srv = |req: ServiceRequest| {
            let status = match req.path() {
                "/not-found" => StatusCode::NOT_FOUND,
                "/error" => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::OK,
            };

            ready(Ok(req.into_response(HttpResponse::build(status).finish())))
        };

        let logger = Logger::default()
            .exclude("/excluded")
            .log_level_fn(|status| {
                if status.is_server_error() {
                    Level::Error
                } else if status == StatusCode::NOT_FOUND {
                    Level::Warn
                } else {
                    Level::Info
                }
            });

        let srv = logger.new_transform(srv.into_service()).await.unwrap();

        let res = srv
            .call(TestRequest::with_uri("/").to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.into_body().log_level, Level::Info);

        let res = srv
            .call(TestRequest::with_uri("/not-found").to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.into_body().log_level, Level::Warn);

        let res = srv
            .call(TestRequest::with_uri("/error").to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.into_body().log_level, Level::Error);

        let res = srv
            .call(TestRequest::with_uri("/excluded").to_srv_request())
            .await
            .unwrap();
        assert!(res.into_body().format.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn test_log_level_fn_and_log_level_override() {
        let srv = |req: ServiceRequest| {
            ready(Ok(
                req.into_response(HttpResponse::InternalServerError().finish())
            ))
        };

        let logger = Logger::default()
            .log_level_fn(|_| Level::Error)
            .log_level(Level::Debug);
        let srv_static = logger.new_transform(srv.into_service()).await.unwrap();

        let res = srv_static
            .call(TestRequest::default().to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.into_body().log_level, Level::Debug);

        let logger = Logger::default()
            .log_level(Level::Debug)
            .log_level_fn(|_| Level::Error);
        let srv_dynamic = logger.new_transform(srv.into_service()).await.unwrap();

        let res = srv_dynamic
            .call(TestRequest::default().to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.into_body().log_level, Level::Error);
    }

    #[tokio::test(flavor = "local")]
    async fn test_log_level_fn_skipped_for_excluded_path() {
        use std::cell::Cell;

        let called = Rc::new(Cell::new(false));
        let called_clone = Rc::clone(&called);

        let logger = Logger::default().exclude("/health").log_level_fn(move |_| {
            called_clone.set(true);
            Level::Error
        });

        let srv = logger.new_transform(test::ok_service()).await.unwrap();
        let req = TestRequest::with_uri("/health").to_srv_request();
        srv.call(req).await.unwrap();

        assert!(!called.get());
    }

    #[tokio::test(flavor = "local")]
    async fn test_error_log_level_fn() {
        use std::cell::RefCell;

        use log::{LevelFilter, Log, Metadata, Record};

        use crate::{error, web, App, HttpRequest};

        // The logger is process-wide. Only inspect records from this test's thread.
        thread_local! {
            static LEVELS: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
        }

        struct ErrorLogs;

        impl Log for ErrorLogs {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.target() == "actix_web::middleware::logger"
            }

            fn log(&self, record: &Record<'_>) {
                if self.enabled(record.metadata())
                    && record.args().to_string().starts_with("Error in response: ")
                {
                    LEVELS.with_borrow_mut(|levels| levels.push(record.level()));
                }
            }

            fn flush(&self) {}
        }

        log::set_logger(&ErrorLogs).unwrap();
        let previous_level = log::max_level();
        log::set_max_level(LevelFilter::Debug);

        let logger = Logger::default().error_log_level_fn(|status| match status {
            StatusCode::BAD_REQUEST => Level::Warn,
            StatusCode::INTERNAL_SERVER_ERROR => Level::Error,
            _ => panic!("unexpected response error: {status}"),
        });

        let handler = |req: HttpRequest| async move {
            match req.path() {
                "/bad-request" => Err(error::ErrorBadRequest("invalid input")),
                "/server-error" => Err(error::ErrorInternalServerError("boom")),
                _ => Ok(HttpResponse::Ok().finish()),
            }
        };

        let app =
            test::init_service(App::new().wrap(logger).default_service(web::to(handler))).await;

        for path in ["/", "/bad-request", "/server-error"] {
            test::call_service(&app, TestRequest::get().uri(path).to_request()).await;
        }

        log::set_max_level(previous_level);

        assert_eq!(LEVELS.take(), [Level::Warn, Level::Error]);
    }

    #[test]
    fn test_default_log_levels() {
        let logger = Logger::default();
        assert_eq!(logger.0.log_level.resolve(StatusCode::OK), Level::Info);
        assert_eq!(
            logger
                .0
                .log_level
                .resolve(StatusCode::INTERNAL_SERVER_ERROR),
            Level::Info
        );

        assert_eq!(
            logger.0.error_log_level.resolve(StatusCode::BAD_REQUEST),
            Level::Debug
        );
        assert_eq!(
            logger
                .0
                .error_log_level
                .resolve(StatusCode::INTERNAL_SERVER_ERROR),
            Level::Debug
        );
    }

    fn render_format(format_str: &str, uri: &str) -> String {
        render_units(Format::new(format_str), uri)
    }

    fn render_units(mut format: Format, uri: &str) -> String {
        let req = TestRequest::default().uri(uri).to_srv_request();

        let now = OffsetDateTime::now_utc();
        for unit in &mut format.0 {
            unit.render_request(now, &req);
        }

        let http_req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(http_req, HttpResponse::Ok().finish());
        for unit in &mut format.0 {
            unit.render_response(&res);
        }

        let render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &format.0 {
                unit.render(fmt, 1024, now)?;
            }
            Ok(())
        };

        format!("{}", FormatDisplay(&render))
    }

    #[tokio::test(flavor = "local")]
    async fn test_literal_percent_sequences() {
        assert_eq!(
            render_format("%% %z %{x}a %{x:y}i %P %s cpu 100%", "/"),
            "% %z %{x}a %{x:y}i %P 200 cpu 100%"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_redacted_url_path() {
        assert_eq!(render_format("%{redacted}U", "/test/route"), "/test/route");

        assert_eq!(
            render_format("%{redacted}U", "/test/route?token=secret123"),
            "/test/route?token=***"
        );

        assert_eq!(
            render_format(
                "%{redacted}U",
                "/test/route?token=secret&page=2&token=other"
            ),
            "/test/route?token=***&page=***&token=***"
        );

        assert_eq!(
            render_format("%{redacted}U", "/test/route?flag&empty=&eq=a=b==&=onlyval"),
            "/test/route?flag&empty=***&eq=***&=***"
        );

        assert_eq!(
            render_format(
                "%{redacted}U",
                "/test/route?api%5Fkey=sec%26ret&q=hello%20world"
            ),
            "/test/route?api%5Fkey=***&q=***"
        );

        assert_eq!(
            render_format("%{redacted}U", "/test/route?a=1&&b=2&"),
            "/test/route?a=***&&b=***&"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_redacted_request_line() {
        assert_eq!(
            render_format("%{redacted}r", "/test/route"),
            "GET /test/route HTTP/1.1"
        );

        assert_eq!(
            render_format("%{redacted}r", "/test/route?token=secret&flag&eq=a=b"),
            "GET /test/route?token=***&flag&eq=*** HTTP/1.1"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_redacted_custom_replacement() {
        assert_eq!(
            render_format("%{redacted:[redacted]}U", "/test/route?token=secret&page=2"),
            "/test/route?token=[redacted]&page=[redacted]"
        );

        assert_eq!(
            render_format("%{redacted:[redacted]}r", "/test/route?token=secret&flag"),
            "GET /test/route?token=[redacted]&flag HTTP/1.1"
        );

        assert_eq!(
            render_format("%{redacted:}U", "/test/route?token=secret&page=2"),
            "/test/route?token=&page="
        );

        assert_eq!(
            render_format("%{redacted:a:b}U", "/test/route?token=secret"),
            "/test/route?token=a:b"
        );

        assert_eq!(
            render_format(
                "%{redacted}U %{redacted:<hidden>}r",
                "/test/route?token=secret"
            ),
            "/test/route?token=*** GET /test/route?token=<hidden> HTTP/1.1"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_unknown_and_escaped_redacted_keys() {
        assert_eq!(
            render_format("%{other}U %{other}r %s", "/test?a=1"),
            "%{other}U %{other}r 200"
        );

        assert_eq!(
            render_format(
                "%%{redacted}U %%{redacted}r %%{redacted:[redacted]}U",
                "/test?a=1"
            ),
            "%{redacted}U %{redacted}r %{redacted:[redacted]}U"
        );
    }

    #[cfg(feature = "macros")]
    #[tokio::test(flavor = "local")]
    async fn test_logger_macro_matches_runtime_format() {
        let mut macro_logger = crate::middleware::logger!(
            r#"%% %a "%r" "%{redacted}r" "%{redacted:[hidden]}U" %s %b %U %{r}a "%{User-Agent}i" "%{X-Test}o" %{CUSTOM_REQ}xi %{CUSTOM_RES}xo"#
        )
        .custom_request_replace("CUSTOM_REQ", |_req| "req_val".to_owned())
        .custom_response_replace("CUSTOM_RES", |_res| "res_val".to_owned());

        let mut runtime_logger = Logger::new(
            r#"%% %a "%r" "%{redacted}r" "%{redacted:[hidden]}U" %s %b %U %{r}a "%{User-Agent}i" "%{X-Test}o" %{CUSTOM_REQ}xi %{CUSTOM_RES}xo"#,
        )
        .custom_request_replace("CUSTOM_REQ", |_req| "req_val".to_owned())
        .custom_response_replace("CUSTOM_RES", |_res| "res_val".to_owned());

        let macro_format = &mut Rc::get_mut(&mut macro_logger.0).unwrap().format;
        let runtime_format = &mut Rc::get_mut(&mut runtime_logger.0).unwrap().format;

        let req = TestRequest::default()
            .uri("/hello?a=1")
            .peer_addr("127.0.0.1:8081".parse().unwrap())
            .insert_header((
                header::USER_AGENT,
                header::HeaderValue::from_static("ACTIX-WEB"),
            ))
            .insert_header((
                header::FORWARDED,
                header::HeaderValue::from_static("for=192.0.2.60;proto=http;by=203.0.113.43"),
            ))
            .to_srv_request();

        let now = OffsetDateTime::now_utc();

        for unit in &mut macro_format.0 {
            unit.render_request(now, &req);
        }

        for unit in &mut runtime_format.0 {
            unit.render_request(now, &req);
        }

        let http_req = TestRequest::default().to_http_request();
        let res = ServiceResponse::new(
            http_req,
            HttpResponse::Ok()
                .insert_header(("X-Test", "res-header"))
                .finish(),
        );

        for unit in &mut macro_format.0 {
            unit.render_response(&res);
        }

        for unit in &mut runtime_format.0 {
            unit.render_response(&res);
        }

        let macro_render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &macro_format.0 {
                unit.render(fmt, 256, now)?;
            }
            Ok(())
        };

        let runtime_render = |fmt: &mut fmt::Formatter<'_>| {
            for unit in &runtime_format.0 {
                unit.render(fmt, 256, now)?;
            }
            Ok(())
        };

        let macro_output = FormatDisplay(&macro_render).to_string();
        let runtime_output = FormatDisplay(&runtime_render).to_string();

        assert_eq!(macro_output, runtime_output);
        assert_eq!(
            macro_output,
            r#"% 127.0.0.1 "GET /hello?a=1 HTTP/1.1" "GET /hello?a=*** HTTP/1.1" "/hello?a=[hidden]" 200 256 /hello 192.0.2.60 "ACTIX-WEB" "res-header" req_val res_val"#
        );
    }
}
