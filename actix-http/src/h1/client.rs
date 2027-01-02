use std::{fmt, io};

use bitflags::bitflags;
use bytes::{Bytes, BytesMut};
use http::{Method, StatusCode, Version};
use tokio_util::codec::{Decoder, Encoder};

use super::{
    decoder::{self, PayloadDecoder, PayloadItem, PayloadType},
    encoder, reserve_readbuf, Message, MessageType,
};
use crate::{
    body::BodySize,
    error::{ParseError, PayloadError},
    ConnectionType, RequestHeadType, ResponseHead, ServiceConfig,
};

bitflags! {
    #[derive(Debug, Clone, Copy)]
    struct Flags: u8 {
        const HEAD               = 0b0000_0001;
        const CONNECT            = 0b0000_0010;
        const KEEP_ALIVE_ENABLED = 0b0000_1000;
        const STREAM             = 0b0001_0000;
        const UPGRADE            = 0b0010_0000;
    }
}

/// HTTP/1 Codec
pub struct ClientCodec {
    inner: ClientCodecInner,
}

/// HTTP/1 Payload Codec
pub struct ClientPayloadCodec {
    inner: ClientCodecInner,
}

struct ClientCodecInner {
    config: ServiceConfig,
    decoder: decoder::MessageDecoder<ResponseHead>,
    payload: Option<PayloadDecoder>,
    version: Version,
    conn_type: ConnectionType,

    // encoder part
    flags: Flags,
    encoder: encoder::MessageEncoder<RequestHeadType>,
}

impl Default for ClientCodec {
    fn default() -> Self {
        ClientCodec::new(ServiceConfig::default())
    }
}

impl fmt::Debug for ClientCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("h1::ClientCodec")
            .field("flags", &self.inner.flags)
            .finish_non_exhaustive()
    }
}

impl ClientCodec {
    /// Create HTTP/1 codec.
    ///
    /// `keepalive_enabled` how response `connection` header get generated.
    pub fn new(config: ServiceConfig) -> Self {
        let flags = if config.keep_alive().enabled() {
            Flags::KEEP_ALIVE_ENABLED
        } else {
            Flags::empty()
        };

        ClientCodec {
            inner: ClientCodecInner {
                config,
                decoder: decoder::MessageDecoder::default(),
                payload: None,
                version: Version::HTTP_11,
                conn_type: ConnectionType::Close,

                flags,
                encoder: encoder::MessageEncoder::default(),
            },
        }
    }

    /// Whether the request asks to upgrade or the response accepts a protocol switch.
    pub fn upgrade(&self) -> bool {
        self.inner.flags.contains(Flags::UPGRADE)
    }

    /// Check if last response is keep-alive
    pub fn keep_alive(&self) -> bool {
        self.inner.conn_type == ConnectionType::KeepAlive
    }

    /// Returns the message type of the current response.
    pub fn message_type(&self) -> MessageType {
        if self.inner.flags.contains(Flags::STREAM) {
            MessageType::Stream
        } else if self.inner.payload.is_none() {
            MessageType::None
        } else {
            MessageType::Payload
        }
    }

    /// Convert message codec to a payload codec
    pub fn into_payload_codec(self) -> ClientPayloadCodec {
        ClientPayloadCodec { inner: self.inner }
    }
}

impl ClientPayloadCodec {
    /// Check if last response is keep-alive
    pub fn keep_alive(&self) -> bool {
        self.inner.conn_type == ConnectionType::KeepAlive
    }

    /// Transform payload codec to a message codec
    pub fn into_message_codec(self) -> ClientCodec {
        ClientCodec { inner: self.inner }
    }
}

impl Decoder for ClientCodec {
    type Item = ResponseHead;
    type Error = ParseError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        debug_assert!(
            self.inner.payload.is_none(),
            "Payload decoder should not be set"
        );

