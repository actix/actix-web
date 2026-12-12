use std::{io, net::SocketAddr};

use actix_web::{dev::ServerHandle, web, App, FcgiServer, HttpRequest, HttpResponse};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

const BEGIN_REQUEST: u8 = 1;
const ABORT_REQUEST: u8 = 2;
const END_REQUEST: u8 = 3;
const PARAMS: u8 = 4;
const STDIN: u8 = 5;
const STDOUT: u8 = 6;
const GET_VALUES: u8 = 9;
const GET_VALUES_RESULT: u8 = 10;

const ROLE_RESPONDER: u16 = 1;

fn encode_len(len: usize, out: &mut Vec<u8>) {
    if len < 128 {
        out.push(len as u8);
    } else {
        out.extend_from_slice(&(len as u32 | 0x8000_0000).to_be_bytes());
    }
}

fn encode_params(pairs: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();

    for (name, value) in pairs {
        encode_len(name.len(), &mut out);
        encode_len(value.len(), &mut out);
        out.extend_from_slice(name);
        out.extend_from_slice(value);
    }

    out
}

fn decode_params(data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut pairs = Vec::new();
    let mut pos = 0;

    while pos < data.len() {
        let first = data[pos];
        let (name_len, read) = if first & 0x80 == 0 {
            (first as usize, 1)
        } else {
            (
                u32::from_be_bytes([first & 0x7f, data[pos + 1], data[pos + 2], data[pos + 3]])
                    as usize,
                4,
            )
        };
        pos += read;

        let first = data[pos];
        let (value_len, read) = if first & 0x80 == 0 {
            (first as usize, 1)
        } else {
            (
                u32::from_be_bytes([first & 0x7f, data[pos + 1], data[pos + 2], data[pos + 3]])
                    as usize,
                4,
            )
        };
        pos += read;

        pairs.push((
            data[pos..pos + name_len].to_vec(),
            data[pos + name_len..pos + name_len + value_len].to_vec(),
        ));
        pos += name_len + value_len;
    }

    pairs
}

fn make_record(kind: u8, request_id: u16, content: &[u8]) -> Vec<u8> {
    let chunks: Vec<&[u8]> = if content.is_empty() {
        vec![content]
    } else {
        content.chunks(u16::MAX as usize).collect()
    };

    let mut out = Vec::new();
    for chunk in chunks {
        let padding = (8 - chunk.len() % 8) % 8;
        out.push(1); // version
        out.push(kind);
        out.extend_from_slice(&request_id.to_be_bytes());
        out.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        out.push(padding as u8);
        out.push(0);
        out.extend_from_slice(chunk);
        out.resize(out.len() + padding, 0);
    }

    out
}

fn begin_body(role: u16, flags: u8) -> [u8; 8] {
    let mut body = [0u8; 8];
    body[..2].copy_from_slice(&role.to_be_bytes());
    body[2] = flags;
    body
}

async fn read_record<S>(stream: &mut S) -> io::Result<(u8, u16, Vec<u8>)>
where
    S: AsyncRead + Unpin,
{
    let mut header = [0u8; 8];
    stream.read_exact(&mut header).await?;

    let kind = header[1];
    let request_id = u16::from_be_bytes([header[2], header[3]]);
    let content_len = u16::from_be_bytes([header[4], header[5]]) as usize;
    let padding_len = header[6] as usize;

    let mut buf = vec![0u8; content_len + padding_len];
    stream.read_exact(&mut buf).await?;

    Ok((kind, request_id, buf[..content_len].to_vec()))
}

struct FcgiResponse {
    status: u16,
    headers: Vec<u8>,
    body: Vec<u8>,
    protocol_status: u8,
}

async fn send_request<S>(
    stream: &mut S,
    pairs: &[(&[u8], &[u8])],
    body_chunks: &[&[u8]],
    flags: u8,
) -> FcgiResponse
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream
        .write_all(&make_record(
            BEGIN_REQUEST,
            1,
            &begin_body(ROLE_RESPONDER, flags),
        ))
        .await
        .unwrap();
    stream
        .write_all(&make_record(PARAMS, 1, &encode_params(pairs)))
        .await
        .unwrap();
    stream
        .write_all(&make_record(PARAMS, 1, &[]))
        .await
        .unwrap();

    for chunk in body_chunks {
        stream
            .write_all(&make_record(STDIN, 1, chunk))
            .await
            .unwrap();
    }
    stream.write_all(&make_record(STDIN, 1, &[])).await.unwrap();

    read_response(stream).await
}

