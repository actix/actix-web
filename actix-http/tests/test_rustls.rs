#![cfg(feature = "rustls-0_23")]

extern crate tls_openssl as openssl;
extern crate tls_rustls_023 as rustls;

use std::{
    convert::Infallible,
    future::ready,
    io::{self, Write},
    net::{SocketAddr, TcpStream as StdTcpStream},
    pin::pin,
    sync::Arc,
    task::Poll,
    time::Duration,
};

use actix_http::{
    body::{BodyStream, BoxBody, SizedStream},
    error::PayloadError,
    header::{self, HeaderName, HeaderValue},
    Error, HttpService, Method, Request, Response, StatusCode, TlsAcceptorConfig, Version,
};
use actix_http_test::test_server;
use actix_rt::net::TcpStream as RtTcpStream;
use actix_service::{fn_factory_with_config, fn_service};
use actix_tls::{accept::rustls_0_23::TlsStream, connect::rustls_0_23::webpki_roots_cert_store};
use actix_utils::future::poll_fn;
use awc::{Client, Connector};
use bytes::{Bytes, BytesMut};
use derive_more::{Display, Error};
use futures_core::{ready, Stream};
use futures_util::stream::once;
use rustls::{pki_types::ServerName, ServerConfig as RustlsServerConfig};
use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

async fn load_body<S>(stream: S) -> Result<BytesMut, PayloadError>
where
    S: Stream<Item = Result<Bytes, PayloadError>>,
{
    let mut buf = BytesMut::new();

    let mut stream = pin!(stream);

    poll_fn(|cx| loop {
        let body = stream.as_mut();

        match ready!(body.poll_next(cx)) {
            Some(Ok(bytes)) => buf.extend_from_slice(&bytes),
            None => return Poll::Ready(Ok(())),
            Some(Err(err)) => return Poll::Ready(Err(err)),
        }
    })
    .await?;

    Ok(buf)
}

fn tls_config_with_alpn(protocols: &[&[u8]]) -> RustlsServerConfig {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let cert_chain = vec![cert.der().clone()];
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

    let mut config = RustlsServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key_der)
        .unwrap();

    config.alpn_protocols = protocols.iter().map(|proto| proto.to_vec()).collect();

    config
}

fn tls_config() -> RustlsServerConfig {
    tls_config_with_alpn(&[HTTP1_1_ALPN_PROTOCOL, H2_ALPN_PROTOCOL])
}

fn tls_config_h1() -> RustlsServerConfig {
    tls_config_with_alpn(&[HTTP1_1_ALPN_PROTOCOL])
}

fn tls_config_h2() -> RustlsServerConfig {
    tls_config_with_alpn(&[H2_ALPN_PROTOCOL])
}

fn h1_client() -> Client {
    use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};

    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder.set_alpn_protos(b"\x08http/1.1").unwrap();

    let connector = Connector::new()
        .conn_lifetime(Duration::from_secs(0))
        .timeout(Duration::from_millis(30_000))
        .openssl(builder.build());

    Client::builder().connector(connector).finish()
}

pub fn get_negotiated_alpn_protocol(
    addr: SocketAddr,
    client_alpn_protocol: &[u8],
) -> Option<Vec<u8>> {
    let mut config = rustls::ClientConfig::builder()
        .with_root_certificates(webpki_roots_cert_store())
        .with_no_client_auth();

    config.alpn_protocols.push(client_alpn_protocol.to_vec());

    let mut sess =
        rustls::ClientConnection::new(Arc::new(config), ServerName::try_from("localhost").unwrap())
            .unwrap();

    let mut sock = StdTcpStream::connect(addr).unwrap();
    let mut stream = rustls::Stream::new(&mut sess, &mut sock);

    // The handshake will fails because the client will not be able to verify the server
    // certificate, but it doesn't matter here as we are just interested in the negotiated ALPN
    // protocol
    let _ = stream.flush();

    sess.alpn_protocol().map(|proto| proto.to_vec())
}