        if let Some((req, payload)) = self.inner.decoder.decode(src)? {
            if let Some(conn_type) = req.conn_type() {
                // do not use peer's keep-alive
                self.inner.conn_type = if conn_type == ConnectionType::KeepAlive {
                    self.inner.conn_type
                } else {
                    conn_type
                };
            }

            self.inner.flags.remove(Flags::STREAM);

            let switching = req.status == StatusCode::SWITCHING_PROTOCOLS;
            if switching || !req.status.is_informational() {
                self.inner.flags.set(
                    Flags::UPGRADE,
                    switching && req.upgrade_intent() && matches!(&payload, PayloadType::Stream(_)),
                );
            }
            if switching && self.inner.conn_type == ConnectionType::KeepAlive {
                self.inner.conn_type = ConnectionType::Close;
            }

            if self.inner.flags.contains(Flags::CONNECT) && req.status.is_success() {
                // RFC 9112 §6.3: the tunnel starts right after the headers. Its bytes are
                // not a body, and the connection cannot go back to the pool.
                self.inner.payload = None;
                self.inner.conn_type = ConnectionType::Close;
            } else if !self.inner.flags.contains(Flags::HEAD) {
                match payload {
                    PayloadType::None => self.inner.payload = None,
                    PayloadType::Payload(pl) => {
                        // a body that ends at connection close leaves nothing to reuse
                        if pl.is_close_delimited() {
                            self.inner.conn_type = ConnectionType::Close;
                        }
                        self.inner.payload = Some(pl);
                    }
                    PayloadType::Stream(pl) => {
                        self.inner.payload = Some(pl);
                        self.inner.flags.insert(Flags::STREAM);
                    }
                }
            } else {
                self.inner.payload = None;
            }
            reserve_readbuf(src);
            Ok(Some(req))
        } else {
            Ok(None)
        }
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match self.decode(src)? {
            None if !src.is_empty() => Err(ParseError::Incomplete),
            head => Ok(head),
        }
    }
}

impl Decoder for ClientPayloadCodec {
    type Item = Option<Bytes>;
    type Error = PayloadError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        debug_assert!(
            self.inner.payload.is_some(),
            "Payload decoder is not specified"
        );

        Ok(match self.inner.payload.as_mut().unwrap().decode(src)? {
            Some(PayloadItem::Chunk(chunk)) => {
                reserve_readbuf(src);
                Some(Some(chunk))
            }
            Some(PayloadItem::Eof) => {
                self.inner.payload.take();
                Some(None)
            }
            None => None,
        })
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if self.inner.payload.is_none() {
            return Ok(None);
        }

        if let Some(frame) = self.decode(src)? {
            return Ok(Some(frame));
        }

        // The read buffer is empty. A length or chunked body that has not
        // finished is a truncated response, not a clean end of stream.
        // RFC 9112 §6.3 item 6.
        if self
            .inner
            .payload
            .as_ref()
            .is_some_and(PayloadDecoder::expects_more)
        {
            Err(PayloadError::Incomplete(None))
        } else {
            self.inner.payload.take();
            Ok(None)
        }
    }
}

impl Encoder<Message<(RequestHeadType, BodySize)>> for ClientCodec {
    type Error = io::Error;

