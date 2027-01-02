use std::{fmt, io};

use bitflags::bitflags;
use bytes::BytesMut;
use http::{Method, Version};
use tokio_util::codec::{Decoder, Encoder};

use super::{
    decoder::{self, PayloadDecoder, PayloadItem, PayloadType},
    encoder, Message, MessageType,
};
use crate::{
    body::BodySize, error::ParseError, ConnectionType, Request, Response, ServiceConfig, StatusCode,
};

bitflags! {
    #[derive(Debug, Clone, Copy)]
    struct Flags: u8 {
        const HEAD               = 0b0000_0001;
        const KEEP_ALIVE_ENABLED = 0b0000_0010;
        const STREAM             = 0b0000_0100;
        const UPGRADE_INTENT     = 0b0000_1000;
        const CLOSE_UPGRADE      = 0b0001_0000;
    }
}

/// HTTP/1 Codec
pub struct Codec {
    config: ServiceConfig,
    decoder: decoder::MessageDecoder<Request>,
    payload: Option<PayloadDecoder>,
    version: Version,
    conn_type: ConnectionType,
    closing_upgrade_context: Option<ResponseContext>,

    // encoder part
    flags: Flags,
    pub(in crate::h1) encoder: encoder::MessageEncoder<Response<()>>,
}

/// Incoming head state also used by the encoder while an HTTP response is being written.
#[derive(Clone, Copy)]
pub(super) struct ResponseContext {
    version: Version,
    conn_type: ConnectionType,
    flags: Flags,
}

impl Default for Codec {
    fn default() -> Self {
        Codec::new(ServiceConfig::default())
    }
}

impl fmt::Debug for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("h1::Codec")
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

impl Codec {
    /// Create HTTP/1 codec.
    ///
    /// `keepalive_enabled` how response `connection` header get generated.
    pub fn new(config: ServiceConfig) -> Self {
        let flags = if config.keep_alive().enabled() {
            Flags::KEEP_ALIVE_ENABLED
        } else {
            Flags::empty()
        };

        Codec {
            config,
            flags,
            decoder: decoder::MessageDecoder::default(),
            payload: None,
            version: Version::HTTP_11,
            conn_type: ConnectionType::Close,
            closing_upgrade_context: None,
            encoder: encoder::MessageEncoder::default(),
        }
    }

    /// Whether a request has upgrade intent or its protocol switch has been accepted.
    #[inline]
    pub fn upgrade(&self) -> bool {
        self.flags.contains(Flags::UPGRADE_INTENT) || self.conn_type == ConnectionType::Upgrade
    }

    pub(super) fn has_close_upgrade_intent(&self) -> bool {
        self.flags
            .contains(Flags::CLOSE_UPGRADE | Flags::UPGRADE_INTENT)
    }

    /// Check if last response is keep-alive.
    #[inline]
    pub fn keep_alive(&self) -> bool {
        self.conn_type == ConnectionType::KeepAlive
    }

    pub(super) fn http_input_closed(&self) -> bool {
        self.payload.is_none() && self.closing_upgrade_context.is_some()
    }

    pub(super) fn response_context(&self) -> ResponseContext {
        ResponseContext {
            version: self.version,
            conn_type: self.conn_type,
            flags: self.flags,
        }
    }

    pub(super) fn restore_response_context(&mut self, context: ResponseContext) {
        self.version = context.version;
        self.conn_type = context.conn_type;
        self.flags = context.flags;
    }

    /// A queued closing upgrade belongs to the later request, not earlier HTTP responses.
    pub(super) fn restore_closing_upgrade_context(&mut self, req: &Request) {
        let head = req.head();
        if head.connection_type() == ConnectionType::Close && head.upgrade_intent() {
            if let Some(context) = self.closing_upgrade_context {
                self.restore_response_context(context);
            }
        }
    }

    /// Check if keep-alive enabled on server level.
    #[inline]
    pub fn keep_alive_enabled(&self) -> bool {
        self.flags.contains(Flags::KEEP_ALIVE_ENABLED)
    }

    /// Check last request's message type.
    #[inline]
    pub fn message_type(&self) -> MessageType {
        if self.flags.contains(Flags::STREAM) {
            MessageType::Stream
        } else if self.payload.is_none() {
            MessageType::None
        } else {
            MessageType::Payload
        }
    }

    #[inline]
    pub fn config(&self) -> &ServiceConfig {
        &self.config
    }
}

impl Decoder for Codec {
    type Item = Message<Request>;
    type Error = ParseError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if let Some(ref mut payload) = self.payload {
            Ok(match payload.decode(src)? {
                Some(PayloadItem::Chunk(chunk)) => Some(Message::Chunk(Some(chunk))),
                Some(PayloadItem::Eof) => {
                    self.payload.take();
                    Some(Message::Chunk(None))
                }
                None => None,
            })
        } else if self.http_input_closed() {
            // A closing upgrade request ends this connection's HTTP request sequence.
            // A rejected request must not consume another HTTP message; an accepted upgrade
            // moves the connection and any remaining bytes to the new protocol.
            Ok(None)
        } else if let Some((req, payload)) = self.decoder.decode(src)? {
            let head = req.head();
            self.flags.set(Flags::HEAD, head.method == Method::HEAD);
            self.version = head.version;
            self.conn_type = head.connection_type();
            let upgrade = head.upgrade_intent();
            self.flags.set(Flags::UPGRADE_INTENT, upgrade);
            self.flags.set(
                Flags::CLOSE_UPGRADE,
                upgrade && self.conn_type == ConnectionType::Close,
            );

            if self.conn_type == ConnectionType::KeepAlive
                && !self.flags.contains(Flags::KEEP_ALIVE_ENABLED)
            {
                self.conn_type = ConnectionType::Close
            }

            match payload {
                PayloadType::None => self.payload = None,
                PayloadType::Payload(pl) => self.payload = Some(pl),
                PayloadType::Stream(pl) => {
                    self.payload = Some(pl);
                    self.flags.insert(Flags::STREAM);
                }
            }
            if self.has_close_upgrade_intent() {
                self.closing_upgrade_context = Some(self.response_context());
            }

            Ok(Some(Message::Item(req)))
        } else {
            Ok(None)
        }
    }
}

