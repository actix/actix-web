use std::{convert::Infallible, time::Duration};

use actix_http::StatusCode;
use actix_rt::net::{TcpListener, TcpStream};
use awc::Client;
use bytes::Bytes;
use futures_util::{stream, StreamExt as _};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::oneshot,
};
use tokio_util::future::FutureExt as _;

/// Binds a loopback listener and returns the URL for its assigned port.
async fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());

    (listener, url)
}

/// Reads one stage of a test exchange, including the bytes in `end`.
///
/// The sender must pause after `end`. This helper checks the suffix of each accumulated read, so
/// bytes from the next stage in the same read would hide the expected boundary.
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

#[tokio::test(flavor = "local")]
async fn headers_are_sent_before_the_first_chunk_is_ready() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\n\r\n").await;

        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();

        // There is no response payload, but the request is still incomplete.
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
    });

    let client = Client::default();

    let res = client
        .post(url)
        .timeout(Duration::from_secs(2))
        .send_stream(stream::pending::<Result<Bytes, Infallible>>())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    server
        .timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "local")]
async fn no_reuse_after_early_response() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();

        read_until(&mut first, b"\r\nx\r\n").await;

        first
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nfoo")
            .await
            .unwrap();

        // Keep the first socket open. The next request must use a new connection.
        let (mut second, _) = listener.accept().await.unwrap();

        read_until(&mut second, b"\r\n\r\n").await;

        second
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nbar")
            .await
            .unwrap();
    });

    let client = Client::builder().timeout(Duration::from_secs(2)).finish();

    let body =
        stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"x"))]).chain(stream::pending());

    let mut res = client.post(&url).send_stream(body).await.unwrap();
    assert_eq!(res.body().await.unwrap(), "foo");

    let mut res = client.get(&url).send().await.unwrap();
    assert_eq!(res.body().await.unwrap(), "bar");

    server.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn upload_can_continue_while_reading_the_response() {
    check_concurrent_upload(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\na").await;
}

#[tokio::test(flavor = "local")]
async fn upload_can_continue_with_connection_close() {
    check_concurrent_upload(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\na")
        .await;
}

/// Sends the second request chunk only after the client reads the first response byte.
async fn check_concurrent_upload(response: &'static [u8]) {
    let (listener, url) = listen().await;
    let (tx, rx) = oneshot::channel();

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\nx\r\n").await;

        socket.write_all(response).await.unwrap();

        assert_eq!(
            read_until(&mut socket, b"0\r\n\r\n").await,
            b"1\r\ny\r\n0\r\n\r\n"
        );

        socket.write_all(b"b").await.unwrap();
    });

    let body = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"x"))])
        .chain(stream::once(async move { Ok(rx.await.unwrap()) }));

    let mut res = Client::default()
        .post(url)
        .timeout(Duration::from_secs(2))
        .send_stream(body)
        .await
        .unwrap();
    assert_eq!(res.next().await.unwrap().unwrap(), "a");

    tx.send(Bytes::from_static(b"y")).unwrap();

    let rest = res
        .body()
        .timeout(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rest, "b");

    server.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn rejection_with_connection_close_stops_upload() {
    let (listener, url) = listen().await;
    let (tx, rx) = oneshot::channel();

    let server = actix_rt::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();

        read_until(&mut socket, b"\r\nx\r\n").await;

        socket
            .write_all(b"HTTP/1.1 413 Content Too Large\r\nConnection: close\r\nContent-Length: 2\r\n\r\nno")
            .await
            .unwrap();
    });

    let body = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"x"))])
        .chain(stream::once(async move { Ok(rx.await.unwrap()) }));

    let mut res = Client::default().post(url).send_stream(body).await.unwrap();

    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(tx.is_closed());
    assert_eq!(res.body().await.unwrap(), "no");

    server.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn drained_close_delimited_body_frees_the_connection_limit() {
    let (listener, url) = listen().await;

    let server = actix_rt::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_until(&mut socket, b"\r\n\r\n").await;

            // no length: closing the socket ends the body
            socket
                .write_all(b"HTTP/1.1 200 OK\r\n\r\nhello")
                .await
                .unwrap();
        }
    });

    let client = Client::builder()
        .connector(awc::Connector::new().limit(1))
        .finish();

    let mut res = client.get(url.as_str()).send().await.unwrap();
    let mut body = Vec::new();
    while let Some(chunk) = res.next().await {
        body.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(body, b"hello");

    // `res` is still alive, and the second request needs the only connection slot
    let res2 = client
        .get(url.as_str())
        .send()
        .timeout(Duration::from_secs(2))
        .await
        .expect("second request waited for the drained response to be dropped")
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);

    drop(res);
    server.await.unwrap();
}
