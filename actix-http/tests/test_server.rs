use std::{
    convert::Infallible,
    future::ready,
    io::{Read, Write},
    net,
    pin::pin,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use actix_http::{
    body::{self, BodyStream, BoxBody, SizedStream},
    header, Error, HttpService, KeepAlive, Request, Response, StatusCode, Version,
};
use actix_http_test::test_server;
use actix_rt::{net::TcpStream, time::sleep};
use actix_service::fn_service;
use bytes::Bytes;
use derive_more::{Display, Error};
use futures_util::{stream::once, FutureExt as _, StreamExt as _};
use rand::RngExt as _;
use regex::Regex;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::Notify,
    time::interval,
};
use tokio_util::future::FutureExt as _;

#[tokio::test(flavor = "local")]
async fn h1_basic() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(KeepAlive::Disabled)
            .client_request_timeout(Duration::from_secs(1))
            .client_disconnect_timeout(Duration::from_secs(1))
            .h1(|req: Request| {
                assert!(req.peer_addr().is_some());
                ready(Ok::<_, Infallible>(Response::ok()))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_2() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(KeepAlive::Disabled)
            .client_request_timeout(Duration::from_secs(1))
            .client_disconnect_timeout(Duration::from_secs(1))
            .finish(|req: Request| {
                assert!(req.peer_addr().is_some());
                assert_eq!(req.version(), http::Version::HTTP_11);
                ready(Ok::<_, Infallible>(Response::ok()))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_query() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|req: Request| {
                assert_eq!(req.method().as_str(), "QUERY");
                ready(Ok::<_, Infallible>(Response::ok()))
            })
            .tcp()
    })
    .await;

    let response = srv.query("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
}

#[derive(Debug, Display, Error)]
#[display("expect failed")]
struct ExpectFailed;

impl From<ExpectFailed> for Response<BoxBody> {
    fn from(_: ExpectFailed) -> Self {
        Response::new(StatusCode::EXPECTATION_FAILED)
    }
}

#[tokio::test(flavor = "local")]
async fn expect_continue() {
    let mut srv = test_server(|| {
        HttpService::build()
            .expect(fn_service(|req: Request| {
                if req.head().uri.query() == Some("yes=") {
                    ready(Ok(req))
                } else {
                    ready(Err(ExpectFailed))
                }
            }))
            .finish(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ =
        stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nexpect: 100-continue\r\n\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(data.starts_with("HTTP/1.1 417 Expectation Failed\r\ncontent-length"));

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream
        .write_all(b"GET /test?yes= HTTP/1.1\r\nHost: localhost\r\nexpect: 100-continue\r\n\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(data.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn expect_continue_h1() {
    let mut srv = test_server(|| {
        HttpService::build()
            .expect(fn_service(|req: Request| {
                sleep(Duration::from_millis(20)).then(move |_| {
                    if req.head().uri.query() == Some("yes=") {
                        ready(Ok(req))
                    } else {
                        ready(Err(ExpectFailed))
                    }
                })
            }))
            .h1(fn_service(|_| ready(Ok::<_, Infallible>(Response::ok()))))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ =
        stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nexpect: 100-continue\r\n\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(data.starts_with("HTTP/1.1 417 Expectation Failed\r\ncontent-length"));

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream
        .write_all(b"GET /test?yes= HTTP/1.1\r\nHost: localhost\r\nexpect: 100-continue\r\n\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(data.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn chunked_payload() {
    let chunk_sizes = [32768, 32, 32768];
    let total_size: usize = chunk_sizes.iter().sum();

    let mut srv = test_server(|| {
        HttpService::build()
            .h1(fn_service(|mut request: Request| {
                request
                    .take_payload()
                    .map(|res| match res {
                        Ok(pl) => pl,
                        Err(err) => panic!("Error reading payload: {err}"),
                    })
                    .fold(0usize, |acc, chunk| ready(acc + chunk.len()))
                    .map(|req_size| {
                        Ok::<_, Error>(Response::ok().set_body(format!("size={}", req_size)))
                    })
            }))
            .tcp()
    })
    .await;

    let returned_size = {
        let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
        let _ = stream.write_all(
            b"POST /test HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n",
        );

        for chunk_size in chunk_sizes.iter() {
            let mut bytes = Vec::new();
            let random_bytes = rand::rng()
                .sample_iter(rand::distr::StandardUniform)
                .take(*chunk_size)
                .collect::<Vec<_>>();

            bytes.extend(format!("{:X}\r\n", chunk_size).as_bytes());
            bytes.extend(&random_bytes[..]);
            bytes.extend(b"\r\n");
            let _ = stream.write_all(&bytes);
        }

        let _ = stream.write_all(b"0\r\n\r\n");
        stream.shutdown(net::Shutdown::Write).unwrap();

        let mut data = String::new();
        let _ = stream.read_to_string(&mut data);

        let re = Regex::new(r"size=(\d+)").unwrap();
        let size: usize = match re.captures(&data) {
            Some(caps) => caps.get(1).unwrap().as_str().parse().unwrap(),
            None => panic!("Failed to find size in HTTP Response: {}", data),
        };

        size
    };

    assert_eq!(returned_size, total_size);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_payload_backpressure_half_close() {
    const TOTAL_LEN: usize = 100_000;
    const FIRST_PART: usize = 40_000;

    let ready = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());

    let mut srv = test_server({
        let ready = Arc::clone(&ready);
        let proceed = Arc::clone(&proceed);

        move || {
            let ready = Arc::clone(&ready);
            let proceed = Arc::clone(&proceed);

            HttpService::build()
                .h1(fn_service(move |mut req: Request| {
                    let ready = Arc::clone(&ready);
                    let proceed = Arc::clone(&proceed);

                    async move {
                        // Return Pending on the first poll so the dispatcher finishes decoding the
                        // first body part that arrived with the request head before notifying the
                        // client to send the rest.
                        let mut first_poll = true;
                        std::future::poll_fn(move |cx| {
                            if first_poll {
                                first_poll = false;
                                cx.waker().wake_by_ref();
                                std::task::Poll::Pending
                            } else {
                                std::task::Poll::Ready(())
                            }
                        })
                        .await;

                        ready.notify_one();
                        proceed.notified().await;
                        sleep(Duration::from_millis(100)).await;

                        let mut len = 0;
                        let mut payload = req.take_payload();
                        while let Some(chunk) = payload.next().await {
                            match chunk {
                                Ok(chunk) => len += chunk.len(),
                                Err(err) => {
                                    return Ok(Response::internal_server_error()
                                        .set_body(format!("payload error: {err}")));
                                }
                            }
                        }
                        Ok::<_, Error>(Response::ok().set_body(format!("len={len}")))
                    }
                }))
                .tcp()
        }
    })
    .await;

    let mut conn = TcpStream::connect(srv.addr()).await.unwrap();
    let head =
        format!("POST /test HTTP/1.1\r\nHost: localhost\r\nContent-Length: {TOTAL_LEN}\r\n\r\n");
    let body = vec![b'a'; TOTAL_LEN];

    let mut first = head.into_bytes();
    first.extend_from_slice(&body[..FIRST_PART]);
    conn.write_all(&first).await.unwrap();
    conn.flush().await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), ready.notified())
        .await
        .expect("server did not start handling request");

    // Let the server decode the whole first part (more than the 32 KiB payload backpressure
    // threshold) before the rest of the body and the write shutdown arrive.
    sleep(Duration::from_millis(100)).await;

    conn.write_all(&body[FIRST_PART..]).await.unwrap();
    conn.shutdown().await.unwrap();
    proceed.notify_one();

    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut response))
        .await
        .expect("timed out waiting for response")
        .unwrap();
    let response = String::from_utf8(response).unwrap();

    assert_eq!(
        response.matches("HTTP/1.1 ").count(),
        1,
        "expected a single response, got: {response:?}"
    );
    assert!(
        response.starts_with("HTTP/1.1 200 OK\r\n"),
        "expected 200 response, got: {response:?}"
    );
    assert!(
        response.contains("len=100000"),
        "expected full body length, got: {response:?}"
    );

    srv.stop().await;
}

async fn send_pipelined_chunked_requests(last_chunk: &[u8]) -> (Vec<String>, Vec<u8>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));

    // Test server which does not read payloads but does store all obvserved request paths.
    let mut srv = test_server({
        let seen = seen.clone();

        move || {
            let seen = seen.clone();

            HttpService::build()
                .keep_alive(Duration::from_secs(30))
                .h1(fn_service(move |req: Request| {
                    seen.lock().unwrap().push(req.path().to_owned());

                    ready(Ok::<_, Infallible>(Response::ok()))
                }))
                .tcp()
        }
    })
    .await;

    let mut input = b"POST /test HTTP/1.1\r\n\
          Host: localhost\r\n\
          Transfer-Encoding: chunked\r\n\r\n\
          5\r\nhello\r\n0\r\n"
        .to_vec();
    input.extend_from_slice(last_chunk);

    let smuggle_attempt = b"GET /smuggled-1 HTTP/1.1\r\nHost: localhost\r\n\r\n\
                            GET /smuggled-2 HTTP/1.1\r\nHost: localhost\r\n\r\n";

    input.extend_from_slice(
        format!(
            "POST /front HTTP/1.1\r\n\
            Host: localhost\r\n\
            Content-Length: {}\r\n\r\n",
            smuggle_attempt.len()
        )
        .as_bytes(),
    );
    input.extend_from_slice(smuggle_attempt);
    input.extend_from_slice(b"GET /third HTTP/1.1\r\nHost: localhost\r\n\r\n");

    let mut conn = TcpStream::connect(srv.addr()).await.unwrap();
    conn.write_all(&input).await.unwrap();

    // Responses must arrive while the client keeps the connection open.
    let mut raw = Vec::new();

    let _ = conn
        .read_to_end(&mut raw)
        .timeout(Duration::from_secs(5))
        .await;

    srv.stop().await;

    let seen = seen.lock().unwrap().clone();
    (seen, raw)
}

#[tokio::test(flavor = "local")]
async fn chunked_well_formed_last_chunk_keeps_pipelined_requests_aligned() {
    let (seen, _) = send_pipelined_chunked_requests(b"\r\n").await;

    assert_eq!(seen, ["/test", "/front", "/third"]);
}

#[tokio::test(flavor = "local")]
async fn chunked_bare_lf_last_chunk_can_not_smuggle_pipelined_request() {
    let (seen, raw) = send_pipelined_chunked_requests(b"\n").await;

    let raw = String::from_utf8_lossy(&raw);

    // Whatever the parser decides about the bare LF, the pipelined request must
    // not be split so that its body is dispatched as separate requests.
    assert!(
        !seen.iter().any(|path| path.starts_with("/smuggled")),
        "smuggled request was dispatched as a separate request; dispatched: {seen:?}, raw response: {raw}"
    );

    assert_eq!(seen.first().map(String::as_str), Some("/test"));
}

#[tokio::test(flavor = "local")]
async fn chunked_bare_lf_trailer_is_rejected() {
    let seen = Arc::new(Mutex::new(Vec::new()));

    let mut srv = test_server({
        let seen = seen.clone();

        move || {
            let seen = seen.clone();

            HttpService::build()
                .keep_alive(Duration::from_secs(30))
                .h1(move |req: Request| {
                    seen.lock().unwrap().push(req.path().to_owned());

                    // Leave the payload unread so the dispatcher must validate the trailer.
                    ready(Ok::<_, Infallible>(Response::ok()))
                })
                .tcp()
        }
    })
    .await;

    // Cover both no follow-up bytes and a request pipelined after the invalid trailer.
    for next_request in [
        b"".as_slice(),
        b"POST /second HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    ] {
        // The last chunk is valid; its trailer ends with bare LF instead of CRLF.
        let mut input = b"POST /first HTTP/1.1\r\n\
                          Host: localhost\r\n\
                          Transfer-Encoding: chunked\r\n\r\n\
                          0\r\nX\n"
            .to_vec();
        input.extend_from_slice(next_request);

        let mut conn = TcpStream::connect(srv.addr()).await.unwrap();
        conn.write_all(&input).await.unwrap();

        // Keep the client write side open so rejection cannot depend on EOF.
        // The parser error must close the connection before the keep-alive timeout.
        let mut raw = Vec::new();
        conn.read_to_end(&mut raw)
            .timeout(Duration::from_secs(5))
            .await
            .expect("connection remained open after a bare LF in a trailer")
            .unwrap();
    }

    srv.stop().await;

    // Both first requests reach the service; the pipelined second request must not.
    assert_eq!(*seen.lock().unwrap(), ["/first", "/first"]);
}

#[tokio::test(flavor = "local")]
async fn slow_request_408() {
    let mut srv = test_server(|| {
        HttpService::build()
            .client_request_timeout(Duration::from_millis(200))
            .keep_alive(Duration::from_secs(2))
            .finish(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let start = Instant::now();

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test HTTP/1.1\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(
        data.starts_with("HTTP/1.1 408 Request Timeout"),
        "response was not 408: {}",
        data
    );

    let diff = start.elapsed();

    if diff < Duration::from_secs(1) {
        // test success
    } else if diff < Duration::from_secs(3) {
        panic!("Request seems to have wrongly timed-out according to keep-alive");
    } else {
        panic!("Request took way too long to time out");
    }

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_malformed_request() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP1.1\r\n");
    let mut data = String::new();
    let _ = stream.read_to_string(&mut data);
    assert!(data.starts_with("HTTP/1.1 400 Bad Request"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_timeout() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_secs(1))
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();

    let _ = stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 256];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    thread::sleep(Duration::from_millis(1100));

    let mut data = vec![0; 256];
    let res = stream.read(&mut data).unwrap();
    assert_eq!(res, 0);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_close() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(
        b"GET /test/tests/test HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
    );
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    let mut data = vec![0; 1024];
    let res = stream.read(&mut data).unwrap();
    assert_eq!(res, 0);

    srv.stop().await;
}

/// Reads the socket until EOF and returns everything received. Panics if EOF does not arrive
/// within `timeout`.
fn read_to_end_with_deadline(mut stream: net::TcpStream, timeout: Duration) -> String {
    let (tx, rx) = std::sync::mpsc::channel();

    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];

        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }

        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });

    match rx.recv_timeout(timeout) {
        Ok(response) => response,
        Err(_) => panic!("Connection should close within {timeout:?}"),
    }
}

/// Sends `probe` as the start of a second request on an idle keep-alive connection and checks
/// that the connection is eventually closed.
async fn keepalive_partial_second_request_probe(probe: &'static [u8]) {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_secs(1))
            .client_request_timeout(Duration::from_secs(1))
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();

    let _ = stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 256];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    let _ = stream.write_all(probe);

    let response = read_to_end_with_deadline(stream, Duration::from_secs(5));

    assert!(
        response.is_empty() || response.contains("408"),
        "Connection should close or time out; got: {response:?}"
    );

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_partial_second_request_timeout() {
    keepalive_partial_second_request_probe(b"G").await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_crlf_probe_timeout() {
    keepalive_partial_second_request_probe(b"\r\n").await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_pipelined_then_partial_timeout() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_secs(30))
            .client_request_timeout(Duration::from_secs(1))
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();

    let _ = stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 256];
    let _ = stream.read(&mut data);

    // pipelined second request followed by one byte of a third request, then silence
    let _ = stream.write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\n\r\nG");

    let response = read_to_end_with_deadline(stream, Duration::from_secs(5));

    assert!(
        response.contains("408"),
        "Connection should time out; got: {response:?}"
    );

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_request_head_timeout_is_not_renewed_by_incoming_bytes() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_secs(30))
            .client_request_timeout(Duration::from_secs(1))
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    for follow_up in [false, true] {
        let mut stream = TcpStream::connect(srv.addr()).await.unwrap();

        if follow_up {
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();

            assert!(read_http1_response_head(&mut stream)
                .await
                .contains("200 OK"));
        }

        stream.write_all(b"G").await.unwrap();

        let (mut reader, mut writer) = stream.split();
        let mut response = String::new();

        async {
            let mut read = pin!(reader.read_to_string(&mut response));

            let mut interval = interval(Duration::from_millis(150));

            loop {
                tokio::select! {
                    result = &mut read => {
                        result.unwrap();
                        break;
                    }

                    _ = interval.tick() => {
                        let _ = writer.write_all(b"E").await;
                    }
                }
            }
        }
        .timeout(Duration::from_secs(2))
        .await
        .expect("Request head deadline should not be renewed by incoming bytes");

        assert!(response.starts_with("HTTP/1.1 408 Request Timeout"));
    }

    srv.stop().await;
}

