use std::time::Duration;

use actix_http::StatusCode;
use actix_rt::net::{TcpListener, TcpStream};
use awc::Client;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::future::FutureExt as _;

async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    (listener, url)
}

async fn read_until(socket: &mut TcpStream, end: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();

    while !buf.ends_with(end) {
        assert_ne!(socket.read_buf(&mut buf).await.unwrap(), 0);
    }

    buf
}

#[tokio::test(flavor = "local")]
async fn informational_responses_do_not_replace_the_final_response() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\n\r\n").await;

        socket
            .write_all(
                b"HTTP/1.1 103 Early Hints\r\nLink: </one>\r\n\r\n\
                  HTTP/1.1 103 Early Hints\r\nLink: </two>\r\n\r\n\
                  HTTP/1.1 123 Other\r\nFoo: bar\r\n\r\n\
                  HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nHello",
            )
            .await
            .unwrap();
    });

    let mut res = Client::default().get(url).send().await.unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    assert!(!res.headers().contains_key("link"));
    assert!(!res.headers().contains_key("foo"));

    assert_eq!(res.body().await.unwrap(), "Hello");

    server.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn early_hints_before_and_after_continue() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\n\r\n").await;

        socket
            .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\n")
            .await
            .unwrap();

        assert!(socket
            .read_u8()
            .timeout(Duration::from_millis(50))
            .await
            .is_err());

        socket
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
            .await
            .unwrap();

        assert_eq!(socket.read_u8().await.unwrap(), b'x');

        socket
            .write_all(b"HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    });

    let res = Client::default()
        .post(url)
        .insert_header(("expect", "100-continue"))
        .send_body("x")
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    server.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn final_response_before_continue_stops_upload() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\n\r\n").await;

        socket
            .write_all(
                b"HTTP/1.1 103 Early Hints\r\n\r\n\
                  HTTP/1.1 417 Expectation Failed\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno",
            )
            .await
            .unwrap();

        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    });

    let mut res = Client::default()
        .post(url)
        .insert_header(("expect", "100-continue"))
        .send_body("x")
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::EXPECTATION_FAILED);
    assert_eq!(res.body().await.unwrap(), "no");

    server
        .timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "local")]
async fn continue_wait_is_bounded() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\n\r\n").await;

        assert_eq!(socket.read_u8().await.unwrap(), b'x');

        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
    });

    let res = Client::default()
        .post(url)
        .insert_header(("expect", "100-continue"))
        .timeout(Duration::from_secs(3))
        .send_body("x")
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    server.await.unwrap();
}
