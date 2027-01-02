#![cfg(feature = "ws")]

use actix_codec::{Decoder as _, Encoder as _};
use actix_http::{
    body::BodySize,
    h1::{ClientCodec, Codec, Message, MessageType},
    header::UPGRADE,
    ws::{self, HandshakeError},
    ConnectionType, Request, Response, StatusCode,
};
use bytes::BytesMut;

fn decode(connection: &str, ws_version: &str) -> (Request, Codec, BytesMut) {
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: {connection}\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: {ws_version}\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    let mut input = BytesMut::from(request.as_str());
    let mut codec = Codec::default();
    let Message::Item(req) = codec.decode(&mut input).unwrap().unwrap() else {
        panic!("Expected request head");
    };
    (req, codec, input)
}

const DUAL_CONNECTION: [&str; 4] = [
    "close, upgrade",
    "Upgrade, CLOSE",
    "close\r\nConnection: Upgrade",
    "Upgrade\r\nConnection: close",
];

#[tokio::test(flavor = "local")]
async fn current_upgrade_only_accepts_websocket() {
    let (req, codec, input) = decode("upgrade", "13");
    assert_eq!(req.head().connection_type(), ConnectionType::Upgrade);
    assert!(req.upgrade());
    assert!(req.head().upgrade());
    assert!(codec.upgrade());
    assert!(!codec.keep_alive());
    assert_eq!(codec.message_type(), MessageType::Stream);
    assert_eq!(ws::verify_handshake(req.head()), Ok(()));
    assert!(input.is_empty());
}

#[tokio::test(flavor = "local")]
async fn current_close_only_rejects_websocket() {
    let (req, codec, _) = decode("close", "13");
    assert_eq!(req.head().connection_type(), ConnectionType::Close);
    assert!(!req.upgrade());
    assert!(!req.head().upgrade());
    assert!(!codec.upgrade());
    assert!(!codec.keep_alive());
    assert_eq!(codec.message_type(), MessageType::None);
    assert_eq!(
        ws::verify_handshake(req.head()),
        Err(HandshakeError::NoConnectionUpgrade)
    );
}

#[tokio::test(flavor = "local")]
async fn current_final_response_does_not_switch_or_reuse_dual_connection() {
    for connection in DUAL_CONNECTION {
        let (_, mut codec, _) = decode(connection, "13");
        let res = Response::with_body(StatusCode::OK, ());
        let mut output = BytesMut::new();
        codec
            .encode(Message::Item((res, BodySize::Sized(0))), &mut output)
            .unwrap();

        let wire = std::str::from_utf8(&output).unwrap();
        assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "{wire}");
        assert!(wire.contains("connection: close\r\n"), "{wire}");
        assert!(!wire.contains("connection: upgrade\r\n"), "{wire}");
        assert!(!codec.keep_alive());
        assert!(!codec.upgrade());
    }
}

#[tokio::test(flavor = "local")]
async fn current_426_upgrade_advertisement_is_not_a_switch() {
    let (_, mut codec, _) = decode("close", "8");
    let mut res = Response::with_body(StatusCode::UPGRADE_REQUIRED, ());
    res.headers_mut().insert(
        UPGRADE,
        actix_http::header::HeaderValue::from_static("websocket"),
    );
    let mut output = BytesMut::new();
    codec
        .encode(Message::Item((res, BodySize::Sized(0))), &mut output)
        .unwrap();
    let wire = std::str::from_utf8(&output).unwrap();
    assert!(
        wire.starts_with("HTTP/1.1 426 Upgrade Required\r\n"),
        "{wire}"
    );
    assert!(wire.contains("connection: close, upgrade\r\n"), "{wire}");
    assert!(!codec.upgrade());
    assert!(!codec.keep_alive());
}

