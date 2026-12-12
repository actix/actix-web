//! Service that turns FastCGI connections into Actix Web requests.

use std::{
    fmt,
    future::poll_fn,
    io,
    marker::PhantomData,
    net::{IpAddr, SocketAddr},
    rc::Rc,
    task::{Context, Poll},
};

use actix_http::{
    body::{BoxBody, MessageBody},
    error::PayloadError,
    header::{self, HeaderMap, HeaderName, HeaderValue},
    BoxedPayloadStream, Method, Payload, Request, Response, Uri, Version,
};
use actix_service::{Service, ServiceFactory};
use bytes::{BufMut, Bytes, BytesMut};
use futures_core::future::LocalBoxFuture;
use futures_util::StreamExt;
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::mpsc,
};

use super::codec::{
    decode_begin_request, decode_params, encode_end_request, encode_pair, read_record,
    write_record, ABORT_REQUEST, BEGIN_REQUEST, CANT_MPX_CONN, END_REQUEST, GET_VALUES,
    GET_VALUES_RESULT, KEEP_CONN, PARAMS, REQUEST_COMPLETE, ROLE_RESPONDER, STDIN, STDOUT,
    UNKNOWN_ROLE, UNKNOWN_TYPE,
};

/// A FastCGI service factory wrapping an application service.
pub(crate) struct FcgiService<S, B> {
    srv: S,
    allowed_addrs: Option<Vec<IpAddr>>,
    _phantom: PhantomData<B>,
}

impl<S, B> FcgiService<S, B> {
    pub(crate) fn new(srv: S, allowed_addrs: Option<Vec<IpAddr>>) -> Self {
        Self {
            srv,
            allowed_addrs,
            _phantom: PhantomData,
        }
    }
}

impl<T, S, B> ServiceFactory<(T, Option<SocketAddr>)> for FcgiService<S, B>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    S: ServiceFactory<Request, Config = ()> + 'static,
    S::Service: 'static,
    S::Response: Into<Response<B>>,
    S::Error: Into<Response<BoxBody>>,
    S::InitError: fmt::Debug,
    S::Future: 'static,
    B: MessageBody + 'static,
{
    type Response = ();
    type Error = ();
    type Config = ();
    type Service = FcgiServiceHandler<S::Service, B, T>;
    type InitError = ();
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, _: ()) -> Self::Future {
        let fut = self.srv.new_service(());
        let allowed_addrs = self.allowed_addrs.clone();

        Box::pin(async move {
            match fut.await {
                Ok(srv) => Ok(FcgiServiceHandler {
                    srv: Rc::new(srv),
                    allowed_addrs,
                    _phantom: PhantomData,
                }),
                Err(err) => {
                    tracing::error!("FastCGI application service initialization failed: {err:?}");
                    Err(())
                }
            }
        })
    }
}

/// Per-worker FastCGI connection handler.
pub(crate) struct FcgiServiceHandler<S, B, T> {
    srv: Rc<S>,
    allowed_addrs: Option<Vec<IpAddr>>,
    _phantom: PhantomData<(B, T)>,
}

