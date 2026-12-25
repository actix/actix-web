#![cfg(feature = "openssl")]

extern crate tls_openssl as openssl;

use std::{
    convert::Infallible,
    future::ready,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use actix_http::{body::BodyStream, HttpService, Request, Response, StatusCode};
use actix_http_test::test_server;
use actix_service::{fn_service, map_config, ServiceFactoryExt};
use actix_web::{
    dev::AppConfig,
    http::{header, Version},
    web, App, HttpResponse,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt as _};
use openssl::{
    pkey::PKey,
    ssl::{SslAcceptor, SslConnector, SslMethod, SslVerifyMode},
    x509::X509,
};
use tokio::sync::oneshot;
use tokio_util::future::FutureExt as _;

fn tls_config() -> SslAcceptor {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let cert_file = cert.pem();
    let key_file = signing_key.serialize_pem();

    let cert = X509::from_pem(cert_file.as_bytes()).unwrap();
    let key = PKey::private_key_from_pem(key_file.as_bytes()).unwrap();

    let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
    builder.set_certificate(&cert).unwrap();
    builder.set_private_key(&key).unwrap();

    builder.set_alpn_select_callback(|_, protos| {
        const H2: &[u8] = b"\x02h2";
        if protos.windows(3).any(|window| window == H2) {
            Ok(b"h2")
        } else {
            Err(openssl::ssl::AlpnError::NOACK)
        }
    });
    builder.set_alpn_protos(b"\x02h2").unwrap();

    builder.build()
}

#[tokio::test(flavor = "local")]
async fn test_connection_reuse_h2() {
    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();

    let srv = test_server(move || {
        let num2 = num2.clone();
        fn_service(move |io| {
            num2.fetch_add(1, Ordering::Relaxed);
            ready(Ok(io))
        })
        .and_then(
            HttpService::build()
                .h2(map_config(
                    App::new().service(web::resource("/").route(web::to(HttpResponse::Ok))),
                    |_| AppConfig::default(),
                ))
                .openssl(tls_config())
                .map_err(|_| ()),
        )
    })
    .await;

    // disable ssl verification
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    let _ = builder
        .set_alpn_protos(b"\x02h2\x08http/1.1")
        .map_err(|e| log::error!("Can not set alpn protocol: {:?}", e));

    let client = awc::Client::builder()
        .connector(awc::Connector::new().openssl(builder.build()))
        .finish();

    // req 1
    let request = client.get(srv.surl("/")).send();
    let response = request.await.unwrap();
    assert!(response.status().is_success());

    // req 2
    let req = client.post(srv.surl("/"));
    let response = req.send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);

    // one connection
    assert_eq!(num.load(Ordering::Relaxed), 1);
}

