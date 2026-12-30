use std::cmp;

use bitflags::bitflags;
use bytes::{Buf as _, Bytes, BytesMut};
use bytestring::ByteString;
use tokio_util::codec::{Decoder, Encoder};

use super::{
    frame::{Parser, MAX_CONTROL_FRAME_PAYLOAD},
    proto::{CloseReason, OpCode},
    ProtocolError,
};

/// A WebSocket message.
#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// Text message.
    Text(ByteString),

    /// Binary message.
    Binary(Bytes),

    /// Continuation.
    Continuation(Item),

    /// Ping message.
    Ping(Bytes),

    /// Pong message.
    Pong(Bytes),

    /// Close message with optional reason.
    Close(Option<CloseReason>),

    /// No-op. Useful for low-level services.
    Nop,
}

/// A WebSocket frame.
#[derive(Debug, PartialEq, Eq)]
pub enum Frame {
    /// Text frame. Note that the codec does not validate UTF-8 encoding.
    Text(Bytes),

    /// Binary frame.
    Binary(Bytes),

    /// Continuation.
    Continuation(Item),

    /// Ping message.
    Ping(Bytes),

    /// Pong message.
    Pong(Bytes),

    /// Close message with optional reason.
    Close(Option<CloseReason>),
}

/// A WebSocket continuation item.
#[derive(Debug, PartialEq, Eq)]
pub enum Item {
    FirstText(Bytes),
    FirstBinary(Bytes),
    Continue(Bytes),
    Last(Bytes),
}

/// WebSocket protocol codec.
#[derive(Debug, Clone)]
pub struct Codec {
    flags: Flags,
    max_size: usize,
    /// Payload bytes of a rejected oversized frame still to be skipped.
    discard: usize,
}

bitflags! {
    #[derive(Debug, Clone, Copy)]
    struct Flags: u8 {
        const SERVER         = 0b0000_0001;
        const CONTINUATION   = 0b0000_0010;
        const W_CONTINUATION = 0b0000_0100;
    }
}

/// Default maximum frame payload size (1 MiB).
pub const DEFAULT_MAX_FRAME_SIZE: usize = 1024 * 1024;

impl Codec {
    /// Create new WebSocket frames decoder.
    pub const fn new() -> Codec {
        Codec {
            max_size: DEFAULT_MAX_FRAME_SIZE,
            flags: Flags::SERVER,
            discard: 0,
        }
    }

    /// Sets the maximum payload size of an incoming WebSocket frame, in bytes.
    ///
    /// The default limit is 1 MiB.
    #[must_use = "This returns the a new Codec, without modifying the original."]
    pub fn max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    /// Set decoder to client mode.
    ///
    /// By default decoder works in server mode.
    #[must_use = "This returns the a new Codec, without modifying the original."]
    pub fn client_mode(mut self) -> Self {
        self.flags.remove(Flags::SERVER);
        self
    }
}

impl Default for Codec {
    fn default() -> Self {
        Self::new()
    }
}