    fn encode(
        &mut self,
        item: Message<(RequestHeadType, BodySize)>,
        dst: &mut BytesMut,
    ) -> Result<(), Self::Error> {
        match item {
            Message::Item((mut head, length)) => {
                let inner = &mut self.inner;
                inner.version = head.as_ref().version;
                inner
                    .flags
                    .set(Flags::HEAD, head.as_ref().method == Method::HEAD);
                inner
                    .flags
                    .set(Flags::CONNECT, head.as_ref().method == Method::CONNECT);

                // connection status
                inner.conn_type = match head.as_ref().connection_type() {
                    ConnectionType::KeepAlive => {
                        if inner.flags.contains(Flags::KEEP_ALIVE_ENABLED) {
                            ConnectionType::KeepAlive
                        } else {
                            ConnectionType::Close
                        }
                    }
                    ConnectionType::Upgrade => ConnectionType::Upgrade,
                    ConnectionType::Close => ConnectionType::Close,
                };

                inner
                    .flags
                    .set(Flags::UPGRADE, inner.conn_type == ConnectionType::Upgrade);

                inner.encoder.encode(
                    dst,
                    &mut head,
                    false,
                    false,
                    inner.version,
                    length,
                    inner.conn_type,
                    &inner.config,
                )?;
            }
            Message::Chunk(Some(bytes)) => {
                // The chunked encoder treats an empty slice as EOF.
                if !bytes.is_empty() {
                    self.inner.encoder.encode_chunk(bytes.as_ref(), dst)?;
                }
            }
            Message::Chunk(None) => {
                self.inner.encoder.encode_eof(dst)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bytes::BytesMut;

    use super::*;
    use crate::RequestHead;

    #[tokio::test(flavor = "local")]
    async fn empty_chunk_does_not_end_chunked_request() {
        let mut codec = ClientCodec::default();
        let mut buf = BytesMut::new();
        let mut head = RequestHead::default();
        head.method = Method::POST;

        codec
            .encode(Message::Item((head.into(), BodySize::Stream)), &mut buf)
            .unwrap();
        buf.clear();

        for chunk in [Bytes::from("ab"), Bytes::new(), Bytes::from("cd")] {
            codec.encode(Message::Chunk(Some(chunk)), &mut buf).unwrap();
        }

        codec.encode(Message::Chunk(None), &mut buf).unwrap();

        assert_eq!(buf, "2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n");
    }

    fn codec_after_request(method: Method) -> ClientCodec {
        let mut codec = ClientCodec::default();
        let mut head = crate::RequestHead::default();
        head.method = method;

        codec
            .encode(
                Message::Item((RequestHeadType::Owned(head), BodySize::None)),
                &mut BytesMut::new(),
            )
            .unwrap();
        assert!(codec.keep_alive());

        codec
    }

    fn payload_after(response: &[u8]) -> (ClientPayloadCodec, BytesMut) {
        let mut codec = ClientCodec::default();
        let mut buf = BytesMut::from(response);
        codec.decode(&mut buf).unwrap().expect("response head");
        (codec.into_payload_codec(), buf)
    }

    #[tokio::test(flavor = "local")]
    async fn message_type_after_upgrade() {
        for (response, expected) in [
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
                MessageType::Payload,
            ),
            ("HTTP/1.1 204 No Content\r\n\r\n", MessageType::None),
        ] {
            let mut codec = ClientCodec::default();
            let mut buf = BytesMut::from(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\n",
            );
            codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(codec.message_type(), MessageType::Stream);

            let mut payload = codec.into_payload_codec();
            assert!(payload.decode_eof(&mut buf).unwrap().is_none());

            let mut codec = payload.into_message_codec();
            buf.extend_from_slice(response.as_bytes());
            codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(codec.message_type(), expected);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn response_rejects_oversized_header_name() {
        let mut codec = ClientCodec::default();
        let mut buf = BytesMut::from("HTTP/1.1 200 OK\r\n");
        buf.resize(buf.len() + 65_536, b'a');
        buf.extend_from_slice(b": x\r\n\r\n");

        assert!(matches!(codec.decode(&mut buf), Err(ParseError::Header)));
    }

    #[tokio::test(flavor = "local")]
    async fn response_head_eof_before_blank_line_is_incomplete() {
        let mut codec = ClientCodec::default();
        let mut buf = BytesMut::from("HTTP/1.1 301 Moved Permanently\r\nLocation: /new\r\n");

        assert!(codec.decode(&mut buf).unwrap().is_none());

        let err = codec.decode_eof(&mut buf).unwrap_err();
        assert!(matches!(err, ParseError::Incomplete), "{err:?}");
    }

    #[tokio::test(flavor = "local")]
    async fn response_head_eof_after_blank_line_is_complete() {
        let mut codec = ClientCodec::default();
        let mut buf = BytesMut::from(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: /new\r\nContent-Length: 0\r\n\r\n",
        );

        let head = codec.decode_eof(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, http::StatusCode::MOVED_PERMANENTLY);
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn http11_response_without_length_reads_until_close() {
        let mut codec = codec_after_request(Method::GET);
        let mut buf = BytesMut::from("HTTP/1.1 200 OK\r\n\r\n");

        codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(codec.message_type(), MessageType::Payload);

        let mut codec = codec.into_payload_codec();
        assert!(!codec.keep_alive());

        for part in [b"hel".as_slice(), b"lo"] {
            assert!(codec.decode(&mut buf).unwrap().is_none());
            buf.extend_from_slice(part);

            let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
            assert_eq!(&chunk[..], part);
        }

        assert!(codec.decode(&mut buf).unwrap().is_none());
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn http10_response_closes_unless_keep_alive_is_explicit() {
        for (connection, keep_alive) in [("", false), ("Connection: keep-alive\r\n", true)] {
            let mut codec = codec_after_request(Method::GET);
            let mut buf = BytesMut::from(
                format!("HTTP/1.0 200 OK\r\n{connection}Content-Length: 0\r\n\r\n").as_str(),
            );

            codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(codec.message_type(), MessageType::None);
            assert_eq!(codec.keep_alive(), keep_alive, "{connection:?}");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn connect_success_starts_tunnel_after_headers() {
        let mut codec = codec_after_request(Method::CONNECT);
        let mut buf = BytesMut::from("HTTP/1.1 200 Connection Established\r\n\r\ntunnel");

        let head = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, http::StatusCode::OK);
        assert_eq!(codec.message_type(), MessageType::None);
        assert!(!codec.keep_alive());
        assert_eq!(&buf[..], b"tunnel");
    }

    #[tokio::test(flavor = "local")]
    async fn connect_failure_keeps_body_framing() {
        let mut codec = codec_after_request(Method::CONNECT);
        let mut buf = BytesMut::from(
            "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 4\r\n\r\ndeny",
        );

        codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(codec.message_type(), MessageType::Payload);
        assert!(codec.keep_alive());

        let mut codec = codec.into_payload_codec();
        let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"deny");
    }

    #[tokio::test(flavor = "local")]
    async fn head_response_without_length_keeps_connection() {
        let mut codec = codec_after_request(Method::HEAD);
        let mut buf = BytesMut::from("HTTP/1.1 200 OK\r\n\r\n");

        codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(codec.message_type(), MessageType::None);
        assert!(codec.keep_alive());
    }

    #[tokio::test(flavor = "local")]
    async fn content_length_eof_is_incomplete() {
        let (mut codec, mut buf) = payload_after(
            b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npartial",
        );
        let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"partial");
        assert!(buf.is_empty());

        let err = codec.decode_eof(&mut buf).unwrap_err();
        assert!(matches!(err, PayloadError::Incomplete(None)));
    }

    #[tokio::test(flavor = "local")]
    async fn content_length_exact_eof_is_complete() {
        let (mut codec, mut buf) =
            payload_after(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndata");
        let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"data");

        assert!(codec.decode_eof(&mut buf).unwrap().unwrap().is_none());
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn content_length_eof_before_any_body_is_incomplete() {
        let (mut codec, mut buf) = payload_after(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n");
        assert!(buf.is_empty());

        let err = codec.decode_eof(&mut buf).unwrap_err();
        assert!(matches!(err, PayloadError::Incomplete(None)));
    }

    #[tokio::test(flavor = "local")]
    async fn http10_close_completes_the_body() {
        let (mut codec, mut buf) = payload_after(b"HTTP/1.0 200 OK\r\n\r\nwelcome!");
        let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"welcome!");

        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn chunked_eof_before_terminator_is_incomplete() {
        let (mut codec, mut buf) =
            payload_after(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello");
        let chunk = codec.decode(&mut buf).unwrap().unwrap().unwrap();
        assert_eq!(&chunk[..], b"hello");

        let err = codec.decode_eof(&mut buf).unwrap_err();
        assert!(matches!(err, PayloadError::Incomplete(None)));
    }

    #[tokio::test(flavor = "local")]
    async fn chunked_terminator_then_eof_is_complete() {
        let (mut codec, mut buf) =
            payload_after(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n");

        let done = codec.decode(&mut buf).unwrap().expect("chunked end");
        assert!(done.is_none());
        assert!(codec.decode_eof(&mut buf).unwrap().is_none());
    }
}