// Regression test for https://github.com/actix/actix-web/issues/2305.
#[tokio::test(flavor = "local")]
async fn h2_streaming_body_does_not_send_transfer_encoding() {
    let has_transfer_encoding = Arc::new(AtomicBool::new(false));
    let has_transfer_encoding2 = Arc::clone(&has_transfer_encoding);

    let srv = test_server(move || {
        let has_transfer_encoding = Arc::clone(&has_transfer_encoding2);

        HttpService::build()
            .h2(move |req: Request| {
                let has_transfer_encoding = Arc::clone(&has_transfer_encoding);

                async move {
                    has_transfer_encoding.store(
                        req.head().headers.contains_key(header::TRANSFER_ENCODING),
                        Ordering::Relaxed,
                    );

                    Ok::<_, Infallible>(Response::ok())
                }
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    // disable ssl verification
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    let _ = builder
        .set_alpn_protos(b"\x02h2\x08http/1.1")
        .map_err(|e| log::error!("Can not set alpn protocol: {:?}", e));

    let client = awc::Client::builder()
        .connector(awc::Connector::new().openssl(builder.build()))
        .finish();

    let response = client
        .post(srv.surl("/"))
        .version(Version::HTTP_2)
        .send_stream(stream::once(async {
            Ok::<_, Infallible>(bytes::Bytes::from_static(b"hello"))
        }))
        .await
        .unwrap();

    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);
    assert!(!has_transfer_encoding.load(Ordering::Relaxed));
}

/// Returns a client that negotiates HTTP/2 and accepts the self-signed test certificate.
fn h2_client() -> awc::Client {
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder.set_alpn_protos(b"\x02h2").unwrap();

    awc::Client::builder()
        .connector(awc::Connector::new().openssl(builder.build()))
        // the tests set their own, shorter deadlines
        .timeout(Duration::from_secs(60))
        .finish()
}

/// Starts an HTTP/2 server that streams each request body back to the client.
async fn h2_echo_server() -> actix_http_test::TestServer {
    test_server(|| {
        HttpService::build()
            .h2(|mut req: Request| async move {
                Ok::<_, Infallible>(Response::ok().set_body(BodyStream::new(req.take_payload())))
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await
}

#[tokio::test(flavor = "local")]
async fn h2_rejection_during_upload_is_returned() {
    let srv = test_server(|| {
        HttpService::build()
            .h2(|_req: Request| async {
                Ok::<_, Infallible>(Response::new(StatusCode::PAYLOAD_TOO_LARGE))
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    // larger than the server's stream window, so the upload cannot finish before the response
    let res = h2_client()
        .post(srv.surl("/"))
        .send_body(vec![0; 4 * 1024 * 1024])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client did not return")
        .unwrap();

    assert_eq!(res.version(), Version::HTTP_2);
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test(flavor = "local")]
async fn h2_upload_can_wait_for_the_response() {
    let srv = h2_echo_server().await;

    let (tx, rx) = oneshot::channel::<()>();
    let body = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"one")) }).chain(
        stream::once(async move {
            rx.await.unwrap();
            Ok(Bytes::from_static(b"two"))
        }),
    );

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_stream(Box::pin(body))
        .timeout(Duration::from_secs(15))
        .await
        .expect("response head was not read during the upload")
        .unwrap();
    assert_eq!(res.version(), Version::HTTP_2);

    tx.send(()).unwrap();

    let body = res
        .body()
        .timeout(Duration::from_secs(15))
        .await
        .expect("upload stopped after the response head")
        .unwrap();
    assert_eq!(body, "onetwo");
}

#[tokio::test(flavor = "local")]
async fn h2_large_body_can_be_echoed() {
    const LEN: usize = 4 * 1024 * 1024;

    let srv = h2_echo_server().await;

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_body(vec![b'a'; LEN])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client and server blocked on flow control")
        .unwrap();

    let body = res
        .body()
        .limit(LEN)
        .timeout(Duration::from_secs(15))
        .await
        .expect("response body stalled")
        .unwrap();
    assert_eq!(body.len(), LEN);
}

#[tokio::test(flavor = "local")]
async fn h2_rejection_body_during_upload_is_returned() {
    let srv = test_server(|| {
        HttpService::build()
            .h2(|_req: Request| async {
                Ok::<_, Infallible>(
                    Response::new(StatusCode::PAYLOAD_TOO_LARGE).set_body("too large"),
                )
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_body(vec![0; 4 * 1024 * 1024])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client did not return")
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let body = res
        .body()
        .timeout(Duration::from_secs(15))
        .await
        .expect("response body stalled")
        .unwrap();
    assert_eq!(body, "too large");
}

#[tokio::test(flavor = "local")]
async fn h2_complete_response_does_not_cut_the_upload_short() {
    const LEN: usize = 4 * 1024 * 1024;

    let received = Arc::new(AtomicUsize::new(0));
    let received2 = Arc::clone(&received);

    let srv = test_server(move || {
        let received = Arc::clone(&received2);

        HttpService::build()
            .h2(move |mut req: Request| {
                let received = Arc::clone(&received);
                let mut payload = req.take_payload();

                // answer first and read the body afterwards
                actix_rt::spawn(async move {
                    while let Some(Ok(chunk)) = payload.next().await {
                        received.fetch_add(chunk.len(), Ordering::Relaxed);
                    }
                });

                async { Ok::<_, Infallible>(Response::new(StatusCode::ACCEPTED)) }
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let res = h2_client()
        .post(srv.surl("/"))
        .send_body(vec![0; LEN])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client did not return")
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    drop(res);

    async {
        while received.load(Ordering::Relaxed) < LEN {
            actix_rt::time::sleep(Duration::from_millis(10)).await;
        }
    }
    .timeout(Duration::from_secs(15))
    .await
    .expect("server did not receive the whole body");
}

#[tokio::test(flavor = "local")]
async fn h2_failed_request_body_ends_the_exchange() {
    let srv = h2_echo_server().await;

    // fails after the response head
    let (tx, rx) = oneshot::channel::<()>();
    let body =
        stream::once(async { Ok(Bytes::from_static(b"one")) }).chain(stream::once(async move {
            rx.await.unwrap();
            Err(std::io::Error::other("body failed"))
        }));

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_stream(Box::pin(body))
        .timeout(Duration::from_secs(15))
        .await
        .expect("response head was not read during the upload")
        .unwrap();

    tx.send(()).unwrap();

    res.body()
        .timeout(Duration::from_secs(15))
        .await
        .expect("server was not told that the upload failed")
        .unwrap_err();
}

#[tokio::test(flavor = "local")]
async fn h2_idle_upload_ends_when_the_server_resets_the_stream() {
    // responds without reading the body, which resets the stream
    let srv = test_server(|| {
        HttpService::build()
            .h2(|_req: Request| async { Ok::<_, Infallible>(Response::ok()) })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let body = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"one")) })
        .chain(stream::pending());

    let res = h2_client()
        .post(srv.surl("/"))
        .send_stream(Box::pin(body))
        .timeout(Duration::from_secs(15))
        .await
        .expect("client kept waiting for the request body")
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);
}

#[tokio::test(flavor = "local")]
async fn h2_request_body_error_after_the_response_body_is_returned() {
    let srv = test_server(|| {
        HttpService::build()
            .h2(|mut req: Request| {
                let mut payload = req.take_payload();

                // keep reading the request after the response is complete
                actix_rt::spawn(async move { while let Some(Ok(_)) = payload.next().await {} });

                async { Ok::<_, Infallible>(Response::ok().set_body("done")) }
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let (tx, rx) = oneshot::channel::<()>();
    let body =
        stream::once(async { Ok(Bytes::from_static(b"one")) }).chain(stream::once(async move {
            rx.await.unwrap();
            Err(std::io::Error::other("body failed"))
        }));

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_stream(Box::pin(body))
        .timeout(Duration::from_secs(15))
        .await
        .expect("response head was not read during the upload")
        .unwrap();

    assert_eq!(res.next().await.unwrap().unwrap(), "done");
    tx.send(()).unwrap();

    // the response can end with an empty chunk
    let err = async {
        loop {
            match res.next().await.expect("request body error was lost") {
                Ok(chunk) => assert!(chunk.is_empty()),
                Err(err) => break err,
            }
        }
    }
    .timeout(Duration::from_secs(15))
    .await
    .expect("response body stalled");

    assert!(err.to_string().contains("body failed"), "{err}");
    assert!(res.next().await.is_none());
}

#[tokio::test(flavor = "local")]
async fn h2_no_content_during_upload_has_an_empty_body() {
    // responds without reading the body, which resets the stream
    let srv = test_server(|| {
        HttpService::build()
            .h2(|_req: Request| async {
                Ok::<_, Infallible>(Response::new(StatusCode::NO_CONTENT))
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let mut res = h2_client()
        .post(srv.surl("/"))
        .send_body(vec![0; 4 * 1024 * 1024])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client did not return")
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    let body = res
        .body()
        .timeout(Duration::from_secs(15))
        .await
        .expect("response body stalled")
        .unwrap();
    assert!(body.is_empty());
}

#[tokio::test(flavor = "local")]
async fn h2_unread_response_does_not_block_other_uploads() {
    const LEN: usize = 1024 * 1024;

    // reads each request body and answers every chunk with one byte
    let srv = test_server(|| {
        HttpService::build()
            // one upload can use the whole connection window
            .h2_initial_window_size(65_535)
            .h2_initial_connection_window_size(65_535)
            .h2(|mut req: Request| async move {
                let acks = req
                    .take_payload()
                    .map(|chunk| chunk.map(|_| Bytes::from_static(b"x")));
                Ok::<_, Infallible>(Response::ok().set_body(BodyStream::new(acks)))
            })
            .openssl(tls_config())
            .map_err(|_| ())
    })
    .await;

    let client = h2_client();
    let mut held = client
        .post(srv.surl("/"))
        .send_body(vec![0; LEN])
        .timeout(Duration::from_secs(15))
        .await
        .expect("client did not return")
        .unwrap();

    // hold the response before it is read, then twice after reading resumed the upload
    for reads in 0..3 {
        async {
            let mut res = client
                .post(srv.surl("/"))
                .send_body(vec![0; LEN])
                .await
                .unwrap();
            res.body().await.unwrap();
        }
        .timeout(Duration::from_secs(5))
        .await
        .unwrap_or_else(|_| panic!("upload stalled after {reads} reads"));

        // the upload advances only once no response chunk is ready
        while futures_util::poll!(held.next()).is_ready() {}
        held.next().await.unwrap().unwrap();
    }

    held.body()
        .timeout(Duration::from_secs(15))
        .await
        .expect("held upload did not resume")
        .unwrap();
}
