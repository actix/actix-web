extern crate tls_rustls_023 as rustls;

use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};

use actix_http::{
    body::{BodyStream, SizedStream},
    error::{DispatchError, PayloadError},
    h3::quinn,
    header, HttpMessage as _, HttpService, KeepAlive, Method, Request, Response, StatusCode,
    Version,
};
use actix_service::{Service as _, ServiceFactory};
use bytes::{Buf as _, Bytes, BytesMut};
use futures_util::{stream, StreamExt as _};
use h3::{client::SendRequest, error::StreamError};
use quinn::crypto::rustls::QuicClientConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::{
    sync::{oneshot, Notify},
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};

type Client = SendRequest<h3_quinn::OpenStreams, Bytes>;
type ClientStream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

struct TestServer {
    addr: SocketAddr,
    client_endpoint: quinn::Endpoint,
    accept_task: JoinHandle<()>,
}

impl TestServer {
    /// Starts a server on the current thread.
    async fn start<S>(service: S) -> Self
    where
        S: ServiceFactory<quinn::Incoming, Config = (), Response = (), Error = DispatchError>,
        S::InitError: std::fmt::Debug,
        S::Service: 'static,
        S::Future: 'static,
    {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

        let server_tls = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap();

        let localhost = "127.0.0.1:0".parse().unwrap();
        let config = actix_http::h3::server_config(server_tls).unwrap();
        let endpoint = quinn::Endpoint::server(config, localhost).unwrap();
        let addr = endpoint.local_addr().unwrap();

        let service = service.new_service(()).await.unwrap();
        let accept_task = tokio::task::spawn_local(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::task::spawn_local(service.call(incoming));
            }
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let mut client_tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_tls.alpn_protocols = vec![b"h3".to_vec()];

        let mut client_endpoint = quinn::Endpoint::client(localhost).unwrap();
        client_endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(
            QuicClientConfig::try_from(client_tls).unwrap(),
        )));

        Self {
            addr,
            client_endpoint,
            accept_task,
        }
    }

    async fn connect(&self) -> (quinn::Connection, Client) {
        let quic = self
            .client_endpoint
            .connect(self.addr, "localhost")
            .unwrap()
            .await
            .unwrap();

        let (mut driver, client) = h3::client::new(h3_quinn::Connection::new(quic.clone()))
            .await
            .unwrap();
        tokio::task::spawn_local(async move { driver.wait_idle().await });

        (quic, client)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

fn request(method: http_1::Method) -> http_1::request::Builder {
    http_1::Request::builder()
        .method(method)
        .uri("https://localhost/path?query=1")
}

async fn get(client: &mut Client) -> Result<http_1::Response<Bytes>, StreamError> {
    let req = request(http_1::Method::GET).body(()).unwrap();
    let mut stream = client.send_request(req).await?;
    stream.finish().await?;
    read_response(stream).await
}

async fn read_response(mut stream: ClientStream) -> Result<http_1::Response<Bytes>, StreamError> {
    let (head, ()) = stream.recv_response().await?.into_parts();

    let mut body = BytesMut::new();
    while let Some(chunk) = stream.recv_data().await? {
        body.extend_from_slice(chunk.chunk());
    }

    Ok(http_1::Response::from_parts(head, body.freeze()))
}

async fn read_payload(req: &mut Request) -> Result<Bytes, PayloadError> {
    let mut payload = req.take_payload();
    let mut body = BytesMut::new();

    while let Some(chunk) = payload.next().await {
        body.extend_from_slice(&chunk?);
    }

    Ok(body.freeze())
}

#[tokio::test(flavor = "local")]
async fn request_and_response_heads() {
    #[derive(Clone)]
    struct OnConnect(SocketAddr);

    let srv = TestServer::start(
        HttpService::build()
            .on_connect_ext(|conn: &quinn::Connection, ext| {
                ext.insert(OnConnect(conn.remote_address()));
            })
            .h3(|req: Request| async move {
                assert_eq!(req.version(), Version::HTTP_3);
                assert_eq!(req.uri(), "https://localhost/path?query=1");
                assert_eq!(req.headers().get_all("x-multi").count(), 2);
                assert_eq!(
                    req.conn_data::<OnConnect>().unwrap().0,
                    req.peer_addr().unwrap()
                );

                Ok::<_, Infallible>(
                    Response::build(StatusCode::CREATED)
                        .insert_header(("x-method", req.method().as_str()))
                        .append_header(("set-cookie", "a=1"))
                        .append_header(("set-cookie", "b=2"))
                        // not allowed in HTTP/3
                        .insert_header((header::CONNECTION, "keep-alive"))
                        .insert_header((header::TRANSFER_ENCODING, "chunked"))
                        .body("hello"),
                )
            }),
    )
    .await;
    let (_quic, mut client) = srv.connect().await;

    for (method, expected_body) in [
        (http_1::Method::GET, "hello"),
        // the body is omitted but its length is not
        (http_1::Method::HEAD, ""),
    ] {
        let req = request(method.clone())
            .header("x-multi", "1")
            .header("x-multi", "2")
            .body(())
            .unwrap();
        let mut stream = client.send_request(req).await.unwrap();
        stream.finish().await.unwrap();
        let res = read_response(stream).await.unwrap();

        assert_eq!(res.status(), 201);
        assert_eq!(res.headers()["x-method"], method.as_str());
        assert_eq!(res.headers()["content-length"], "5");
        assert_eq!(res.headers().get_all("set-cookie").iter().count(), 2);
        assert!(res.headers().contains_key("date"));
        assert!(!res.headers().contains_key("connection"));
        assert!(!res.headers().contains_key("transfer-encoding"));
        assert_eq!(res.body(), expected_body);
    }
}

#[tokio::test(flavor = "local")]
async fn echo_large_body() {
    let srv = TestServer::start(HttpService::build().h3(|mut req: Request| async move {
        assert_eq!(req.method(), Method::POST);
        let payload = req.take_payload();
        Ok::<_, Infallible>(Response::ok().set_body(BodyStream::new(payload)))
    }))
    .await;
    let (_quic, mut client) = srv.connect().await;

    let data = (0..4_000_000_u32)
        .map(|n| (n % 251) as u8)
        .collect::<Bytes>();

    let req = request(http_1::Method::POST).body(()).unwrap();
    let (mut tx, mut rx) = client.send_request(req).await.unwrap().split();

    // Bodies are larger than the flow control windows, so they have to be streamed both ways.
    let send = async {
        for chunk in data.chunks(50_000) {
            tx.send_data(data.slice_ref(chunk)).await.unwrap();
        }
        tx.finish().await.unwrap();
    };
    let recv = async {
        assert_eq!(rx.recv_response().await.unwrap().status(), 200);
        let mut body = BytesMut::new();
        while let Some(chunk) = rx.recv_data().await.unwrap() {
            body.extend_from_slice(chunk.chunk());
        }
        body.freeze()
    };

    let ((), body) = tokio::join!(send, recv);
    assert!(body == data, "echoed body differs");
}

#[tokio::test(flavor = "local")]
async fn request_body_must_match_content_length() {
    let srv = TestServer::start(HttpService::build().h3(|mut req: Request| async move {
        Ok::<_, Infallible>(match read_payload(&mut req).await {
            Ok(body) => Response::ok().set_body(body),
            Err(err) => Response::with_body(StatusCode::BAD_REQUEST, err.to_string().into()),
        })
    }))
    .await;
    let (_quic, mut client) = srv.connect().await;

    for (content_length, status) in [("5", 200), ("6", 400), ("4", 400), ("invalid", 400)] {
        let req = request(http_1::Method::POST)
            .header("content-length", content_length)
            .body(())
            .unwrap();
        let mut stream = client.send_request(req).await.unwrap();
        // The server can reject the request without waiting for its body.
        let _ = stream.send_data(Bytes::from_static(b"hello")).await;
        let _ = stream.finish().await;

        let res = read_response(stream).await.unwrap();
        assert_eq!(res.status(), status, "Content-Length: {content_length}");
    }
}

#[tokio::test(flavor = "local")]
async fn failed_response_body_is_not_reported_as_complete() {
    let srv = TestServer::start(HttpService::build().h3(|_: Request| async {
        let body = stream::iter([Ok(Bytes::from_static(b"partial")), Err("body failed")]);
        Ok::<_, Infallible>(Response::ok().set_body(BodyStream::new(body)))
    }))
    .await;
    let (_quic, mut client) = srv.connect().await;

    let err = get(&mut client).await.unwrap_err();
    assert!(
        matches!(err, StreamError::RemoteTerminate { code, .. } if code == h3::error::Code::H3_INTERNAL_ERROR),
        "unexpected error: {err:?}"
    );

    // Other requests on the connection are not affected.
    get(&mut client).await.unwrap_err();
}

#[tokio::test(flavor = "local")]
async fn unread_request_body_does_not_break_response() {
    let srv = TestServer::start(
        HttpService::build()
            .h3(|_: Request| async { Ok::<_, Infallible>(Response::ok().set_body("ignored")) }),
    )
    .await;
    let (_quic, mut client) = srv.connect().await;

    let req = request(http_1::Method::POST).body(()).unwrap();
    let (mut tx, mut rx) = client.send_request(req).await.unwrap().split();

    // Never finishes the body. The server has to ask the client to stop.
    let send = async {
        let chunk = Bytes::from(vec![0; 100_000]);
        loop {
            if let Err(err) = tx.send_data(chunk.clone()).await {
                break err;
            }
        }
    };
    let recv = async {
        assert_eq!(rx.recv_response().await.unwrap().status(), 200);
        let mut body = BytesMut::new();
        while let Some(chunk) = rx.recv_data().await.unwrap() {
            body.extend_from_slice(chunk.chunk());
        }
        body
    };

    let (send_err, body) = timeout(Duration::from_secs(10), async { tokio::join!(send, recv) })
        .await
        .unwrap();
    assert_eq!(body, "ignored");
    assert!(send_err.is_h3_no_error(), "unexpected error: {send_err:?}");
}

#[tokio::test(flavor = "local")]
async fn oversized_request_head_is_rejected() {
    let srv = TestServer::start(
        HttpService::build().h3(|_: Request| async { Ok::<_, Infallible>(Response::ok()) }),
    )
    .await;
    let (_quic, mut client) = srv.connect().await;

    // Make sure that the client has received the server's limit.
    get(&mut client).await.unwrap();

    let req = request(http_1::Method::GET)
        .header("x-big", "a".repeat(200_000))
        .body(())
        .unwrap();
    let err = match client.send_request(req).await {
        Ok(_) => panic!("Server did not advertise its limit"),
        Err(err) => err,
    };
    assert!(matches!(err, StreamError::HeaderTooBig { .. }));
}

#[tokio::test(flavor = "local")]
async fn requests_are_multiplexed() {
    let srv = TestServer::start(HttpService::build().h3(|_: Request| async {
        sleep(Duration::from_millis(300)).await;
        Ok::<_, Infallible>(Response::ok())
    }))
    .await;
    let (_quic, client) = srv.connect().await;

    let start = Instant::now();
    let requests = (0..50).map(|_| {
        let mut client = client.clone();
        async move { get(&mut client).await.unwrap().status() }
    });
    let statuses = futures_util::future::join_all(requests).await;

    assert!(statuses.iter().all(|status| *status == 200));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "local")]