/// Reads a complete response head from a service with an empty response body.
async fn read_http1_response_head(stream: &mut TcpStream) -> String {
    async {
        let mut response = Vec::new();
        let mut chunk = [0; 256];

        while !response.ends_with(b"\r\n\r\n") {
            let len = stream.read(&mut chunk).await.unwrap();
            assert_ne!(
                len, 0,
                "Connection should remain open until the response head is complete"
            );

            response.extend_from_slice(&chunk[..len]);
        }

        String::from_utf8(response).unwrap()
    }
    .timeout(Duration::from_secs(5))
    .await
    .expect("Response head should arrive within 5 seconds")
}

#[tokio::test(flavor = "local")]
async fn http1_request_head_timeout_does_not_limit_uploads() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_secs(30))
            .client_request_timeout(Duration::from_secs(1))
            .h1(|mut req: Request| async move {
                let mut payload = req.take_payload();

                while let Some(chunk) = payload.next().await {
                    chunk.unwrap();
                }

                Ok::<_, Infallible>(Response::ok())
            })
            .tcp()
    })
    .await;

    for follow_up in [false, true] {
        let mut stream = TcpStream::connect(srv.addr()).await.unwrap();

        if follow_up {
            stream
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();

            assert!(read_http1_response_head(&mut stream)
                .await
                .contains("200 OK"));
        }

        stream
            .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nd")
            .await
            .unwrap();

        sleep(Duration::from_millis(1300)).await;

        stream.write_all(b"ata").await.unwrap();

        assert!(read_http1_response_head(&mut stream)
            .await
            .contains("200 OK"));
    }

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_pipelined_partial_head_uses_request_timeout() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(Duration::from_millis(200))
            .client_request_timeout(Duration::from_secs(1))
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = TcpStream::connect(srv.addr()).await.unwrap();
    stream
        // note the trailing "G"
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nG")
        .await
        .unwrap();

    assert!(read_http1_response_head(&mut stream)
        .await
        .contains("200 OK"));

    sleep(Duration::from_millis(600)).await;

    stream
        // note that the "G" of GET was pipelined earlier
        .write_all(b"ET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();

    assert!(read_http1_response_head(&mut stream)
        .await
        .contains("200 OK"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http10_keepalive_default_close() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.0\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.0 200 OK\r\n");

    let mut data = vec![0; 1024];
    let res = stream.read(&mut data).unwrap();
    assert_eq!(res, 0);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http10_keepalive() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.0\r\nconnection: keep-alive\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.0 200 OK\r\n");

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.0\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.0 200 OK\r\n");

    let mut data = vec![0; 1024];
    let res = stream.read(&mut data).unwrap();
    assert_eq!(res, 0);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn http1_keepalive_disabled() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(KeepAlive::Disabled)
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp()
    })
    .await;

    let mut stream = net::TcpStream::connect(srv.addr()).unwrap();
    let _ = stream.write_all(b"GET /test/tests/test HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut data = vec![0; 1024];
    let _ = stream.read(&mut data);
    assert_eq!(&data[..17], b"HTTP/1.1 200 OK\r\n");

    let mut data = vec![0; 1024];
    let res = stream.read(&mut data).unwrap();
    assert_eq!(res, 0);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn content_length() {
    use actix_codec::Framed;
    use actix_http::h1::ClientCodec;

    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|req: Request| {
                let status = req.uri().path()[1..].parse().unwrap();

                ready(Ok::<_, Infallible>(Response::new(status)))
            })
            .tcp()
    })
    .await;

    // Read the first response head directly. For 100 and 102, awc waits for a final response
    // that this test server never sends.
    for status in [
        StatusCode::NO_CONTENT,
        StatusCode::CONTINUE,
        StatusCode::SWITCHING_PROTOCOLS,
        StatusCode::PROCESSING,
    ] {
        for method in ["GET", "HEAD"] {
            let mut stream = TcpStream::connect(srv.addr()).await.unwrap();

            let request = format!(
                "{method} /{} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                status.as_u16()
            );

            stream.write_all(request.as_bytes()).await.unwrap();

            let mut framed = Framed::new(stream, ClientCodec::default());

            let head = framed
                .next()
                .timeout(Duration::from_secs(5))
                .await
                .expect("timed out waiting for response head")
                .expect("connection closed before response head")
                .unwrap();

            assert_eq!(head.status, status);
            assert!(!head.headers.contains_key(header::CONTENT_LENGTH));
        }
    }

    for status in [StatusCode::OK, StatusCode::NOT_FOUND] {
        let response = srv
            .get(format!("/{}", status.as_u16()))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), status);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH).unwrap(), "0");
    }

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn content_length_truncated() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|mut req: Request| async move {
                let expected_length: usize = req.uri().path()[1..].parse().unwrap();
                let mut payload = req.take_payload();

                let mut length = 0;
                let mut seen_error = false;
                while let Some(chunk) = payload.next().await {
                    match chunk {
                        Ok(b) => length += b.len(),
                        Err(_) => {
                            seen_error = true;
                            break;
                        }
                    }
                }
                if seen_error {
                    return Result::<_, Infallible>::Ok(Response::bad_request());
                }

                assert_eq!(length, expected_length, "length must match when no error");
                Result::<_, Infallible>::Ok(Response::ok())
            })
            .tcp()
    })
    .await;

    let addr = srv.addr();
    let mut buf = [0; 12];

    let mut conn = TcpStream::connect(&addr).await.unwrap();
    conn.write_all(
        b"POST /10000 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10000\r\n\r\ndata_truncated",
    )
    .await
    .unwrap();
    conn.shutdown().await.unwrap();
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"HTTP/1.1 400");

    let mut conn = TcpStream::connect(&addr).await.unwrap();
    conn.write_all(b"POST /4 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\ndata")
        .await
        .unwrap();
    conn.shutdown().await.unwrap();
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"HTTP/1.1 200");

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_headers() {
    let data = STR.repeat(10);
    let data2 = data.clone();

    let mut srv = test_server(move || {
        let data = data.clone();
        HttpService::build()
            .h1(move |_| {
                let mut builder = Response::build(StatusCode::OK);
                for idx in 0..90 {
                    builder.insert_header((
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
                ready(Ok::<_, Infallible>(builder.body(data.clone())))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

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
async fn h1_body() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_head_empty() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .tcp()
    })
    .await;

    let response = srv.head("/").send().await.unwrap();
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
async fn h1_head_binary() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .tcp()
    })
    .await;

    let response = srv.head("/").send().await.unwrap();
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
async fn h1_head_binary2() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Ok::<_, Infallible>(Response::ok().set_body(STR))))
            .tcp()
    })
    .await;

    let response = srv.head("/").send().await.unwrap();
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
async fn h1_body_length() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| {
                let body = once(ready(Ok::<_, Infallible>(Bytes::from_static(STR.as_ref()))));
                ready(Ok::<_, Infallible>(
                    Response::ok().set_body(SizedStream::new(STR.len() as u64, body)),
                ))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_body_chunked_explicit() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| {
                let body = once(ready(Ok::<_, Error>(Bytes::from_static(STR.as_ref()))));
                ready(Ok::<_, Infallible>(
                    Response::build(StatusCode::OK)
                        .insert_header((header::TRANSFER_ENCODING, "chunked"))
                        .body(BodyStream::new(body)),
                ))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        response
            .headers()
            .get(header::TRANSFER_ENCODING)
            .unwrap()
            .to_str()
            .unwrap(),
        "chunked"
    );

    // read response
    let bytes = srv.load_body(response).await.unwrap();

    // decode
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_body_chunked_implicit() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| {
                let body = once(ready(Ok::<_, Error>(Bytes::from_static(STR.as_ref()))));
                ready(Ok::<_, Infallible>(
                    Response::build(StatusCode::OK).body(BodyStream::new(body)),
                ))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(
        response
            .headers()
            .get(header::TRANSFER_ENCODING)
            .unwrap()
            .to_str()
            .unwrap(),
        "chunked"
    );

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(STR.as_ref()));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_response_http_error_handling() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(fn_service(|_| {
                let broken_header = Bytes::from_static(b"\0\0\0");
                ready(Ok::<_, Infallible>(
                    Response::build(StatusCode::OK)
                        .insert_header((http::header::CONTENT_TYPE, broken_header))
                        .body(STR),
                ))
            }))
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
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
async fn h1_service_error() {
    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|_| ready(Err::<Response<()>, _>(BadRequest)))
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);

    // read response
    let bytes = srv.load_body(response).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(b"error"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h1_on_connect() {
    let mut srv = test_server(|| {
        HttpService::build()
            .on_connect_ext(|_, data| {
                data.insert(20isize);
            })
            .h1(|req: Request| {
                assert!(req.conn_data::<isize>().is_some());
                ready(Ok::<_, Infallible>(Response::ok()))
            })
            .tcp()
    })
    .await;

    let response = srv.get("/").send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop().await;
}

/// Tests compliance with 304 Not Modified spec in RFC 7232 §4.1.
/// https://www.rfc-editor.org/info/rfc7232/#section-4.1
#[tokio::test(flavor = "local")]
async fn not_modified_spec_h1() {
    static CL: header::HeaderName = header::CONTENT_LENGTH;

    let mut srv = test_server(|| {
        HttpService::build()
            .h1(|req: Request| {
                let res: Response<BoxBody> = match req.path() {
                    // with no content-length
                    "/none" => Response::with_body(StatusCode::NOT_MODIFIED, body::None::new())
                        .map_into_boxed_body(),

                    // with no content-length
                    "/body" => {
                        Response::with_body(StatusCode::NOT_MODIFIED, "1234").map_into_boxed_body()
                    }

                    // with manual content-length header and specific None body
                    "/cl-none" => {
                        let mut res =
                            Response::with_body(StatusCode::NOT_MODIFIED, body::None::new());
                        res.headers_mut()
                            .insert(CL.clone(), header::HeaderValue::from_static("24"));
                        res.map_into_boxed_body()
                    }

                    // with manual content-length header and ignore-able body
                    "/cl-body" => {
                        let mut res = Response::with_body(StatusCode::NOT_MODIFIED, "1234");
                        res.headers_mut()
                            .insert(CL.clone(), header::HeaderValue::from_static("4"));
                        res.map_into_boxed_body()
                    }

                    _ => panic!("Unknown route"),
                };

                ready(Ok::<_, Infallible>(res))
            })
            .tcp()
    })
    .await;

    let res = srv.get("/none").send().await.unwrap();
    assert_eq!(res.status(), http::StatusCode::NOT_MODIFIED);
    assert_eq!(res.headers().get(&CL), None);
    assert!(srv.load_body(res).await.unwrap().is_empty());

    let res = srv.get("/body").send().await.unwrap();
    assert_eq!(res.status(), http::StatusCode::NOT_MODIFIED);
    assert_eq!(res.headers().get(&CL), None);
    assert!(srv.load_body(res).await.unwrap().is_empty());

    let res = srv.get("/cl-none").send().await.unwrap();
    assert_eq!(res.status(), http::StatusCode::NOT_MODIFIED);
    assert_eq!(
        res.headers().get(&CL),
        Some(&header::HeaderValue::from_static("24")),
    );
    assert!(srv.load_body(res).await.unwrap().is_empty());

    let res = srv.get("/cl-body").send().await.unwrap();
    assert_eq!(res.status(), http::StatusCode::NOT_MODIFIED);
    assert_eq!(
        res.headers().get(&CL),
        Some(&header::HeaderValue::from_static("4")),
    );
    // RFC 9112 §6.3: the client must not read a body for a 304 response.
    assert!(srv.load_body(res).await.unwrap().is_empty());

    // TODO: add stream response tests

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2c_auto() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(KeepAlive::Disabled)
            .finish(|req: Request| {
                let body = match req.version() {
                    Version::HTTP_11 => "h1",
                    Version::HTTP_2 => "h2",
                    _ => unreachable!(),
                };
                ready(Ok::<_, Infallible>(Response::ok().set_body(body)))
            })
            .tcp_auto_h2c()
    })
    .await;

    let req = srv.get("/");
    assert_eq!(req.get_version(), &Version::HTTP_11);
    let mut res = req.send().await.unwrap();
    assert!(res.status().is_success());
    assert_eq!(res.body().await.unwrap(), &b"h1"[..]);

    // awc doesn't support forcing the version to http/2 so use h2 manually

    let tcp = TcpStream::connect(srv.addr()).await.unwrap();
    let (h2, connection) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(async move { connection.await.unwrap() });
    let mut h2 = h2.ready().await.unwrap();

    let request = ::http::Request::new(());
    let (response, _) = h2.send_request(request, true).unwrap();
    let (head, mut body) = response.await.unwrap().into_parts();
    let body = body.data().await.unwrap().unwrap();

    assert!(head.status.is_success());
    assert_eq!(body, &b"h2"[..]);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2c_auto_fragmented_preface() {
    use actix_service::{Service as _, ServiceFactory as _};

    let service = HttpService::build()
        .client_request_timeout(Duration::ZERO)
        .finish(|_: Request| ready(Ok::<_, Infallible>(Response::ok())))
        .tcp_auto_h2c()
        .new_service(())
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let (server, _) = listener.accept().await.unwrap();

    client.write_all(b"PRI").await.unwrap();
    server.readable().await.unwrap();

    // Poll detection before the rest of the preface can reach the socket.
    let mut connection = pin!(service.call(server));
    assert!(connection.as_mut().now_or_never().is_none());

    client
        .write_all(b" * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();

    let mut header = [0; 9];
    tokio::select! {
        result = &mut connection => panic!("Connection ended early: {result:?}"),
        result = client.read_exact(&mut header).timeout(Duration::from_secs(2)) => {
            result.unwrap().unwrap();
            assert_eq!(header[3], 0x04, "Expected an HTTP/2 SETTINGS frame");
        }
    }
}

#[tokio::test(flavor = "local")]
async fn h2c_auto_short_prefix() {
    use actix_http::error::DispatchError;
    use actix_service::{Service as _, ServiceFactory as _};
    use tokio::sync::Notify;

    let connected = Arc::new(Notify::new());
    let notify = Arc::clone(&connected);
    let service = HttpService::build()
        .client_request_timeout(Duration::from_millis(100))
        .on_connect_ext(move |_, _| notify.notify_one())
        .finish(|_: Request| ready(Ok::<_, Infallible>(Response::ok())))
        .tcp_auto_h2c()
        .new_service(())
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    client.write_all(b"PR").await.unwrap();

    let result = service
        .call(server)
        .timeout(Duration::from_secs(2))
        .await
        .unwrap();
    assert!(matches!(result, Err(DispatchError::SlowRequestTimeout)));
    assert!(connected.notified().now_or_never().is_none());

    // A mismatch must dispatch to HTTP/1 without waiting for a full 12 bytes.
    let mut client = TcpStream::connect(addr).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    client.write_all(b"POST").await.unwrap();

    tokio::select! {
        result = service.call(server) => panic!("Connection ended early: {result:?}"),
        () = connected.notified() => {}
    }
}

#[tokio::test(flavor = "local")]
async fn h2c_auto_peek_timeout() {
    let mut srv = test_server(|| {
        HttpService::build()
            .client_request_timeout(Duration::from_millis(100))
            .finish(|_: Request| ready(Ok::<_, Infallible>(Response::ok())))
            .tcp_auto_h2c()
    })
    .await;

    let mut tcp = TcpStream::connect(srv.addr()).await.unwrap();
    let mut buf = [0; 1];
    let bytes = tcp
        .read(&mut buf)
        .timeout(Duration::from_secs(2))
        .await
        .expect("idle connection should close")
        .unwrap();
    assert_eq!(bytes, 0);

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_flow_control_window_sizes() {
    let mut srv = test_server(|| {
        HttpService::build()
            .keep_alive(KeepAlive::Disabled)
            .finish(|mut req: Request| async move {
                while let Some(item) = req.take_payload().next().await {
                    item?;
                }

                Ok::<_, Error>(Response::ok())
            })
            .tcp_auto_h2c()
    })
    .await;

    let tcp = TcpStream::connect(srv.addr()).await.unwrap();

    let mut builder = h2::client::Builder::new();
    builder.max_send_buffer_size(4 * 1024 * 1024);

    let (h2, connection) = builder.handshake(tcp).await.unwrap();
    tokio::spawn(async move { connection.await.unwrap() });
    let mut h2 = h2.ready().await.unwrap();

    let request = ::http::Request::builder()
        .method("POST")
        .uri("/")
        .body(())
        .unwrap();

    let (response, mut send) = h2.send_request(request, false).unwrap();

    // request more than the default 64KiB. if server is advertising larger flow control windows,
    // we should get at least 1MiB assigned.
    send.reserve_capacity(2 * 1024 * 1024);

    let cap = async {
        loop {
            let cap = std::future::poll_fn(|cx| send.poll_capacity(cx))
                .await
                .expect("Request stream closed before flow control capacity became available")
                .expect("Failed polling flow control capacity");

            if cap >= 1024 * 1024 {
                break cap;
            }
        }
    }
    .timeout(Duration::from_secs(2))
    .await
    .expect("Timed out waiting for flow control capacity");

    assert!(
        cap >= 1024 * 1024,
        "expected >= 1MiB send capacity, got {cap}"
    );

    send.send_data(Bytes::new(), true).unwrap();

    let res = response.await.unwrap();
    assert!(res.status().is_success());

    srv.stop().await;
}

#[cfg(feature = "http2")]
#[tokio::test(flavor = "local")]
async fn h2_graceful_shutdown_sends_goaway() {
    use actix_web::{web, App, HttpResponse, HttpServer};
    use tokio::sync::Notify;

    let started = Arc::new(Notify::new());
    let handler_started = started.clone();
    let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = HttpServer::new(move || {
        App::new()
            .app_data(web::Data::from(handler_started.clone()))
            .route(
                "/slow",
                web::get().to(|started: web::Data<Notify>| async move {
                    started.notify_one();
                    sleep(Duration::from_millis(500)).await;
                    HttpResponse::Ok().finish()
                }),
            )
    })
    .workers(1)
    .disable_signals()
    .shutdown_timeout(30)
    .listen(listener)
    .unwrap()
    .run();

    let handle = server.handle();
    let server = tokio::spawn(server);
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (client, conn) = h2::client::handshake(stream).await.unwrap();
    let conn = tokio::spawn(conn);

    let mut client = client.ready().await.unwrap();
    let request = http::Request::get("http://localhost/slow")
        .body(())
        .unwrap();
    let (slow, _) = client.send_request(request, true).unwrap();
    started.notified().await;

    let stopping = Instant::now();
    let stop = tokio::spawn(async move { handle.stop(true).await });

    assert_eq!(
        slow.await.unwrap().status(),
        200,
        "in-flight stream failed on shutdown"
    );

    conn.await.unwrap().unwrap();
    stop.await.unwrap();
    let stopped_after = stopping.elapsed();

    assert!(
        client.ready().await.is_err(),
        "closed connection accepted a new stream"
    );

    server.await.unwrap().unwrap();

    // Without GOAWAY the client keeps the connection open and actix waits the full 30s.
    assert!(
        stopped_after < Duration::from_secs(5),
        "shutdown waited for the timeout: {stopped_after:?}"
    );
}

async fn reset_content_response(req: Request) -> Result<Response<BoxBody>, Infallible> {
    let res = match req.path() {
        "/bytes" => Response::with_body(StatusCode::RESET_CONTENT, "data").map_into_boxed_body(),
        "/stream" => {
            let stream = once(ready(Ok::<_, Infallible>(Bytes::from_static(b"data"))));
            Response::build(StatusCode::RESET_CONTENT)
                .insert_header((header::CONTENT_LENGTH, "4"))
                .body(BodyStream::new(stream))
                .map_into_boxed_body()
        }
        _ => Response::with_body(StatusCode::OK, "next").map_into_boxed_body(),
    };

    Ok(res)
}

#[tokio::test(flavor = "local")]
async fn h1_reset_content_preserves_pipeline() {
    let mut srv = test_server(|| HttpService::build().h1(reset_content_response).tcp()).await;
    let mut tcp = TcpStream::connect(srv.addr()).await.unwrap();

    tcp.write_all(
        b"GET /bytes HTTP/1.1\r\nHost: localhost\r\n\r\n\
          GET /stream HTTP/1.1\r\nHost: localhost\r\n\r\n\
          GET /next HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();

    let mut raw = String::new();
    tcp.read_to_string(&mut raw)
        .timeout(Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap();

    let mut responses = raw.split("\r\n\r\n");
    for _ in 0..2 {
        let head = responses.next().unwrap();
        assert!(head.starts_with("HTTP/1.1 205 "), "{head}");
        let lengths = head
            .lines()
            .filter_map(|line| line.strip_prefix("content-length: "));
        assert!(lengths.eq(["0"]), "{head}");
        assert!(!head.contains("transfer-encoding:"));
    }

    assert!(responses.next().unwrap().starts_with("HTTP/1.1 200 "));
    assert_eq!(responses.next(), Some("next"));

    srv.stop().await;
}

#[tokio::test(flavor = "local")]
async fn h2_reset_content_ends_stream_at_headers() {
    let mut srv = test_server(|| HttpService::build().h2(reset_content_response).tcp()).await;
    let tcp = TcpStream::connect(srv.addr()).await.unwrap();
    let (mut client, connection) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(connection);

    for path in ["/bytes", "/stream"] {
        client = client.ready().await.unwrap();
        let request = http::Request::builder().uri(path).body(()).unwrap();
        let (response, _) = client.send_request(request, true).unwrap();
        let res = response.await.unwrap();

        assert_eq!(res.status(), StatusCode::RESET_CONTENT);
        assert!(res.body().is_end_stream());
        assert!(res
            .headers()
            .get_all(header::CONTENT_LENGTH)
            .iter()
            .eq(["0"]));
    }

    srv.stop().await;
}