impl Encoder<Message> for Codec {
    type Error = ProtocolError;

    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        match item {
            Message::Text(_) | Message::Binary(_) if self.flags.contains(Flags::W_CONTINUATION) => {
                return Err(ProtocolError::ContinuationStarted);
            }
            Message::Text(txt) => Parser::write_message(
                dst,
                txt,
                OpCode::Text,
                true,
                !self.flags.contains(Flags::SERVER),
            ),
            Message::Binary(bin) => Parser::write_message(
                dst,
                bin,
                OpCode::Binary,
                true,
                !self.flags.contains(Flags::SERVER),
            ),
            Message::Ping(data) | Message::Pong(data) if data.len() > MAX_CONTROL_FRAME_PAYLOAD => {
                return Err(ProtocolError::InvalidLength(data.len()));
            }
            Message::Ping(txt) => Parser::write_message(
                dst,
                txt,
                OpCode::Ping,
                true,
                !self.flags.contains(Flags::SERVER),
            ),
            Message::Pong(txt) => Parser::write_message(
                dst,
                txt,
                OpCode::Pong,
                true,
                !self.flags.contains(Flags::SERVER),
            ),
            Message::Close(reason) => {
                if let Some(reason) = &reason {
                    // The payload includes the two-byte status code (RFC 6455 §5.5.1).
                    let len = 2 + reason.description.as_ref().map_or(0, String::len);
                    if len > MAX_CONTROL_FRAME_PAYLOAD {
                        return Err(ProtocolError::InvalidLength(len));
                    }
                }

                Parser::write_close(dst, reason, !self.flags.contains(Flags::SERVER))
            }
            Message::Continuation(cont) => match cont {
                Item::FirstText(data) => {
                    if self.flags.contains(Flags::W_CONTINUATION) {
                        return Err(ProtocolError::ContinuationStarted);
                    } else {
                        self.flags.insert(Flags::W_CONTINUATION);
                        Parser::write_message(
                            dst,
                            &data[..],
                            OpCode::Text,
                            false,
                            !self.flags.contains(Flags::SERVER),
                        )
                    }
                }
                Item::FirstBinary(data) => {
                    if self.flags.contains(Flags::W_CONTINUATION) {
                        return Err(ProtocolError::ContinuationStarted);
                    } else {
                        self.flags.insert(Flags::W_CONTINUATION);
                        Parser::write_message(
                            dst,
                            &data[..],
                            OpCode::Binary,
                            false,
                            !self.flags.contains(Flags::SERVER),
                        )
                    }
                }
                Item::Continue(data) => {
                    if self.flags.contains(Flags::W_CONTINUATION) {
                        Parser::write_message(
                            dst,
                            &data[..],
                            OpCode::Continue,
                            false,
                            !self.flags.contains(Flags::SERVER),
                        )
                    } else {
                        return Err(ProtocolError::ContinuationNotStarted);
                    }
                }
                Item::Last(data) => {
                    if self.flags.contains(Flags::W_CONTINUATION) {
                        self.flags.remove(Flags::W_CONTINUATION);
                        Parser::write_message(
                            dst,
                            &data[..],
                            OpCode::Continue,
                            true,
                            !self.flags.contains(Flags::SERVER),
                        )
                    } else {
                        return Err(ProtocolError::ContinuationNotStarted);
                    }
                }
            },
            Message::Nop => {}
        }
        Ok(())
    }
}

impl Decoder for Codec {
    type Item = Frame;
    type Error = ProtocolError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if self.discard > 0 {
            let n = cmp::min(self.discard, src.len());
            src.advance(n);
            self.discard -= n;
            if self.discard > 0 {
                return Ok(None);
            }
        }

        let Some((finished, opcode, payload)) = Parser::parse_inner(
            src,
            self.flags.contains(Flags::SERVER),
            self.max_size,
            Some(&mut self.discard),
        )?
        else {
            return Ok(None);
        };

        if !finished {
            return match opcode {
                // Continuation frames are exposed individually; aggregation is handled downstream.
                OpCode::Continue => {
                    if self.flags.contains(Flags::CONTINUATION) {
                        Ok(Some(Frame::Continuation(Item::Continue(
                            payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                        ))))
                    } else {
                        Err(ProtocolError::ContinuationNotStarted)
                    }
                }
                OpCode::Binary => {
                    if !self.flags.contains(Flags::CONTINUATION) {
                        self.flags.insert(Flags::CONTINUATION);
                        Ok(Some(Frame::Continuation(Item::FirstBinary(
                            payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                        ))))
                    } else {
                        Err(ProtocolError::ContinuationStarted)
                    }
                }
                OpCode::Text => {
                    if !self.flags.contains(Flags::CONTINUATION) {
                        self.flags.insert(Flags::CONTINUATION);
                        Ok(Some(Frame::Continuation(Item::FirstText(
                            payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                        ))))
                    } else {
                        Err(ProtocolError::ContinuationStarted)
                    }
                }
                _ => {
                    tracing::error!("Unfinished fragment {opcode:?}");
                    Err(ProtocolError::ContinuationFragment(opcode))
                }
            };
        }