async fn read_response<S>(stream: &mut S) -> FcgiResponse
where
    S: AsyncRead + Unpin,
{
    let mut stdout = Vec::new();
    loop {
        let (kind, _, content) = read_record(stream).await.unwrap();
        if kind == STDOUT {
            if content.is_empty() {
                break;
            }
            stdout.extend_from_slice(&content);
        }
    }

    let end = loop {
        let (kind, _, content) = read_record(stream).await.unwrap();
        if kind == END_REQUEST {
            break content;
        }
    };

    let head_end = stdout
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let headers = stdout[..head_end + 2].to_vec();
    let body = stdout[head_end + 4..].to_vec();
    let status = String::from_utf8_lossy(&headers)
        .lines()
        .find_map(|line| line.strip_prefix("Status: "))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);

    FcgiResponse {
        status,
        headers,
        body,
        protocol_status: end[4],
    }
}

async fn start_uri_echo_server() -> (ServerHandle, SocketAddr) {
    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();

    let srv =
        FcgiServer::new(|| {
            App::new().default_service(web::route().to(|req: HttpRequest| async move {
                HttpResponse::Ok().body(req.uri().to_string())
            }))
        })
        .workers(1)
        .disable_signals()
        .system_exit()
        .listen(listener)
        .unwrap()
        .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);
    (handle, addr)
}

async fn start_auth_echo_server() -> (ServerHandle, SocketAddr) {
    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();

    let srv = FcgiServer::new(|| {
        App::new().default_service(web::route().to(|req: HttpRequest| async move {
            let auth = req
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("none");
            HttpResponse::Ok().body(auth.to_owned())
        }))
    })
    .workers(1)
    .disable_signals()
    .system_exit()
    .listen(listener)
    .unwrap()
    .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);
    (handle, addr)
}

async fn start_echo_server() -> (ServerHandle, SocketAddr) {
    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();

    let srv = FcgiServer::new(|| {
        App::new()
            .service(
                web::resource("/hello")
                    .route(web::get().to(|| async { HttpResponse::Ok().body("hello world") })),
            )
            .service(web::resource("/echo").route(web::post().to(
                |req: HttpRequest, body: web::Bytes| async move {
                    let content_type = req
                        .headers()
                        .get("content-type")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("none");
                    HttpResponse::Ok()
                        .body(format!("{content_type}:{}", String::from_utf8_lossy(&body)))
                },
            )))
    })
    .workers(1)
    .disable_signals()
    .system_exit()
    .listen(listener)
    .unwrap()
    .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);
    (handle, addr)
}

fn base_params(uri: &[u8]) -> Vec<(&'static [u8], Vec<u8>)> {
    vec![
        (b"REQUEST_METHOD", b"GET".to_vec()),
        (b"REQUEST_URI", uri.to_vec()),
        (b"SERVER_PROTOCOL", b"HTTP/1.1".to_vec()),
        (b"SERVER_NAME", b"localhost".to_vec()),
        (b"HTTP_HOST", b"localhost".to_vec()),
        (b"REMOTE_ADDR", b"127.0.0.1".to_vec()),
        (b"REMOTE_PORT", b"12345".to_vec()),
    ]
}