#[tokio::test(flavor = "local")]
async fn current_accepted_101_response_switches_without_http_reuse() {
    let (_, mut codec, _) = decode("upgrade", "13");
    let mut output = BytesMut::new();
    let mut res = Response::with_body(StatusCode::SWITCHING_PROTOCOLS, ());
    res.head_mut().set_connection_type(ConnectionType::Upgrade);
    res.headers_mut().insert(
        UPGRADE,
        actix_http::header::HeaderValue::from_static("websocket"),
    );
    codec
        .encode(Message::Item((res, BodySize::None)), &mut output)
        .unwrap();

    let wire = std::str::from_utf8(&output).unwrap();
    assert!(
        wire.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{wire}"
    );
    assert!(wire.contains("connection: upgrade\r\n"), "{wire}");
    assert!(wire.contains("upgrade: websocket\r\n"), "{wire}");
    assert!(codec.upgrade());
    assert!(!codec.keep_alive());
}

#[tokio::test(flavor = "local")]
async fn current_client_rejected_426_does_not_switch() {
    let mut codec = ClientCodec::default();
    let mut input = BytesMut::from(
        "HTTP/1.1 426 Upgrade Required\r\nConnection: close, upgrade\r\n\
         Upgrade: websocket\r\nContent-Length: 0\r\n\r\n",
    );
    let res = codec.decode(&mut input).unwrap().unwrap();
    assert_eq!(res.status, StatusCode::UPGRADE_REQUIRED);
    assert!(!codec.upgrade());
    assert!(!codec.keep_alive());
    assert_eq!(codec.message_type(), MessageType::None);
}