        match opcode {
            OpCode::Continue => {
                if self.flags.contains(Flags::CONTINUATION) {
                    self.flags.remove(Flags::CONTINUATION);
                    Ok(Some(Frame::Continuation(Item::Last(
                        payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                    ))))
                } else {
                    Err(ProtocolError::ContinuationNotStarted)
                }
            }
            OpCode::Bad => Err(ProtocolError::BadOpCode),
            OpCode::Close => {
                if let Some(ref pl) = payload {
                    let close_reason = Parser::try_parse_close_payload(pl)?;
                    Ok(Some(Frame::Close(close_reason)))
                } else {
                    Ok(Some(Frame::Close(None)))
                }
            }
            OpCode::Ping => Ok(Some(Frame::Ping(
                payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
            ))),
            OpCode::Pong => Ok(Some(Frame::Pong(
                payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
            ))),
            OpCode::Binary => {
                if self.flags.contains(Flags::CONTINUATION) {
                    Err(ProtocolError::ContinuationStarted)
                } else {
                    Ok(Some(Frame::Binary(
                        payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                    )))
                }
            }
            OpCode::Text => {
                if self.flags.contains(Flags::CONTINUATION) {
                    Err(ProtocolError::ContinuationStarted)
                } else {
                    Ok(Some(Frame::Text(
                        payload.map(|pl| pl.freeze()).unwrap_or_else(Bytes::new),
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws::CloseCode;

    #[test]
    fn control_frames_round_trip_at_payload_limit() {
        let reason = CloseReason::from((CloseCode::Normal, "x".repeat(123)));
        let payload = Bytes::from(vec![0; 125]);

        for (message, expected) in [
            (
                Message::Close(Some(reason.clone())),
                Frame::Close(Some(reason)),
            ),
            (Message::Ping(payload.clone()), Frame::Ping(payload.clone())),
            (Message::Pong(payload.clone()), Frame::Pong(payload)),
        ] {
            let mut buf = BytesMut::new();
            Codec::new().encode(message, &mut buf).unwrap();

            assert_eq!(
                Codec::new().client_mode().decode(&mut buf).unwrap(),
                Some(expected)
            );
        }
    }

    #[test]
    fn rejects_oversized_control_frames_before_writing() {
        for message in [
            Message::Close(Some((CloseCode::Normal, "x".repeat(124)).into())),
            Message::Close(Some((CloseCode::Normal, "é".repeat(62)).into())),
            Message::Ping(Bytes::from(vec![0; 126])),
            Message::Pong(Bytes::from(vec![0; 126])),
        ] {
            let mut buf = BytesMut::from(&b"pending"[..]);

            assert!(matches!(
                Codec::new().encode(message, &mut buf),
                Err(ProtocolError::InvalidLength(126))
            ));
            assert_eq!(&buf[..], b"pending");
        }
    }

    #[test]
    fn rejects_frame_larger_than_buffer_limit() {
        let mut buf = BytesMut::with_capacity(10);
        buf.extend_from_slice(&[0x82, 127]);
        buf.extend_from_slice(&i64::MAX.to_be_bytes());

        let mut codec = Codec::new().client_mode();
        assert!(matches!(
            codec.decode(&mut buf.clone()),
            Err(ProtocolError::Overflow)
        ));

        let mut codec = Codec::new().client_mode().max_size(usize::MAX);
        assert!(matches!(
            codec.decode(&mut buf),
            Err(ProtocolError::Overflow)
        ));
    }

    #[test]
    fn oversized_frame_rejected_on_header_and_stream_recovers() {
        let mut codec = Codec::new().max_size(4).client_mode();
        // header of a binary frame announcing 1000 bytes, then only 10 payload bytes
        let mut buf = BytesMut::from(&[0x82u8, 126, 0x03, 0xE8][..]);
        buf.extend_from_slice(&[0u8; 10]);
        assert!(matches!(
            codec.decode(&mut buf),
            Err(ProtocolError::Overflow)
        ));
        assert!(buf.is_empty(), "buffered payload must be dropped");

        // rest of the oversized payload arrives in pieces and is skipped, never buffered
        for _ in 0..9 {
            buf.extend_from_slice(&[0u8; 110]);
            assert!(codec.decode(&mut buf).unwrap().is_none());
            assert!(buf.is_empty());
        }
        // all 1000 payload bytes are skipped (10 + 9 * 110); the next frame parses normally
        buf.extend_from_slice(&[0x82u8, 2, b'o', b'k']);
        assert_eq!(
            codec.decode(&mut buf).unwrap(),
            Some(Frame::Binary("ok".into()))
        );
    }
}