impl<S, B, T> Service<(T, Option<SocketAddr>)> for FcgiServiceHandler<S, B, T>
where
    T: AsyncRead + AsyncWrite + Unpin + 'static,
    S: Service<Request> + 'static,
    S::Response: Into<Response<B>>,
    S::Error: Into<Response<BoxBody>>,
    S::Future: 'static,
    B: MessageBody + 'static,
{
    type Response = ();
    type Error = ();
    type Future = LocalBoxFuture<'static, Result<(), ()>>;

    fn poll_ready(&self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // As with the HTTP dispatcher, a single connection handles one request at a time;
        // backpressure is applied by the accept loop's connection counter instead.
        Poll::Ready(Ok(()))
    }

    fn call(&self, (io, peer_addr): (T, Option<SocketAddr>)) -> Self::Future {
        if let (Some(addrs), Some(addr)) = (&self.allowed_addrs, peer_addr) {
            if !addrs.contains(&addr.ip()) {
                tracing::warn!("rejecting FastCGI connection from disallowed address: {addr}");
                return Box::pin(async { Ok(()) });
            }
        }

        let srv = Rc::clone(&self.srv);

        Box::pin(async move {
            let (read_half, write_half) = tokio::io::split(io);
            let mut reader = BufReader::new(read_half);
            let mut writer = write_half;

            loop {
                let record = match read_record(&mut reader).await {
                    Ok(record) => record,
                    Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                    Err(err) => {
                        tracing::debug!("FastCGI connection read error: {err}");
                        return Err(());
                    }
                };

                match record.kind {
                    GET_VALUES => {
                        let names = decode_params(&record.content).unwrap_or_default();
                        let mut values = BytesMut::new();

                        for (name, _) in names {
                            let value: &[u8] = match name.as_ref() {
                                b"FCGI_MAX_CONNS" => b"1",
                                b"FCGI_MAX_REQS" => b"1",
                                b"FCGI_MPXS_CONNS" => b"0",
                                _ => continue,
                            };
                            encode_pair(&name, value, &mut values);
                        }

                        if write_record(&mut writer, GET_VALUES_RESULT, record.request_id, &values)
                            .await
                            .is_err()
                        {
                            return Err(());
                        }
                    }

                    BEGIN_REQUEST => {
                        let (role, flags) = match decode_begin_request(&record.content) {
                            Ok(vals) => vals,
                            Err(err) => {
                                tracing::debug!("invalid FastCGI BEGIN_REQUEST: {err}");
                                return Err(());
                            }
                        };

                        if role != ROLE_RESPONDER {
                            let body = encode_end_request(0, UNKNOWN_ROLE);
                            if write_record(&mut writer, END_REQUEST, record.request_id, &body)
                                .await
                                .is_err()
                            {
                                return Err(());
                            }

                            if flags & KEEP_CONN == 0 {
                                return Ok(());
                            }
                            continue;
                        }

                        let keep_conn = flags & KEEP_CONN != 0;
                        let request_id = record.request_id;

                        // PARAMS precede STDIN in the FastCGI stream. Buffer any STDIN that
                        // happens to arrive early so the payload stream stays in order.
                        let mut params = Vec::new();
                        let mut early_stdin = Vec::new();
                        loop {
                            let part = read_record(&mut reader).await.map_err(|_| ())?;
                            if part.request_id != request_id {
                                continue;
                            }

                            match part.kind {
                                PARAMS if part.content.is_empty() => break,
                                PARAMS => {
                                    let mut decoded =
                                        decode_params(&part.content).map_err(|err| {
                                            tracing::debug!(
                                                "malformed FastCGI PARAMS record: {err}"
                                            );
                                        })?;
                                    params.append(&mut decoded);
                                }
                                STDIN if !part.content.is_empty() => early_stdin.push(part.content),
                                ABORT_REQUEST => return Ok(()),
                                _ => {}
                            }
                        }

                        // One request at a time per connection (FCGI_MPXS_CONNS=0). The stdin
                        // reader runs alongside the application so large uploads are streamed
                        // instead of being buffered in memory.
                        let (tx, rx) = mpsc::channel::<Result<Bytes, PayloadError>>(8);

                        let stdin_reader = actix_rt::spawn(async move {
                            let mut discard = false;

                            loop {
                                let part = match read_record(&mut reader).await {
                                    Ok(part) => part,
                                    Err(_) => break,
                                };

                                if part.request_id != request_id {
                                    continue;
                                }

                                match part.kind {
                                    STDIN if part.content.is_empty() => break,
                                    STDIN if !discard => {
                                        // Once the application has dropped the payload receiver,
                                        // keep draining stdin until its terminator.
                                        discard = tx.send(Ok(part.content)).await.is_err();
                                    }
                                    ABORT_REQUEST => break,
                                    _ => {}
                                }
                            }

                            reader
                        });

                        // Yield records buffered before the PARAMS terminator first so the body
                        // keeps its wire order.
                        let early_stdin = futures_util::stream::iter(
                            early_stdin.into_iter().map(Ok::<_, PayloadError>),
                        );
                        let stdin_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                            rx.recv().await.map(|item| (item, rx))
                        });
                        let payload: BoxedPayloadStream = Box::pin(early_stdin.chain(stdin_stream));
                        let is_head = param(&params, "REQUEST_METHOD") == Some(b"HEAD".as_slice());
                        let req = match build_request(&params, payload, peer_addr) {
                            Ok(req) => req,
                            Err(err) => {
                                tracing::debug!("invalid FastCGI request parameters: {err}");
                                let body = encode_end_request(0, CANT_MPX_CONN);
                                if write_record(&mut writer, END_REQUEST, request_id, &body)
                                    .await
                                    .is_err()
                                {
                                    return Err(());
                                }
                                reader = stdin_reader.await.map_err(|_| ())?;
                                if !keep_conn {
                                    return Ok(());
                                }
                                continue;
                            }
                        };

                        let res = match srv.call(req).await {
                            Ok(res) => res.into().map_into_boxed_body(),
                            Err(err) => err.into(),
                        };

                        if write_response(&mut writer, request_id, res, is_head)
                            .await
                            .is_err()
                        {
                            return Err(());
                        }

                        reader = stdin_reader.await.map_err(|_| ())?;

                        if !keep_conn {
                            return Ok(());
                        }
                    }

                    ABORT_REQUEST => return Ok(()),

                    UNKNOWN_TYPE => {}

                    other => {
                        let body = [other];
                        if write_record(&mut writer, UNKNOWN_TYPE, record.request_id, &body)
                            .await
                            .is_err()
                        {
                            return Err(());
                        }
                    }
                }
            }
        })
    }
}