#[tokio::test(flavor = "local")]
async fn proposed_v5_client_accepted_101_switches_despite_close_token() {
    let mut codec = ClientCodec::default();
    let mut input = BytesMut::from(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: close, upgrade\r\n\
         Upgrade: websocket\r\n\r\n",
    );
    let res = codec.decode(&mut input).unwrap().unwrap();
    assert_eq!(res.status, StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(codec.message_type(), MessageType::Stream);
    assert!(!codec.keep_alive());
    assert!(codec.upgrade());
}

// Target tests for the proposed v5 behavior in #4282; expected to fail on current v4-era main.
#[tokio::test(flavor = "local")]
async fn proposed_v5_dual_header_retains_upgrade_intent() {
    let outcomes = DUAL_CONNECTION
        .iter()
        .map(|connection| {
            let (req, codec, _) = decode(connection, "13");
            (
                *connection,
                codec.keep_alive(),
                req.head().upgrade(),
                req.upgrade(),
            )
        })
        .collect::<Vec<_>>();
    let expected = DUAL_CONNECTION
        .iter()
        .map(|connection| (*connection, false, true, true))
        .collect::<Vec<_>>();
    assert_eq!(outcomes, expected);
}

#[tokio::test(flavor = "local")]
async fn proposed_v5_dual_websocket_request_can_switch_protocol() {
    let outcomes = DUAL_CONNECTION
        .iter()
        .map(|connection| {
            let (req, codec, _) = decode(connection, "13");
            (
                *connection,
                ws::verify_handshake(req.head()),
                codec.message_type(),
            )
        })
        .collect::<Vec<_>>();
    let expected = DUAL_CONNECTION
        .iter()
        .map(|connection| (*connection, Ok(()), MessageType::Stream))
        .collect::<Vec<_>>();
    assert_eq!(outcomes, expected);
}

#[tokio::test(flavor = "local")]
async fn proposed_v5_dual_upgrade_wrong_version_keeps_correct_validation_error() {
    let outcomes = DUAL_CONNECTION
        .iter()
        .map(|connection| {
            let (req, _, _) = decode(connection, "8");
            (*connection, ws::verify_handshake(req.head()))
        })
        .collect::<Vec<_>>();
    let expected = DUAL_CONNECTION
        .iter()
        .map(|connection| (*connection, Err(HandshakeError::UnsupportedVersion)))
        .collect::<Vec<_>>();
    assert_eq!(outcomes, expected);
}

#[tokio::test(flavor = "local")]
async fn dual_final_stream_is_http_chunked_and_closes() {
    let (_, mut codec, _) = decode("close, upgrade", "13");
    let mut output = BytesMut::new();
    codec
        .encode(
            Message::Item((Response::with_body(StatusCode::OK, ()), BodySize::Stream)),
            &mut output,
        )
        .unwrap();
    codec
        .encode(
            Message::Chunk(Some(bytes::Bytes::from_static(b"abc"))),
            &mut output,
        )
        .unwrap();
    codec.encode(Message::Chunk(None), &mut output).unwrap();
    let wire = std::str::from_utf8(&output).unwrap();
    assert!(wire.contains("transfer-encoding: chunked\r\n"), "{wire}");
    assert!(wire.contains("connection: close\r\n"), "{wire}");
    assert!(wire.ends_with("\r\n\r\n3\r\nabc\r\n0\r\n\r\n"), "{wire}");
    assert!(!codec.upgrade());
    assert!(!codec.keep_alive());
}

#[tokio::test(flavor = "local")]
async fn dual_early_hints_does_not_erase_intent_before_101() {
    let (req, mut codec, _) = decode("close, upgrade", "13");
    let mut output = BytesMut::new();
    codec
        .encode(
            Message::Item((
                Response::with_body(StatusCode::from_u16(103).unwrap(), ()),
                BodySize::None,
            )),
            &mut output,
        )
        .unwrap();
    assert!(codec.upgrade());
    assert!(!codec.keep_alive());
    output.clear();
    let res = ws::handshake_response(req.head()).finish().drop_body();
    codec
        .encode(Message::Item((res, BodySize::None)), &mut output)
        .unwrap();
    let wire = std::str::from_utf8(&output).unwrap();
    assert!(
        wire.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "{wire}"
    );
    assert!(wire.contains("connection: upgrade\r\n"), "{wire}");
    assert!(!wire.contains("transfer-encoding:"), "{wire}");
    assert!(codec.upgrade());
    assert!(!codec.keep_alive());
}

#[tokio::test(flavor = "local")]
async fn dual_upgrade_token_does_not_override_request_body_framing() {
    for (framing, data) in [
        ("Content-Length: 5", "helloNEXT"),
        ("Transfer-Encoding: chunked", "5\r\nhello\r\n0\r\n\r\nNEXT"),
    ] {
        let raw = format!(
            "GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\
             Upgrade: websocket\r\n{framing}\r\n\r\n{data}"
        );
        let mut input = BytesMut::from(raw.as_str());
        let mut codec = Codec::default();
        let Message::Item(req) = codec.decode(&mut input).unwrap().unwrap() else {
            panic!("Expected request head");
        };
        assert!(req.upgrade());
        assert_eq!(codec.message_type(), MessageType::Payload);
        assert!(!codec.keep_alive());
        let Message::Chunk(Some(chunk)) = codec.decode(&mut input).unwrap().unwrap() else {
            panic!("Expected request body");
        };
        assert_eq!(&chunk[..], b"hello");
        assert!(matches!(
            codec.decode(&mut input).unwrap().unwrap(),
            Message::Chunk(None)
        ));
        assert_eq!(&input[..], b"NEXT");
    }
}

#[tokio::test(flavor = "local")]
async fn client_dual_101_retains_buffered_bytes_for_all_token_forms() {
    for connection in DUAL_CONNECTION {
        let mut codec = ClientCodec::default();
        let raw = format!(
            "HTTP/1.1 101 Switching Protocols\r\nConnection: {connection}\r\n\
             Upgrade: websocket\r\n\r\nframe"
        );
        let mut input = BytesMut::from(raw.as_str());
        let head = codec.decode(&mut input).unwrap().unwrap();
        assert_eq!(head.connection_type(), ConnectionType::Close);
        assert!(head.upgrade(), "{connection:?}");
        assert!(codec.upgrade(), "{connection:?}");
        assert!(!codec.keep_alive());
        assert_eq!(codec.message_type(), MessageType::Stream);
        assert_eq!(&input[..], b"frame");
    }
}

#[tokio::test(flavor = "local")]
async fn client_final_advertisement_never_accepts_upgrade() {
    for code in [200, 426] {
        let mut codec = ClientCodec::default();
        let mut req = actix_http::RequestHead::default();
        req.set_connection_type(ConnectionType::Upgrade);
        codec
            .encode(
                Message::Item((req.into(), BodySize::None)),
                &mut BytesMut::new(),
            )
            .unwrap();
        assert!(codec.upgrade());
        let raw = format!(
            "HTTP/1.1 {code} Response\r\nConnection: close, upgrade\r\nUpgrade: websocket\r\n\
             Content-Length: 0\r\n\r\n"
        );
        let mut input = BytesMut::from(raw.as_str());
        let head = codec.decode(&mut input).unwrap().unwrap();
        assert!(!head.upgrade());
        assert!(!codec.upgrade());
        assert!(!codec.keep_alive());
        assert_eq!(codec.message_type(), MessageType::None);
    }
}

#[tokio::test(flavor = "local")]
async fn client_101_without_upgrade_option_is_not_reused_or_marked_upgraded() {
    let mut codec = ClientCodec::default();
    codec
        .encode(
            Message::Item((actix_http::RequestHead::default().into(), BodySize::None)),
            &mut BytesMut::new(),
        )
        .unwrap();
    assert!(codec.keep_alive());
    let mut input =
        BytesMut::from("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n");
    codec.decode(&mut input).unwrap().unwrap();
    assert!(!codec.upgrade());
    assert!(!codec.keep_alive());
}

#[tokio::test(flavor = "local")]
async fn dual_real_upgrade_switches_to_websocket() {
    use std::time::Duration;

    use actix_codec::Framed;
    use actix_http::{Error, HttpService};
    use actix_http_test::test_server;
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        time::timeout,
    };

    let srv = test_server(|| {
        HttpService::build()
            .upgrade(
                |(req, mut framed): (Request, Framed<_, Codec>)| async move {
                    assert_eq!(req.head().connection_type(), ConnectionType::Close);
                    assert!(req.upgrade());
                    let res = ws::handshake(req.head()).unwrap().finish().drop_body();
                    framed
                        .send(Message::Item((res, BodySize::None)))
                        .await
                        .unwrap();
                    let mut framed = framed.replace_codec(ws::Codec::new());
                    assert_eq!(
                        framed.next().await.unwrap().unwrap(),
                        ws::Frame::Text(bytes::Bytes::from_static(b"hi"))
                    );
                    framed.send(ws::Message::Text("ok".into())).await.unwrap();
                    Ok::<_, Error>(())
                },
            )
            .finish(|_| async { Ok::<_, Error>(Response::not_found()) })
            .tcp()
    })
    .await;

    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(srv.addr()).await.unwrap();
        let raw = b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        stream.write_all(raw).await.unwrap();
        let mut wire = Vec::new();
        let head_end = loop {
            if let Some(pos) = wire.windows(4).position(|part| part == b"\r\n\r\n") {
                break pos + 4;
            }

            let mut buf = [0; 1024];
            let n = timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .unwrap_or_else(|_| panic!("Timed out awaiting upgraded bytes: {wire:?}"))
                .unwrap();
            assert_ne!(n, 0, "Server closed before upgraded frame: {wire:?}");
            wire.extend_from_slice(&buf[..n]);
        };
        let head = std::str::from_utf8(&wire[..head_end]).unwrap();
        assert!(
            head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "{head}"
        );
        assert_eq!(&wire[head_end..], b"");
        stream
            .write_all(&[0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
            .await
            .unwrap();
        let mut frame = [0; 4];
        stream.read_exact(&mut frame).await.unwrap();
        assert_eq!(frame, [0x81, 2, b'o', b'k']);
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "local")]
async fn dual_real_ordinary_advertisement_closes_without_switching() {
    use std::time::Duration;

    use actix_http::{Error, HttpService};
    use actix_http_test::test_server;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        time::timeout,
    };

    let srv = test_server(|| {
        HttpService::build()
            .finish(|req: Request| async move {
                assert!(req.upgrade());
                Ok::<_, Error>(
                    Response::build(StatusCode::OK)
                        .upgrade("websocket")
                        .body("declined"),
                )
            })
            .tcp()
    })
    .await;

    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(srv.addr()).await.unwrap();
        stream
            .write_all(
                b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .unwrap();
        let mut wire = Vec::new();
        stream.read_to_end(&mut wire).await.unwrap();
        let wire = std::str::from_utf8(&wire).unwrap();
        assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "{wire}");
        assert!(wire.contains("connection: close, upgrade\r\n"), "{wire}");
        assert!(wire.ends_with("\r\n\r\ndeclined"), "{wire}");
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "local")]
async fn dual_real_unsupported_websocket_version_returns_426_and_closes() {
    use std::time::Duration;

    use actix_http::HttpService;
    use actix_http_test::test_server;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        time::timeout,
    };

    let srv = test_server(|| {
        HttpService::build()
            .finish(
                |req: Request| async move { ws::handshake(req.head()).map(|mut res| res.finish()) },
            )
            .tcp()
    })
    .await;

    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(srv.addr()).await.unwrap();
        stream
            .write_all(
                b"GET /ws HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\
            Upgrade: websocket\r\nSec-WebSocket-Version: 8\r\n\
            Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .unwrap();
        let mut wire = Vec::new();
        stream.read_to_end(&mut wire).await.unwrap();
        let wire = std::str::from_utf8(&wire).unwrap();
        assert!(
            wire.starts_with("HTTP/1.1 426 Unsupported WebSocket version\r\n"),
            "{wire}"
        );
        assert!(wire.contains("connection: close, upgrade\r\n"), "{wire}");
        assert!(wire.contains("sec-websocket-version: 13\r\n"), "{wire}");
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "local")]
async fn dual_close_blocks_a_following_http_message_even_if_upgrade_is_not_eligible() {
    let mut input = BytesMut::from(
        "GET /first HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\r\n\
         GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    let mut codec = Codec::default();
    let Message::Item(req) = codec.decode(&mut input).unwrap().unwrap() else {
        panic!("Expected request head");
    };
    assert_eq!(req.path(), "/first");
    assert!(req.upgrade());
    assert!(!codec.keep_alive());
    assert!(codec.decode(&mut input).unwrap().is_none());
    assert!(input.starts_with(b"GET /second "));
    codec
        .encode(
            Message::Item((Response::with_body(StatusCode::OK, ()), BodySize::Sized(0))),
            &mut BytesMut::new(),
        )
        .unwrap();
    assert!(!codec.upgrade());
    assert!(codec.decode(&mut input).unwrap().is_none());
}

#[tokio::test(flavor = "local")]
async fn dual_close_blocks_next_http_message_after_declared_body() {
    let mut input = BytesMut::from(
        "POST /first HTTP/1.1\r\nHost: localhost\r\nConnection: close, upgrade\r\n\
         Upgrade: websocket\r\nContent-Length: 5\r\n\r\nhello\
         GET /second HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    let mut codec = Codec::default();
    assert!(matches!(
        codec.decode(&mut input).unwrap().unwrap(),
        Message::Item(_)
    ));
    assert!(matches!(
        codec.decode(&mut input).unwrap().unwrap(),
        Message::Chunk(Some(_))
    ));
    assert!(matches!(
        codec.decode(&mut input).unwrap().unwrap(),
        Message::Chunk(None)
    ));
    assert!(codec.decode(&mut input).unwrap().is_none());
    assert!(input.starts_with(b"GET /second "));
}
