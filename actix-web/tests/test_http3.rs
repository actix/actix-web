extern crate tls_openssl as openssl;
extern crate tls_rustls as rustls;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use actix_http::h3::quinn;
use actix_web::{
    dev::ServerHandle, http::Version, web, App, HttpRequest, HttpResponse, HttpServer,
};
use bytes::{Buf as _, Bytes, BytesMut};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::time::timeout;

fn tls_config() -> (rustls::ServerConfig, CertificateDer<'static>) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();

    (config, cert.der().clone())
}

async fn index(req: HttpRequest) -> HttpResponse {
    let info = req.connection_info();

    HttpResponse::Ok()
        .insert_header(("x-version", format!("{:?}", req.version())))
        .insert_header(("x-scheme", info.scheme()))
        .insert_header(("x-host", info.host()))
        .insert_header(("x-has-peer", req.peer_addr().is_some().to_string()))
        .body("hello")
}

async fn echo(body: Bytes) -> Bytes {
    body
}

fn start_server(workers: usize) -> (SocketAddr, CertificateDer<'static>, ServerHandle) {
    let (config, cert) = tls_config();

    let srv = HttpServer::new(|| {
        App::new()
            .route("/", web::get().to(index))
            .route("/echo", web::post().to(echo))
            .route(
                "/alt-svc",
                web::get().to(|| async {
                    HttpResponse::Ok()
                        .insert_header(("alt-svc", "clear"))
                        .finish()
                }),
            )
    })
    .workers(workers)
    .disable_signals()
    .bind_rustls_0_23_with_http3("127.0.0.1:0", config)
    .unwrap();

    let addr = srv.addrs()[0];
    assert_eq!(srv.addrs_with_scheme(), [(addr, "https")]);

    let srv = srv.run();
    let handle = srv.handle();
    actix_rt::spawn(srv);

    (addr, cert, handle)
}

async fn http3_request(
    addr: SocketAddr,
    cert: CertificateDer<'static>,
    req: http_1::Request<Bytes>,
) -> http_1::Response<Bytes> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();

    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(tls)));
    let quic = endpoint.connect(addr, "localhost").unwrap().await.unwrap();

    let (mut driver, mut client) = h3::client::new(h3_quinn::Connection::new(quic))
        .await
        .unwrap();
    let driver = tokio::spawn(async move { driver.wait_idle().await });

    let (head, body) = req.into_parts();
    let mut stream = client
        .send_request(http_1::Request::from_parts(head, ()))
        .await
        .unwrap();
    stream.send_data(body).await.unwrap();
    stream.finish().await.unwrap();

    let (head, ()) = stream.recv_response().await.unwrap().into_parts();
    let mut body = BytesMut::new();
    while let Some(chunk) = stream.recv_data().await.unwrap() {
        body.extend_from_slice(chunk.chunk());
    }

    driver.abort();

    http_1::Response::from_parts(head, body.freeze())
}

#[tokio::test(flavor = "local")]
async fn serves_app_over_http3() {
    let (addr, cert, handle) = start_server(2);

    let req = http_1::Request::get("https://localhost/")
        .body(Bytes::new())
        .unwrap();
    let res = http3_request(addr, cert.clone(), req).await;

    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["x-version"], "HTTP/3.0");
    assert_eq!(res.headers()["x-scheme"], "https");
    assert_eq!(res.headers()["x-host"], "localhost");
    assert_eq!(res.headers()["x-has-peer"], "true");
    assert_eq!(res.body(), "hello");

    let req = http_1::Request::post("https://localhost/echo")
        .body(Bytes::from_static(b"ping"))
        .unwrap();
    let res = http3_request(addr, cert.clone(), req).await;
    assert_eq!(res.body(), "ping");

    let req = http_1::Request::get("https://localhost/missing")
        .body(Bytes::new())
        .unwrap();
    assert_eq!(http3_request(addr, cert, req).await.status(), 404);

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn advertises_http3_over_tcp() {
    use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};

    let (addr, _cert, handle) = start_server(1);

    let mut tls = SslConnector::builder(SslMethod::tls()).unwrap();
    tls.set_verify(SslVerifyMode::NONE);
    tls.set_alpn_protos(b"\x02h2\x08http/1.1").unwrap();
    let client = awc::Client::builder()
        .connector(awc::Connector::new().openssl(tls.build()))
        .finish();

    let res = client
        .get(format!("https://localhost:{}/", addr.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(res.version(), Version::HTTP_2);
    assert_eq!(
        res.headers().get("alt-svc").unwrap().to_str().unwrap(),
        format!("h3=\":{}\"; ma=86400", addr.port())
    );

    // A header set by the app has priority.
    let res = client
        .get(format!("https://localhost:{}/alt-svc", addr.port()))
        .send()
        .await
        .unwrap();
    let values = res.headers().get_all("alt-svc").collect::<Vec<_>>();
    assert_eq!(values, ["clear"]);

    handle.stop(false).await;
}

#[tokio::test(flavor = "local")]
async fn releases_udp_port_on_shutdown() {
    let (addr, cert, handle) = start_server(2);

    let req = http_1::Request::get("https://localhost/")
        .body(Bytes::new())
        .unwrap();
    http3_request(addr, cert, req).await;

    timeout(Duration::from_secs(10), handle.stop(true))
        .await
        .unwrap();

    timeout(Duration::from_secs(10), async {
        while std::net::UdpSocket::bind(addr).is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("UDP port was not released");
}

#[test]
fn bind_outside_of_runtime_is_an_error() {
    let (config, _cert) = tls_config();

    let res = HttpServer::new(App::new).bind_rustls_0_23_with_http3("127.0.0.1:0", config);

    assert!(res.is_err());
}