impl Encoder<Message<(Response<()>, BodySize)>> for Codec {
    type Error = io::Error;

    fn encode(
        &mut self,
        item: Message<(Response<()>, BodySize)>,
        dst: &mut BytesMut,
    ) -> Result<(), Self::Error> {
        match item {
            Message::Item((mut res, length)) => {
                // set response version
                res.head_mut().version = self.version;

                // A close + upgrade request can be accepted by a protocol switch. All ordinary
                // responses retain close; a final refusal is HTTP, not a raw upgrade stream.
                if self.has_close_upgrade_intent()
                    && res.status() != StatusCode::SWITCHING_PROTOCOLS
                {
                    if !res.status().is_informational() {
                        self.flags.remove(Flags::UPGRADE_INTENT | Flags::STREAM);
                    }
                } else if let Some(ct) = res.head().conn_type() {
                    if ct != ConnectionType::KeepAlive {
                        self.conn_type = ct;
                    }
                }

                // encode message
                let length = res.head().body_size(length);
                self.encoder.encode(
                    dst,
                    &mut res,
                    self.flags.contains(Flags::HEAD),
                    self.flags.contains(Flags::STREAM),
                    self.version,
                    length,
                    self.conn_type,
                    &self.config,
                )?;
            }

            Message::Chunk(Some(bytes)) => {
                self.encoder.encode_chunk(bytes.as_ref(), dst)?;
            }

            Message::Chunk(None) => {
                self.encoder.encode_eof(dst)?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        header::{HeaderValue, UPGRADE},
        HttpMessage as _, StatusCode,
    };

    #[tokio::test(flavor = "local")]
    async fn informational_responses_omit_framing_headers() {
        for code in 100..200 {
            let status = StatusCode::from_u16(code).unwrap();

            for size in [BodySize::Stream, BodySize::Sized(0)] {
                let response = Response::with_body(status, ());
                let mut output = BytesMut::new();

                Codec::default()
                    .encode(Message::Item((response, size)), &mut output)
                    .unwrap();

                let head = std::str::from_utf8(&output).unwrap().to_ascii_lowercase();
                assert!(!head.contains("\r\ncontent-length:"), "{head:?}");
                assert!(!head.contains("\r\ntransfer-encoding:"), "{head:?}");
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn upgrade_advertisement_preserves_keep_alive() {
        for (version, camel_case, connection) in [
            ("HTTP/1.1", false, "connection: upgrade\r\n"),
            ("HTTP/1.1", true, "Connection: Upgrade\r\n"),
            ("HTTP/1.0", false, "connection: keep-alive, upgrade\r\n"),
            ("HTTP/1.0", true, "Connection: keep-alive, upgrade\r\n"),
        ] {
            let mut codec = Codec::default();
            let mut request = BytesMut::from(
                format!("GET / {version}\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
                    .as_bytes(),
            );
            codec.decode(&mut request).unwrap().unwrap();

            let mut response = Response::with_body(StatusCode::OK, ());
            response.head_mut().set_camel_case_headers(camel_case);
            response
                .headers_mut()
                .insert(UPGRADE, HeaderValue::from_static("websocket"));

            let mut output = BytesMut::new();
            codec
                .encode(Message::Item((response, BodySize::Sized(0))), &mut output)
                .unwrap();
            let output = std::str::from_utf8(&output).unwrap();

            assert!(
                output.contains(connection),
                "missing {connection:?}: {output}"
            );
            assert!(codec.keep_alive());
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_http_request_chunked_payload_and_next_message() {
        let mut codec = Codec::default();

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let item = codec.decode(&mut buf).unwrap().unwrap();
        let req = item.message();

        assert_eq!(req.method(), Method::GET);
        assert!(req.chunked().unwrap());

        buf.extend(
            b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n\
               POST /test2 HTTP/1.1\r\n\
               Host: localhost\r\n\
               transfer-encoding: chunked\r\n\r\n"
                .iter(),
        );

        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"data");

        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"line");

        let msg = codec.decode(&mut buf).unwrap().unwrap();
        assert!(msg.eof());

        // decode next message
        let item = codec.decode(&mut buf).unwrap().unwrap();
        let req = item.message();
        assert_eq!(*req.method(), Method::POST);
        assert!(req.chunked().unwrap());
    }

    #[tokio::test(flavor = "local")]
    async fn request_rejects_oversized_header_name() {
        let mut codec = Codec::default();
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nHost: localhost\r\n");
        buf.resize(buf.len() + 65_536, b'a');
        buf.extend_from_slice(b": x\r\n\r\n");

        assert!(matches!(codec.decode(&mut buf), Err(ParseError::Header)));
    }

    #[tokio::test(flavor = "local")]
    async fn test_http_request_rejects_content_length_and_chunked() {
        let mut codec = Codec::default();
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\n\
             Host: localhost\r\n\
             content-length: 11\r\n\
             transfer-encoding: chunked\r\n\r\n\
             0\r\n\r\n\
             GET /test2 HTTP/1.1\r\n\
             Host: localhost\r\n\r\n",
        );

        assert!(codec.decode(&mut buf).is_err());
    }
}