fn as_refs<'a>(params: &'a [(&'static [u8], Vec<u8>)]) -> Vec<(&'a [u8], &'a [u8])> {
    params.iter().map(|(k, v)| (*k, v.as_slice())).collect()
}

#[tokio::test(flavor = "local")]
async fn get_request_is_routed_and_response_written() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let params = base_params(b"/hello");
    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;

    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"hello world");
    assert!(String::from_utf8_lossy(&res.headers).contains("Status: 200 OK"));
    assert_eq!(res.protocol_status, 0);

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn post_body_is_streamed_to_application() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/echo");
    params[0].1 = b"POST".to_vec();
    params.push((b"CONTENT_TYPE", b"text/plain".to_vec()));
    params.push((b"CONTENT_LENGTH", b"9".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[b"abc", b"def", b"ghi"], 0).await;

    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"text/plain:abcdefghi");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn stdin_records_before_params_terminator_keep_order() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/echo");
    params[0].1 = b"POST".to_vec();
    params.push((b"CONTENT_TYPE", b"text/plain".to_vec()));

    stream
        .write_all(&make_record(
            BEGIN_REQUEST,
            1,
            &begin_body(ROLE_RESPONDER, 0),
        ))
        .await
        .unwrap();
    stream
        .write_all(&make_record(PARAMS, 1, &encode_params(&as_refs(&params))))
        .await
        .unwrap();

    // More chunks than the stdin channel's capacity arrive before PARAMS ends. They must be
    // yielded before records that arrive after the terminator, without blocking the reader.
    for i in 0u8..12 {
        let chunk = [b'0' + i];
        stream
            .write_all(&make_record(STDIN, 1, &chunk))
            .await
            .unwrap();
    }
    stream
        .write_all(&make_record(PARAMS, 1, &[]))
        .await
        .unwrap();
    stream.write_all(&make_record(STDIN, 1, &[])).await.unwrap();

    let res = read_response(&mut stream).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"text/plain:0123456789:;");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn script_name_is_stripped_for_routing() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/myapp/hello?x=1");
    params.push((b"SCRIPT_NAME", b"/myapp".to_vec()));
    params.push((b"PATH_INFO", b"/hello".to_vec()));
    params.push((b"QUERY_STRING", b"x=1".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;

    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"hello world");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn headers_and_request_uri_reach_the_application() {
    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();

    let srv = FcgiServer::new(|| {
        App::new().default_service(web::route().to(|req: HttpRequest| async move {
            let custom = req
                .headers()
                .get("x-test")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("none");
            HttpResponse::Ok().body(format!("{}|{}", req.uri(), custom))
        }))
    })
    .workers(1)
    .disable_signals()
    .system_exit()
    .listen(listener)
    .unwrap()
    .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut params = base_params(b"/hello?x=1");
    params.push((b"HTTP_X_TEST", b"passed".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.body, b"/hello?x=1|passed");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn apache_style_params_keep_request_uri_when_path_info_is_empty() {
    let (handle, addr) = start_uri_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    // Apache's FastCGI handlers commonly set SCRIPT_NAME to the whole script URI and leave
    // PATH_INFO empty. The application must still see the original REQUEST_URI.
    let mut params = base_params(b"/index.fcgi?x=1");
    params.push((b"SCRIPT_NAME", b"/index.fcgi".to_vec()));
    params.push((b"PATH_INFO", b"".to_vec()));
    params.push((b"QUERY_STRING", b"x=1".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.body, b"/index.fcgi?x=1");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn empty_request_uri_falls_back_to_cgi_variables() {
    let (handle, addr) = start_uri_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/");
    params[1].1 = b"".to_vec(); // REQUEST_URI
    params.push((b"SCRIPT_NAME", b"/app".to_vec()));
    params.push((b"PATH_INFO", b"/hello".to_vec()));
    params.push((b"QUERY_STRING", b"x=1".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.body, b"/hello?x=1");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn http_authorization_header_reaches_application() {
    let (handle, addr) = start_auth_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/");
    params.push((b"HTTP_AUTHORIZATION", b"Bearer abc123".to_vec()));
    // A normal HTTP_ variable takes precedence over Apache's redirect variant.
    params.push((
        b"REDIRECT_HTTP_AUTHORIZATION",
        b"Bearer overridden".to_vec(),
    ));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.body, b"Bearer abc123");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn redirect_http_authorization_is_used_as_fallback() {
    let (handle, addr) = start_auth_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let mut params = base_params(b"/");
    params.push((
        b"REDIRECT_HTTP_AUTHORIZATION",
        b"Basic dXNlcjpwYXNz".to_vec(),
    ));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.body, b"Basic dXNlcjpwYXNz");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn management_values_are_answered() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let pairs = encode_params(&[
        (b"FCGI_MAX_CONNS".as_slice(), b"".as_slice()),
        (b"FCGI_MAX_REQS".as_slice(), b"".as_slice()),
        (b"FCGI_MPXS_CONNS".as_slice(), b"".as_slice()),
    ]);
    stream
        .write_all(&make_record(GET_VALUES, 0, &pairs))
        .await
        .unwrap();

    let (kind, id, content) = read_record(&mut stream).await.unwrap();
    assert_eq!(kind, GET_VALUES_RESULT);
    assert_eq!(id, 0);

    let values: Vec<_> = decode_params(&content)
        .into_iter()
        .map(|(name, value)| {
            (
                String::from_utf8(name).unwrap(),
                String::from_utf8(value).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        values,
        vec![
            ("FCGI_MAX_CONNS".to_owned(), "1".to_owned()),
            ("FCGI_MAX_REQS".to_owned(), "1".to_owned()),
            ("FCGI_MPXS_CONNS".to_owned(), "0".to_owned()),
        ]
    );

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn unknown_role_is_reported() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream
        .write_all(&make_record(BEGIN_REQUEST, 1, &begin_body(2, 0)))
        .await
        .unwrap();

    let (kind, id, content) = read_record(&mut stream).await.unwrap();
    assert_eq!(kind, END_REQUEST);
    assert_eq!(id, 1);
    assert_eq!(content[4], 3); // FCGI_UNKNOWN_ROLE

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn https_param_sets_request_scheme() {
    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();

    let srv = FcgiServer::new(|| {
        App::new().default_service(web::route().to(|req: HttpRequest| async move {
            HttpResponse::Ok().body(format!(
                "{}|{}|{}",
                req.connection_info().scheme(),
                req.uri(),
                req.full_url()
            ))
        }))
    })
    .workers(1)
    .disable_signals()
    .system_exit()
    .listen(listener)
    .unwrap()
    .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut params = base_params(b"/");
    params.push((b"HTTPS", b"on".to_vec()));

    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    // The URI stays origin-form; the scheme is available through ConnectionInfo.
    assert_eq!(res.body, b"https|/|https://localhost/");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn multiple_requests_reuse_one_connection() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    let params = base_params(b"/hello");
    for _ in 0..3 {
        let res = send_request(&mut stream, &as_refs(&params), &[], 1).await;
        assert_eq!(res.status, 200);
        assert_eq!(res.body, b"hello world");
    }

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn keep_conn_flag_is_honored() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream
        .write_all(&make_record(
            BEGIN_REQUEST,
            1,
            &begin_body(ROLE_RESPONDER, 0),
        ))
        .await
        .unwrap();
    stream
        .write_all(&make_record(
            PARAMS,
            1,
            &encode_params(&as_refs(&base_params(b"/hello"))),
        ))
        .await
        .unwrap();
    stream
        .write_all(&make_record(PARAMS, 1, &[]))
        .await
        .unwrap();
    stream.write_all(&make_record(STDIN, 1, &[])).await.unwrap();

    // Drain the first response.
    loop {
        let (kind, _, content) = read_record(&mut stream).await.unwrap();
        if kind == STDOUT && content.is_empty() {
            break;
        }
    }
    read_record(&mut stream).await.unwrap(); // END_REQUEST

    // Without FCGI_KEEP_CONN the server closes the connection after one request.
    let mut eof = [0u8; 1];
    assert_eq!(stream.read(&mut eof).await.unwrap(), 0);

    handle.stop(false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn uds_listener_is_supported() {
    use std::os::unix::net::UnixListener;

    let path = std::env::temp_dir().join(format!("actix-fcgi-test-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();

    let srv = FcgiServer::new(|| {
        App::new().default_service(web::route().to(|| async { HttpResponse::Ok().body("uds") }))
    })
    .workers(1)
    .disable_signals()
    .system_exit()
    .listen_uds(listener)
    .unwrap()
    .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);

    let std_stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
    std_stream.set_nonblocking(true).unwrap();
    let mut stream = tokio::net::UnixStream::from_std(std_stream).unwrap();

    let params = base_params(b"/");
    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"uds");

    handle.stop(false).await;
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test(flavor = "local")]
async fn inherited_listening_socket_is_supported() {
    use std::os::fd::IntoRawFd;

    let addr = actix_test::unused_addr();
    let listener = std::net::TcpListener::bind(addr).unwrap();
    let fd = listener.into_raw_fd();

    let srv =
        FcgiServer::new(|| {
            App::new().default_service(web::route().to(|req: HttpRequest| async move {
                HttpResponse::Ok().body(req.uri().to_string())
            }))
        })
        .workers(1)
        .disable_signals()
        .system_exit()
        .listen_fd(fd)
        .unwrap()
        .run();

    let handle = srv.handle();
    actix_rt::spawn(srv);

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut params = base_params(b"/app.fcgi/hello?x=1");
    params.push((b"SCRIPT_NAME", b"/app.fcgi".to_vec()));
    params.push((b"PATH_INFO", b"/hello".to_vec()));
    params.push((b"QUERY_STRING", b"x=1".to_vec()));
    let res = send_request(&mut stream, &as_refs(&params), &[], 0).await;
    assert_eq!(res.status, 200);
    assert_eq!(res.body, b"/hello?x=1");

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn abort_request_closes_connection() {
    let (handle, addr) = start_echo_server().await;
    let mut stream = TcpStream::connect(addr).await.unwrap();

    stream
        .write_all(&make_record(ABORT_REQUEST, 1, &[]))
        .await
        .unwrap();

    let mut buf = [0u8; 1];
    assert_eq!(stream.read(&mut buf).await.unwrap(), 0);

    handle.stop(false).await;
}