fn param<'a>(params: &'a [(Bytes, Bytes)], key: &str) -> Option<&'a [u8]> {
    params
        .iter()
        .find(|(name, _)| name.as_ref() == key.as_bytes())
        .map(|(_, value)| value.as_ref())
}

/// Build an Actix Web request from CGI/FastCGI parameters.
fn build_request(
    params: &[(Bytes, Bytes)],
    payload: BoxedPayloadStream,
    peer_addr: Option<SocketAddr>,
) -> io::Result<Request> {
    let method = param(params, "REQUEST_METHOD")
        .and_then(|value| Method::from_bytes(value).ok())
        .unwrap_or(Method::GET);

    let version = match param(params, "SERVER_PROTOCOL").unwrap_or(b"HTTP/1.1") {
        b"HTTP/1.0" => Version::HTTP_10,
        b"HTTP/2.0" => Version::HTTP_2,
        _ => Version::HTTP_11,
    };

    let uri = build_uri(params)?;

    let mut req = Request::with_payload(Payload::from(payload));
    let head = req.head_mut();
    head.method = method;
    head.version = version;
    head.uri = uri;
    head.peer_addr = remote_addr(params).or(peer_addr);
    head.headers = build_headers(params);

    // The web server terminates TLS and tells us about it via CGI parameters. Forward that as a
    // trusted proxy header so ConnectionInfo::scheme() (and therefore full_url()) sees "https"
    // while req.uri() stays an origin-form request target.
    if is_https(params) {
        head.headers
            .insert(header::X_FORWARDED_PROTO, HeaderValue::from_static("https"));
    }

    Ok(req)
}

fn build_uri(params: &[(Bytes, Bytes)]) -> io::Result<Uri> {
    // Some process managers (notably Apache's mod_fcgid) send an empty REQUEST_URI, or omit
    // PATH_INFO while SCRIPT_NAME already covers the whole path. Treat an empty value like a
    // missing one so the URI can still be reconstructed from the CGI variables.
    let request_uri = param(params, "REQUEST_URI").filter(|value| !value.is_empty());

    let raw = match request_uri {
        Some(value) => String::from_utf8_lossy(value).into_owned(),
        None => {
            let mut uri = String::new();

            if let Some(script_name) = param(params, "SCRIPT_NAME") {
                uri.push_str(&String::from_utf8_lossy(script_name));
            }
            if let Some(path_info) = param(params, "PATH_INFO") {
                uri.push_str(&String::from_utf8_lossy(path_info));
            }
            if uri.is_empty() {
                uri.push('/');
            }
            if let Some(query) = param(params, "QUERY_STRING") {
                if !query.is_empty() {
                    uri.push('?');
                    uri.push_str(&String::from_utf8_lossy(query));
                }
            }

            uri
        }
    };

    let (raw_path, query) = match raw.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (raw.as_str(), None),
    };

    // Prefer PATH_INFO so routes work the same whether the app is mounted at the root or
    // underneath a FastCGI script path in the web server. Otherwise, strip SCRIPT_NAME only
    // when it leaves a non-empty path; when it consumes the whole URI (common with Apache's
    // FastCGI handlers), keep the original REQUEST_URI instead of collapsing to "/".
    let path = match param(params, "PATH_INFO").filter(|value| !value.is_empty()) {
        Some(path_info) => String::from_utf8_lossy(path_info).into_owned(),
        None => {
            let mut stripped = raw_path;

            if let Some(script_name) =
                param(params, "SCRIPT_NAME").filter(|value| !value.is_empty())
            {
                let prefix = String::from_utf8_lossy(script_name);
                if let Some(rest) = raw_path.strip_prefix(prefix.as_ref()) {
                    if !rest.is_empty() {
                        stripped = rest;
                    }
                }
            }

            stripped.to_owned()
        }
    };

    let mut path = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };

    if let Some(query) = query {
        path.push('?');
        path.push_str(query);
    }

    // REQUEST_URI is the HTTP request target (path and query), not a full URL. The scheme and
    // authority are carried by separate CGI variables and HTTP_HOST, and are exposed through
    // ConnectionInfo rather than by making req.uri() absolute.
    Uri::try_from(path.as_str()).map_err(invalid_request)
}

