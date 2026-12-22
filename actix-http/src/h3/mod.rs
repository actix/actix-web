//! HTTP/3 protocol.
//!
//! HTTP/3 runs over QUIC, which uses UDP and always encrypts with TLS 1.3. The service in this
//! module therefore takes incoming QUIC connections from a [`quinn::Endpoint`] instead of a byte
//! stream like the HTTP/1 and HTTP/2 services do.
//!
//! This module is experimental. It is exempt from semver guarantees because it exposes [`quinn`]
//! and depends on the [`h3`](https://crates.io/crates/h3) crate, neither of which has a stable release.

use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use ::h3::{error::Code, server::RequestStream};
use actix_tls::accept::rustls_0_23::reexports::ServerConfig as RustlsServerConfig;
use bytes::{Buf as _, Bytes};
use futures_core::{ready, Stream};
pub use quinn;
use quinn::crypto::rustls::QuicServerConfig;

use crate::error::PayloadError;

mod service;

pub use self::service::{H3Service, H3ServiceHandler};

/// Interval between QUIC keep-alive packets.
///
/// This is shorter than Quinn's default idle timeout of 30 seconds, so a connection stays open
/// while a handler takes a long time to respond, but is still dropped if the peer disappears.
const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Creates a QUIC server config for HTTP/3 from a Rustls v0.23 config.
///
/// The ALPN protocols in `config` are replaced with "h3". TLS early data (0-RTT) is disabled
/// because an attacker can replay it.
///
/// # Errors
///
/// Returns an error if the crypto provider in `config` does not support the
/// `TLS13_AES_128_GCM_SHA256` cipher suite, which QUIC requires.
pub fn server_config(mut config: RustlsServerConfig) -> io::Result<quinn::ServerConfig> {
    config.alpn_protocols = vec![b"h3".to_vec()];
    config.max_early_data_size = 0;

    let crypto = QuicServerConfig::try_from(config)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(QUIC_KEEP_ALIVE_INTERVAL));

    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport));

    Ok(config)
}

/// HTTP/3 request body stream.
struct Payload {
    stream: RequestStream<h3_quinn::RecvStream, Bytes>,

    /// Number of bytes left to receive according to the `Content-Length` header, if present.
    remaining: Option<u64>,

    /// True when the stream has ended or failed.
    done: bool,
}

impl Payload {
    fn new(
        stream: RequestStream<h3_quinn::RecvStream, Bytes>,
        content_length: Option<u64>,
    ) -> Self {
        Self {
            stream,
            remaining: content_length,
            done: false,
        }
    }
}

impl Stream for Payload {
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        if this.done {
            return Poll::Ready(None);
        }

        let err = match ready!(this.stream.poll_recv_data(cx)) {
            Ok(Some(mut buf)) => {
                let chunk = buf.copy_to_bytes(buf.remaining());

                // A body that does not match `Content-Length` is malformed.
                // See https://www.rfc-editor.org/info/rfc9114/#section-4.1.2
                match &mut this.remaining {
                    None => return Poll::Ready(Some(Ok(chunk))),
                    Some(remaining) => match remaining.checked_sub(chunk.len() as u64) {
                        Some(left) => {
                            *remaining = left;
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        None => PayloadError::Io(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Request body is longer than its Content-Length",
                        )),
                    },
                }
            }

            Ok(None) => {
                this.done = true;

                return Poll::Ready(match this.remaining {
                    None | Some(0) => None,
                    Some(_) => Some(Err(PayloadError::Incomplete(None))),
                });
            }

            Err(err) => PayloadError::Io(io::Error::other(err)),
        };

        this.done = true;
        this.stream.stop_sending(Code::H3_MESSAGE_ERROR);
        Poll::Ready(Some(Err(err)))
    }
}

impl Drop for Payload {
    fn drop(&mut self) {
        if !self.done {
            // Tell the client that the rest of the body is not needed.
            // See https://www.rfc-editor.org/info/rfc9114/#section-4.1
            self.stream.stop_sending(Code::H3_NO_ERROR);
        }
    }
}
