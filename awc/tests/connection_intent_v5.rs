use std::time::Duration;

use actix_http::{ws, StatusCode};
use awc::{error::WsClientError, Client};
use bytes::Bytes;
use futures_util::StreamExt as _;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

async fn handshake_server(
    status: &'static str,
    connection: &'static str,
    valid_accept: bool,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::task::spawn_local(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
            let mut buf = [0; 1024];
            let n = stream.read(&mut buf).await.unwrap();
            assert_ne!(n, 0, "Client closed before sending handshake");
            request.extend_from_slice(&buf[..n]);
            assert!(request.len() < 16 * 1024);
        }
        let key = std::str::from_utf8(&request)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("Sec-WebSocket-Key"))
            .unwrap()
            .1
            .trim();
        let accept = ws::hash_key(key.as_bytes());
        let accept = if valid_accept {
            std::str::from_utf8(&accept).unwrap()
        } else {
            "bad"
        };
        let mut response = format!(
            "HTTP/1.1 {status}\r\nConnection: {connection}\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Accept: {accept}\r\n"
        )
        .into_bytes();
        if status.starts_with("101") {
            response.extend_from_slice(b"\r\n");
            response.extend_from_slice(&[0x81, 2, b'h', b'i']);
        } else {
            response.extend_from_slice(b"Content-Length: 0\r\n\r\n");
        }
        stream.write_all(&response).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    (format!("ws://{addr}/"), task)
}

#[tokio::test(flavor = "local")]
async fn dual_connection_101_accepts_websocket_and_buffered_frame() {
    timeout(Duration::from_secs(5), async {
        for connection in [
            "close, upgrade",
            "Upgrade, CLOSE",
            "close\r\nConnection: Upgrade",
            "Upgrade\r\nConnection: close",
        ] {
            let (url, server) = handshake_server("101 Switching Protocols", connection, true).await;
            let (head, mut framed) = Client::new().ws(url).connect().await.unwrap();
            assert_eq!(head.status(), StatusCode::SWITCHING_PROTOCOLS);
            assert_eq!(
                framed.next().await.unwrap().unwrap(),
                ws::Frame::Text(Bytes::from_static(b"hi"))
            );
            server.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "local")]
async fn dual_advertisement_426_is_not_a_websocket() {
    timeout(Duration::from_secs(5), async {
        let (url, server) = handshake_server("426 Upgrade Required", "close, upgrade", true).await;
        let result = Client::new().ws(url).connect().await;
        assert!(matches!(
            result,
            Err(WsClientError::InvalidResponseStatus(
                StatusCode::UPGRADE_REQUIRED
            ))
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "local")]
async fn client_dual_upgrade_still_checks_connection_token_and_challenge() {
    timeout(Duration::from_secs(5), async {
        for connection in ["close", "not-upgrade, close"] {
            let (url, server) = handshake_server("101 Switching Protocols", connection, true).await;
            let result = Client::new().ws(url).connect().await;
            assert!(matches!(
                result,
                Err(WsClientError::InvalidConnectionHeader(_))
            ));
            server.await.unwrap();
        }
        let (url, server) =
            handshake_server("101 Switching Protocols", "close, upgrade", false).await;
        let result = Client::new().ws(url).connect().await;
        assert!(matches!(
            result,
            Err(WsClientError::InvalidChallengeResponse(..))
        ));
        server.await.unwrap();
    })
    .await
    .unwrap();
}
