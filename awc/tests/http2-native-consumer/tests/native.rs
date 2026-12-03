use std::{error::Error as _, net::TcpListener, time::Duration};

use actix_web::{rt::time::timeout, web, App, HttpResponse, HttpServer};
use awc::{
    error::{Http2Error, PayloadError, SendRequestError},
    http::Version,
    Client,
};
use bytes::Bytes;

#[test]
fn lockfile_excludes_legacy_h2() {
    let lockfile =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock")).unwrap();
    let versions: Vec<_> = lockfile
        .split("[[package]]")
        .filter(|package| package.lines().any(|line| line == "name = \"h2\""))
        .map(|package| {
            package
                .lines()
                .find(|line| line.starts_with("version = "))
                .unwrap()
        })
        .collect();

    assert_eq!(versions.len(), 1, "expected one h2 version: {versions:?}");
    assert!(versions[0].starts_with("version = \"0.4."));
}

fn assert_remote_reset(err: &Http2Error, reason: u32) {
    assert_eq!(err.reason_code(), Some(reason));
    assert!(err.is_reset());
    assert!(err.is_remote());
    assert!(!err.is_library());
    assert!(!err.is_go_away());
    assert!(err.as_io_error().is_none());
    assert!(err.source().is_none());
    assert!(!(err as &dyn std::error::Error).is::<h2::Error>());
}

#[actix_rt::test]
async fn native_client_http2_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = HttpServer::new(|| {
        App::new().route(
            "/echo",
            web::post().to(|body: Bytes| async move { HttpResponse::Created().body(body) }),
        )
    })
    .workers(1)
    .disable_signals()
    .listen_auto_h2c(listener)
    .unwrap()
    .run();
    let handle = server.handle();
    let server_task = actix_web::rt::spawn(server);

    let client = Client::new();
    let mut response = timeout(
        Duration::from_secs(5),
        client
            .post(format!("https://{addr}/echo"))
            .send_body("native client"),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.status(), awc::http::StatusCode::CREATED);
    assert_eq!(response.body().await.unwrap(), "native client");

    handle.stop(false).await;
    server_task.await.unwrap().unwrap();
}

async fn raw_server<F, Fut>(handler: F) -> std::net::SocketAddr
where
    F: FnOnce(h2::server::SendResponse<Bytes>) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    actix_rt::spawn(async move {
        let (io, _) = listener.accept().await.unwrap();
        let mut connection = h2::server::handshake(io).await.unwrap();
        let (_request, respond) = connection.accept().await.unwrap().unwrap();
        actix_rt::spawn(handler(respond));
        while connection.accept().await.is_some() {}
    });

    addr
}

#[actix_rt::test]
async fn native_reset_before_response_uses_opaque_actix_error() {
    let addr = raw_server(|mut respond| async move {
        respond.send_reset(h2::Reason::REFUSED_STREAM);
    })
    .await;

    let err = timeout(
        Duration::from_secs(5),
        Client::new().get(format!("https://{addr}/")).send(),
    )
    .await
    .unwrap()
    .unwrap_err();

    let SendRequestError::Http2(err) = err else {
        panic!("expected the native HTTP/2 error variant: {err:?}");
    };
    assert_remote_reset(&err, 7);
}

#[actix_rt::test]
async fn native_reset_during_body_uses_opaque_actix_error() {
    let addr = raw_server(|mut respond| async move {
        let response = http::Response::builder().status(200).body(()).unwrap();
        let mut stream = respond.send_response(response, false).unwrap();
        stream
            .send_data(Bytes::from_static(b"partial"), false)
            .unwrap();
        actix_rt::time::sleep(Duration::from_millis(100)).await;
        stream.send_reset(h2::Reason::CANCEL);
    })
    .await;

    let mut response = timeout(
        Duration::from_secs(5),
        Client::new().get(format!("https://{addr}/")).send(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.version(), Version::HTTP_2);

    let err = timeout(Duration::from_secs(5), response.body())
        .await
        .unwrap()
        .unwrap_err();

    let PayloadError::Http2(err) = err else {
        panic!("expected the native HTTP/2 payload error variant: {err:?}");
    };
    assert_remote_reset(&err, 8);
}