#[tokio::test(flavor = "local")]
async fn h1() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Error>(Response::ok())))
            .rustls_0_23(tls_config_h1())
    })
    .await;

    let response = h1_client().get(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| ready(Ok::<_, Error>(Response::ok())))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h1_1() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .h1(|req: Request| {
                assert!(req.peer_addr().is_some());
                assert_eq!(req.version(), Version::HTTP_11);
                ready(Ok::<_, Error>(Response::ok()))
            })
            .rustls_0_23(tls_config_h1())
    })
    .await;

    let response = h1_client().get(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_1() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .finish(|req: Request| {
                assert!(req.peer_addr().is_some());
                assert_eq!(req.version(), Version::HTTP_2);
                ready(Ok::<_, Error>(Response::ok()))
            })
            .rustls_0_23_with_config(
                tls_config_h2(),
                TlsAcceptorConfig::default().handshake_timeout(Duration::from_secs(5)),
            )
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_squery() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|req: Request| {
                assert_eq!(req.method().as_str(), "QUERY");
                assert_eq!(req.version(), Version::HTTP_2);
                ready(Ok::<_, Error>(Response::ok()))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.squery("/").send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_tcp_nodelay_override_true() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .tcp_nodelay(true)
            .on_connect_ext(|io: &TlsStream<RtTcpStream>, data| {
                data.insert(io.get_ref().0.nodelay().unwrap());
            })
            .h2(|req: Request| {
                assert_eq!(req.conn_data::<bool>(), Some(&true));
                ready(Ok::<_, Error>(Response::ok()))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_tcp_nodelay_override_false() -> io::Result<()> {
    let mut srv = test_server(move || {
        HttpService::build()
            .tcp_nodelay(false)
            .on_connect_ext(|io: &TlsStream<RtTcpStream>, data| {
                data.insert(io.get_ref().0.nodelay().unwrap());
            })
            .h2(|req: Request| {
                assert_eq!(req.conn_data::<bool>(), Some(&false));
                ready(Ok::<_, Error>(Response::ok()))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_body1() -> io::Result<()> {
    let data = "HELLOWORLD".to_owned().repeat(64 * 1024);
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|mut req: Request<_>| async move {
                let body = load_body(req.take_payload()).await?;
                Ok::<_, Error>(Response::ok().set_body(body))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send_body(data.clone()).await.unwrap();
    assert!(response.status().is_success());

    let body = srv.load_body(response).await.unwrap();
    assert_eq!(&body, data.as_bytes());
    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn h2_content_length() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|req: Request| {
                let indx: usize = req.uri().path()[1..].parse().unwrap();
                let statuses = [
                    StatusCode::CONTINUE,
                    StatusCode::NO_CONTENT,
                    StatusCode::OK,
                    StatusCode::NOT_FOUND,
                ];
                ready(Ok::<_, Infallible>(Response::new(statuses[indx])))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let header = HeaderName::from_static("content-length");
    let value = HeaderValue::from_static("0");

    {
        #[allow(clippy::single_element_loop)]
        for &i in &[0] {
            let req = srv
                .request(Method::HEAD, srv.surl(&format!("/{}", i)))
                .send();
            actix_rt::time::timeout(Duration::from_secs(15), req)
                .await
                .expect("Request future stalled on recv 1xx frame")
                .expect_err("should timeout on recv 1xx frame");
            // assert_eq!(response.headers().get(&header), None);

            let req = srv
                .request(Method::GET, srv.surl(&format!("/{}", i)))
                .send();
            actix_rt::time::timeout(Duration::from_secs(15), req)
                .await
                .expect("Request future stalled on recv 1xx frame")
                .expect_err("should timeout on recv 1xx frame");
            // assert_eq!(response.headers().get(&header), None);
        }

        #[allow(clippy::single_element_loop)]
        for &i in &[1] {
            let req = srv
                .request(Method::GET, srv.surl(&format!("/{}", i)))
                .send();
            let response = req.await.unwrap();
            assert_eq!(response.headers().get(&header), None);
        }

        for &i in &[2, 3] {
            let req = srv
                .request(Method::GET, srv.surl(&format!("/{}", i)))
                .send();
            let response = req.await.unwrap();
            assert_eq!(response.headers().get(&header), Some(&value));
        }
    }

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_headers() {
    let data = STR.repeat(10);
    let data2 = data.clone();

    let mut srv = test_server(move || {
        let data = data.clone();
        HttpService::build()
            .h2(move |_| {
                let mut config = Response::build(StatusCode::OK);
                config.insert_header((header::CONNECTION, "close"));

                for idx in 0..90 {
                    config.insert_header((
                    format!("X-TEST-{}", idx).as_str(),
                    "TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST \
                        TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST TEST ",
                ));
                }
                ready(Ok::<_, Infallible>(config.body(data.clone())))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert!(!response.headers().contains_key(header::CONNECTION));

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from(data2));
    srv.stop().await;
}

const STR: &str = "Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World";

#[tokio::test(flavor = "local")]
async fn h2_body2() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_head_empty() {
    let mut srv = test_server(move || {
        HttpService::build()
            .finish(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.shead("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);

    {
        let len = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .unwrap();
        assert_eq!(format!("{}", STR.len()), len.to_str().unwrap());
    }

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert!(bytes.is_empty());
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_head_binary() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.shead("/").send().await.unwrap();
    assert!(response.status().is_success());

    {
        let len = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .unwrap();
        assert_eq!(format!("{}", STR.len()), len.to_str().unwrap());
    }

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert!(bytes.is_empty());
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_head_binary2() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.shead("/").send().await.unwrap();
    assert!(response.status().is_success());

    {
        let len = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .unwrap();
        assert_eq!(format!("{}", STR.len()), len.to_str().unwrap());
    }

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_body_length() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| {
                let body = once(ready(Ok::<_, Infallible>(Bytes::from_static(STR.as_ref()))));
                ready(Ok::<_, Infallible>(
                    Response::ok().set_body(SizedStream::new(STR.len() as u64, body)),
                ))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_body_chunked_explicit() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| {
                let body = once(ready(Ok::<_, Error>(Bytes::from_static(STR.as_ref()))));
                ready(Ok::<_, Infallible>(
                    Response::build(StatusCode::OK)
                        .insert_header((header::TRANSFER_ENCODING, "chunked"))
                        .body(BodyStream::new(body)),
                ))
            })
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert!(!response.headers().contains_key(header::TRANSFER_ENCODING));

    // read response
    let bytes = srv.load_body(response).await.unwrap();

    // decode
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_response_http_error_handling() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(fn_factory_with_config(|_: ()| {
                ready(Ok::<_, Infallible>(fn_service(|_| {
                    let broken_header = Bytes::from_static(b"\0\0\0");
                    ready(Ok::<_, Infallible>(
                        Response::build(StatusCode::OK)
                            .insert_header((http::header::CONTENT_TYPE, broken_header))
                            .body(STR),
                    ))
                })))
            }))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::INTERNAL_SERVER_ERROR);

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(
        bytes,
        Bytes::from_static(b"Error processing HTTP: failed to parse header value")
    );
    srv.stop().await;
}

#[derive(Debug, Display, Error)]
#[display("error")]
struct BadRequest;

impl From<BadRequest> for Response<BoxBody> {
    fn from(_: BadRequest) -> Self {
        Response::bad_request().set_body(BoxBody::new("error"))
    }
}

#[tokio::test(flavor = "local")]
async fn h2_service_error() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h2(|_| ready(Err::<Response<BoxBody>, _>(BadRequest)))
            .rustls_0_23(tls_config_h2())
    })
    .await;

    let response = srv.sget("/").send().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(b"error"));
    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_service_error() {
    let mut srv = test_server(move || {
        HttpService::build()
            .h1(|_| ready(Err::<Response<BoxBody>, _>(BadRequest)))
            .rustls_0_23(tls_config_h1())
    })
    .await;

    let response = h1_client().get(srv.surl("/")).send().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(b"error"));
    srv.stop().await;
}

const H2_ALPN_PROTOCOL: &[u8] = b"h2";
const HTTP1_1_ALPN_PROTOCOL: &[u8] = b"http/1.1";
const CUSTOM_ALPN_PROTOCOL: &[u8] = b"custom";

#[tokio::test(flavor = "local")]
async fn alpn_h1() -> io::Result<()> {
    let mut srv = test_server(move || {
        let mut config = tls_config_h1();
        config.alpn_protocols.push(CUSTOM_ALPN_PROTOCOL.to_vec());
        HttpService::build()
            .h1(|_| ready(Ok::<_, Error>(Response::ok())))
            .rustls_0_23(config)
    })
    .await;

    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), CUSTOM_ALPN_PROTOCOL),
        Some(CUSTOM_ALPN_PROTOCOL.to_vec())
    );

    let response = h1_client().get(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn alpn_h2() -> io::Result<()> {
    let mut srv = test_server(move || {
        let mut config = tls_config_h2();
        config.alpn_protocols.push(CUSTOM_ALPN_PROTOCOL.to_vec());
        HttpService::build()
            .h2(|_| ready(Ok::<_, Error>(Response::ok())))
            .rustls_0_23(config)
    })
    .await;

    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), H2_ALPN_PROTOCOL),
        Some(H2_ALPN_PROTOCOL.to_vec())
    );
    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), CUSTOM_ALPN_PROTOCOL),
        Some(CUSTOM_ALPN_PROTOCOL.to_vec())
    );

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
    Ok(())
}

#[tokio::test(flavor = "local")]
async fn alpn_h2_1() -> io::Result<()> {
    let mut srv = test_server(move || {
        let mut config = tls_config();
        config.alpn_protocols.push(CUSTOM_ALPN_PROTOCOL.to_vec());
        HttpService::build()
            .finish(|_| ready(Ok::<_, Error>(Response::ok())))
            .rustls_0_23(config)
    })
    .await;

    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), H2_ALPN_PROTOCOL),
        Some(H2_ALPN_PROTOCOL.to_vec())
    );
    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), HTTP1_1_ALPN_PROTOCOL),
        Some(HTTP1_1_ALPN_PROTOCOL.to_vec())
    );
    assert_eq!(
        get_negotiated_alpn_protocol(srv.addr(), CUSTOM_ALPN_PROTOCOL),
        Some(CUSTOM_ALPN_PROTOCOL.to_vec())
    );

    let response = srv.sget("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
    Ok(())
}