fn is_https(params: &[(Bytes, Bytes)]) -> bool {
    param(params, "HTTPS").is_some_and(|value| value.eq_ignore_ascii_case(b"on") || value == b"1")
        || param(params, "REQUEST_SCHEME").is_some_and(|value| value.eq_ignore_ascii_case(b"https"))
}

fn build_headers(params: &[(Bytes, Bytes)]) -> HeaderMap {
    let mut headers = HeaderMap::new();

    for (name, value) in params {
        let Some(header_name) = name.strip_prefix(b"HTTP_") else {
            continue;
        };

        // CONTENT_TYPE / CONTENT_LENGTH are passed as dedicated CGI variables; their
        // HTTP_ counterparts are duplicates added by some web servers.
        if header_name.eq_ignore_ascii_case(b"CONTENT_LENGTH")
            || header_name.eq_ignore_ascii_case(b"CONTENT_TYPE")
        {
            continue;
        }

        let name_bytes: Vec<u8> = header_name
            .iter()
            .map(|byte| match byte {
                b'_' => b'-',
                _ => byte.to_ascii_lowercase(),
            })
            .collect();

        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(&name_bytes),
            HeaderValue::from_bytes(value),
        ) {
            headers.append(name, value);
        }
    }

    // Apache moves the client's Authorization header to REDIRECT_HTTP_AUTHORIZATION when an
    // internal redirect occurs. Use it only when a normal HTTP_AUTHORIZATION was not supplied.
    if !headers.contains_key(header::AUTHORIZATION) {
        if let Some(value) =
            param(params, "REDIRECT_HTTP_AUTHORIZATION").filter(|value| !value.is_empty())
        {
            if let Ok(value) = HeaderValue::from_bytes(value) {
                headers.insert(header::AUTHORIZATION, value);
            }
        }
    }

    if let Some(value) = param(params, "CONTENT_TYPE").filter(|value| !value.is_empty()) {
        if let Ok(value) = HeaderValue::from_bytes(value) {
            headers.insert(header::CONTENT_TYPE, value);
        }
    }

    if let Some(value) = param(params, "HTTP_HOST") {
        if let Ok(value) = HeaderValue::from_bytes(value) {
            headers.insert(header::HOST, value);
        }
    }

    headers
}

fn remote_addr(params: &[(Bytes, Bytes)]) -> Option<SocketAddr> {
    let ip = std::str::from_utf8(param(params, "REMOTE_ADDR")?)
        .ok()?
        .parse::<IpAddr>()
        .ok()?;
    let port = param(params, "REMOTE_PORT")
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);

    Some(SocketAddr::new(ip, port))
}

/// Write a FastCGI stdout stream and terminal END_REQUEST record.
async fn write_response<W>(
    io: &mut W,
    request_id: u16,
    res: Response<BoxBody>,
    is_head: bool,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut head = BytesMut::from(
        format!(
            "Status: {} {}\r\n",
            res.status().as_u16(),
            res.head().reason()
        )
        .as_bytes(),
    );

    for (name, value) in res.headers().iter() {
        // Hop-by-hop headers are managed by the web server, not the FastCGI application.
        // Content-Length is omitted because the body is streamed and may be transformed.
        if matches!(
            name.as_str(),
            "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "content-length"
        ) {
            continue;
        }

        head.put_slice(name.as_str().as_bytes());
        head.put_slice(b": ");
        head.put_slice(value.as_bytes());
        head.put_slice(b"\r\n");
    }

    head.put_slice(b"\r\n");
    write_record(io, STDOUT, request_id, &head).await?;

    if !is_head {
        let mut body = Box::pin(res.into_body());
        loop {
            let chunk = poll_fn(|cx| body.as_mut().poll_next(cx)).await;
            match chunk {
                Some(Ok(bytes)) if !bytes.is_empty() => {
                    write_record(io, STDOUT, request_id, &bytes).await?
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    tracing::error!("error streaming FastCGI response body: {err}");
                    break;
                }
                None => break,
            }
        }
    }

    // Terminate the stdout stream and the request.
    write_record(io, STDOUT, request_id, &[]).await?;
    write_record(
        io,
        END_REQUEST,
        request_id,
        &encode_end_request(0, REQUEST_COMPLETE),
    )
    .await
}

fn invalid_request(_: impl fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid FastCGI request URI")
}