async fn keep_alive_only_applies_to_idle_connections() {
    let srv = TestServer::start(
        HttpService::build()
            .keep_alive(Duration::from_millis(300))
            .client_disconnect_timeout(Duration::from_millis(100))
            .h3(|_: Request| async {
                // longer than keep-alive
                sleep(Duration::from_millis(900)).await;
                Ok::<_, Infallible>(Response::ok())
            }),
    )
    .await;
    let (quic, mut client) = srv.connect().await;

    assert_eq!(get(&mut client).await.unwrap().status(), 200);
    assert!(quic.close_reason().is_none());

    timeout(Duration::from_secs(5), quic.closed())
        .await
        .expect("Idle connection was not closed");
}

#[tokio::test(flavor = "local")]
async fn connection_without_keep_alive_timeout_stays_open() {
    let srv = TestServer::start(
        HttpService::build()
            .keep_alive(KeepAlive::Os)
            .h3(|_: Request| async { Ok::<_, Infallible>(Response::ok()) }),
    )
    .await;
    let (quic, mut client) = srv.connect().await;

    get(&mut client).await.unwrap();
    timeout(Duration::from_millis(500), quic.closed())
        .await
        .unwrap_err();
    get(&mut client).await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn graceful_shutdown_finishes_requests() {
    let shutdown = Arc::new(Notify::new());
    let (started_tx, started_rx) = oneshot::channel();
    let started_tx = std::rc::Rc::new(std::cell::Cell::new(Some(started_tx)));

    let signal = Arc::clone(&shutdown);
    let srv = TestServer::start(
        HttpService::build()
            .client_disconnect_timeout(Duration::from_millis(200))
            .graceful_shutdown_signal(move || {
                let signal = Arc::clone(&signal);
                async move { signal.notified().await }
            })
            .h3(move |_: Request| {
                let started = started_tx.take();
                async move {
                    if let Some(started) = started {
                        started.send(()).unwrap();
                    }
                    sleep(Duration::from_millis(500)).await;
                    let body = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"done"))]);
                    Ok::<_, Infallible>(Response::ok().set_body(SizedStream::new(4, body)))
                }
            }),
    )
    .await;
    let (quic, client) = srv.connect().await;

    let mut in_flight = client.clone();
    let in_flight = tokio::task::spawn_local(async move { get(&mut in_flight).await });
    started_rx.await.unwrap();

    shutdown.notify_waiters();

    let res = in_flight.await.unwrap().unwrap();
    assert_eq!(res.body(), "done");

    timeout(Duration::from_secs(5), quic.closed())
        .await
        .expect("Connection was not closed after shutdown");
}

#[tokio::test(flavor = "local")]
async fn stalled_request_head_times_out() {
    let srv = TestServer::start(
        HttpService::build()
            .client_request_timeout(Duration::from_millis(300))
            .h3(|_: Request| async { Ok::<_, Infallible>(Response::ok()) }),
    )
    .await;
    let (quic, mut client) = srv.connect().await;

    // Start of a HEADERS frame that never completes.
    let (mut tx, mut rx) = quic.open_bi().await.unwrap();
    tx.write_all(&[0x01, 0x40]).await.unwrap();

    timeout(Duration::from_secs(5), rx.read_to_end(1024))
        .await
        .expect("Stalled request was not dropped")
        .ok();

    // Other requests on the connection are not affected.
    get(&mut client).await.unwrap();
}
