//! Error and Result module

use std::{error::Error as StdError, fmt, io, str::Utf8Error, string::FromUtf8Error};

use derive_more::{Display, Error, From};
pub use http::{status::InvalidStatusCode, Error as HttpError};
use http::{uri::InvalidUri, StatusCode};

use crate::{body::BoxBody, Response};

pub struct Error {
    inner: Box<ErrorInner>,
}

pub(crate) struct ErrorInner {
    #[allow(dead_code)]
    kind: Kind,
    cause: Option<Box<dyn StdError>>,
}

impl Error {
    fn new(kind: Kind) -> Self {
        Self {
            inner: Box::new(ErrorInner { kind, cause: None }),
        }
    }

    pub(crate) fn with_cause(mut self, cause: impl Into<Box<dyn StdError>>) -> Self {
        self.inner.cause = Some(cause.into());
        self
    }

    pub(crate) fn new_http() -> Self {
        Self::new(Kind::Http)
    }

    pub(crate) fn new_parse() -> Self {
        Self::new(Kind::Parse)
    }

    pub(crate) fn new_payload() -> Self {
        Self::new(Kind::Payload)
    }

    pub(crate) fn new_body() -> Self {
        Self::new(Kind::Body)
    }

    pub(crate) fn new_send_response() -> Self {
        Self::new(Kind::SendResponse)
    }

    #[allow(unused)] // available for future use
    pub(crate) fn new_io() -> Self {
        Self::new(Kind::Io)
    }

    #[allow(unused)] // used in encoder behind feature flag so ignore unused warning
    pub(crate) fn new_encoder() -> Self {
        Self::new(Kind::Encoder)
    }

    #[allow(unused)] // used with `ws` feature flag
    pub(crate) fn new_ws() -> Self {
        Self::new(Kind::Ws)
    }
}

impl From<Error> for Response<BoxBody> {
    fn from(err: Error) -> Self {
        // TODO: more appropriate error status codes, usage assessment needed
        let status_code = match err.inner.kind {
            Kind::Parse => StatusCode::BAD_REQUEST,
            Kind::Payload => match err
                .source()
                .and_then(|cause| cause.downcast_ref::<PayloadError>())
            {
                Some(PayloadError::Overflow) => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::BAD_REQUEST,
            },
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };

        Response::new(status_code).set_body(BoxBody::new(err.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Display)]
pub(crate) enum Kind {
    #[display("Error processing HTTP")]
    Http,

    #[display("Error parsing HTTP message")]
    Parse,

    #[display("Request payload read error")]
    Payload,

    #[display("Response body write error")]
    Body,

    #[display("Send response error")]
    SendResponse,

    #[display("Error in WebSocket process")]
    Ws,

    #[display("Connection error")]
    Io,

    #[display("Encoder error")]
    Encoder,
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("actix_http::Error")
            .field("kind", &self.inner.kind)
            .field("cause", &self.inner.cause)
            .finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inner.cause.as_ref() {
            Some(err) => write!(f, "{}: {err}", self.inner.kind),
            None => write!(f, "{}", self.inner.kind),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.inner.cause.as_ref().map(Box::as_ref)
    }
}

impl From<std::convert::Infallible> for Error {
    fn from(err: std::convert::Infallible) -> Self {
        match err {}
    }
}

impl From<HttpError> for Error {
    fn from(err: HttpError) -> Self {
        Self::new_http().with_cause(err)
    }
}

#[cfg(feature = "ws")]
impl From<crate::ws::HandshakeError> for Error {
    fn from(err: crate::ws::HandshakeError) -> Self {
        Self::new_ws().with_cause(err)
    }
}

#[cfg(feature = "ws")]
impl From<crate::ws::ProtocolError> for Error {
    fn from(err: crate::ws::ProtocolError) -> Self {
        Self::new_ws().with_cause(err)
    }
}

/// A set of errors that can occur during parsing HTTP streams.
#[derive(Debug, Display, Error)]
#[non_exhaustive]
pub enum ParseError {
    /// An invalid `Method`, such as `GE.T`.
    #[display("Invalid method specified")]
    Method,

    /// An invalid `Uri`, such as `exam ple.domain`.
    #[display("URI error: {}", _0)]
    Uri(InvalidUri),

    /// The request target uses a form that HTTP does not allow for this request.
    #[display("Invalid request target")]
    RequestTarget,

    /// An invalid `HttpVersion`, such as `HTP/1.1`
    #[display("Invalid HTTP version specified")]
    Version,

    /// An invalid `Header`.
    #[display("Invalid Header provided")]
    Header,

    /// A message head is too large to be reasonable.
    #[display("Message head is too large")]
    TooLarge,

    /// A message reached EOF, but is not complete.
    #[display("Message is incomplete")]
    Incomplete,

    /// An invalid `Status`, such as `1337 ELITE`.
    #[display("Invalid status provided")]
    Status,

    /// A timeout occurred waiting for an IO event.
    #[allow(dead_code)]
    #[display("Timeout")]
    Timeout,

    /// An I/O error that occurred while trying to read or write to a network stream.
    #[display("I/O error: {}", _0)]
    Io(io::Error),

    /// Parsing a field as string failed.
    #[display("UTF-8 error: {}", _0)]
    Utf8(Utf8Error),
}

impl_more::impl_enum_from!(io::Error => ParseError::Io);
impl_more::impl_enum_from!(InvalidUri => ParseError::Uri);
impl_more::impl_enum_from!(Utf8Error => ParseError::Utf8);

impl From<FromUtf8Error> for ParseError {
    fn from(err: FromUtf8Error) -> ParseError {
        ParseError::Utf8(err.utf8_error())
    }
}

impl From<httparse::Error> for ParseError {
    fn from(err: httparse::Error) -> ParseError {
        match err {
            httparse::Error::HeaderName
            | httparse::Error::HeaderValue
            | httparse::Error::NewLine
            | httparse::Error::Token => ParseError::Header,
            httparse::Error::Status => ParseError::Status,
            httparse::Error::TooManyHeaders => ParseError::TooLarge,
            httparse::Error::Version => ParseError::Version,
        }
    }
}

impl From<ParseError> for Error {
    fn from(err: ParseError) -> Self {
        Self::new_parse().with_cause(err)
    }
}

impl From<ParseError> for Response<BoxBody> {
    fn from(err: ParseError) -> Self {
        Error::from(err).into()
    }
}

/// Opaque HTTP/2 protocol error produced by the `http2-next` backend.
#[cfg(feature = "http2-next")]
pub struct Http2Error {
    inner: h2_04::Error,
}

#[cfg(feature = "http2-next")]
impl Http2Error {
    #[cfg(any(not(feature = "http2"), test))]
    pub(crate) fn new(inner: h2_04::Error) -> Self {
        Self { inner }
    }

    /// Returns `true` if this error wraps an underlying I/O error.
    pub fn is_io(&self) -> bool {
        self.inner.is_io()
    }

    /// Returns a reference to the underlying I/O error, if present.
    pub fn get_io(&self) -> Option<&io::Error> {
        self.inner.get_io()
    }

    /// Returns `true` if this error resulted from a `GOAWAY` frame.
    pub fn is_go_away(&self) -> bool {
        self.inner.is_go_away()
    }

    /// Returns `true` if this error resulted from a `RST_STREAM` frame.
    pub fn is_reset(&self) -> bool {
        self.inner.is_reset()
    }

    /// Returns `true` if this error originated from the remote peer.
    pub fn is_remote(&self) -> bool {
        self.inner.is_remote()
    }

    /// Returns `true` if this error originated from the local HTTP/2 implementation.
    pub fn is_library(&self) -> bool {
        self.inner.is_library()
    }

    /// Returns the HTTP/2 error code if this error carries a reset or `GOAWAY` reason.
    pub fn reason_code(&self) -> Option<u32> {
        self.inner.reason().map(u32::from)
    }
}

#[cfg(feature = "http2-next")]
impl fmt::Debug for Http2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Http2Error").field(&self.inner).finish()
    }
}

#[cfg(feature = "http2-next")]
impl fmt::Display for Http2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.inner, f)
    }
}

#[cfg(feature = "http2-next")]
impl StdError for Http2Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.inner
            .get_io()
            .map(|err| err as &(dyn StdError + 'static))
    }
}

/// A set of errors that can occur during payload parsing.
#[derive(Debug, Display)]
#[non_exhaustive]
pub enum PayloadError {
    /// A payload reached EOF, but is not complete.
    #[display("Payload reached EOF before completing: {:?}", _0)]
    Incomplete(Option<io::Error>),

    /// Content encoding stream corruption.
    #[display("Can not decode content-encoding")]
    EncodingCorrupted,

    /// Payload reached size limit.
    #[display("Payload reached size limit")]
    Overflow,

    /// Payload length is unknown.
    #[display("Payload length is unknown")]
    UnknownLength,

    /// HTTP/2 payload error.
    #[cfg(feature = "http2")]
    #[display("{}", _0)]
    Http2Payload(::h2::Error),

    /// HTTP/2 payload error from the `http2-next` backend.
    #[cfg(feature = "http2-next")]
    #[display("{}", _0)]
    Http2(Http2Error),

    /// Generic I/O error.
    #[display("{}", _0)]
    Io(io::Error),
}

#[cfg(feature = "http2")]
impl_more::impl_enum_from!(::h2::Error => PayloadError::Http2Payload);
#[cfg(feature = "http2-next")]
impl_more::impl_enum_from!(Http2Error => PayloadError::Http2);
impl_more::impl_enum_from!(Option<io::Error> => PayloadError::Incomplete);

impl std::error::Error for PayloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PayloadError::Incomplete(None) => None,
            PayloadError::Incomplete(Some(err)) => Some(err),
            PayloadError::EncodingCorrupted => None,
            PayloadError::Overflow => None,
            PayloadError::UnknownLength => None,
            #[cfg(feature = "http2")]
            PayloadError::Http2Payload(err) => Some(err),
            #[cfg(feature = "http2-next")]
            PayloadError::Http2(err) => Some(err),
            PayloadError::Io(err) => Some(err),
        }
    }
}

impl From<io::Error> for PayloadError {
    fn from(err: io::Error) -> Self {
        PayloadError::Incomplete(Some(err))
    }
}

impl From<PayloadError> for Error {
    fn from(err: PayloadError) -> Self {
        Self::new_payload().with_cause(err)
    }
}

/// A set of errors that can occur during dispatching HTTP requests.
#[derive(Debug, Display, From)]
#[non_exhaustive]
pub enum DispatchError {
    /// Service error.
    #[display("Service error")]
    Service(Response<BoxBody>),

    /// Body streaming error.
    #[display("Body error: {}", _0)]
    Body(Box<dyn StdError>),

    /// Upgrade service error.
    #[display("Upgrade error")]
    Upgrade,

    /// An `io::Error` that occurred while trying to read or write to a network stream.
    #[display("I/O error: {}", _0)]
    Io(io::Error),

    /// Request parse error.
    #[display("Request parse error: {}", _0)]
    Parse(ParseError),

    /// HTTP/2 error.
    #[display("{}", _0)]
    #[cfg(feature = "http2")]
    H2(h2::Error),

    /// HTTP/2 error from the `http2-next` backend.
    #[display("{}", _0)]
    #[cfg(feature = "http2-next")]
    Http2(Http2Error),

    /// The first request did not complete within the specified timeout.
    #[display("Request did not complete within the specified timeout")]
    SlowRequestTimeout,

    /// Disconnect timeout. Makes sense for TLS streams.
    #[display("Connection shutdown timeout")]
    DisconnectTimeout,

    /// Handler dropped payload before reading EOF.
    #[display("Handler dropped payload before reading EOF")]
    HandlerDroppedPayload,

    /// Internal error.
    #[display("Internal error")]
    InternalError,
}

impl StdError for DispatchError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            DispatchError::Service(_res) => None,
            DispatchError::Body(err) => Some(&**err),
            DispatchError::Io(err) => Some(err),
            DispatchError::Parse(err) => Some(err),

            #[cfg(feature = "http2")]
            DispatchError::H2(err) => Some(err),

            #[cfg(feature = "http2-next")]
            DispatchError::Http2(err) => Some(err),

            _ => None,
        }
    }
}

/// A set of error that can occur during parsing content type.
#[derive(Debug, Display, Error)]
#[cfg_attr(test, derive(PartialEq, Eq))]
#[non_exhaustive]
pub enum ContentTypeError {
    /// Can not parse content type.
    #[display("Could not parse content type")]
    ParseError,

    /// Unknown content encoding.
    #[display("Unknown content encoding")]
    UnknownEncoding,
}

#[cfg(test)]
mod tests {
    use http::Error as HttpError;

    use super::*;

    #[test]
    fn test_into_response() {
        let resp: Response<BoxBody> = ParseError::Incomplete.into();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let resp = Response::from(Error::from(PayloadError::Overflow));
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let resp = Response::from(Error::from(PayloadError::EncodingCorrupted));
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let err: HttpError = StatusCode::from_u16(10000).err().unwrap().into();
        let resp: Response<BoxBody> = Error::new_http().with_cause(err).into();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_as_response() {
        let orig = io::Error::other("other");
        let err: Error = ParseError::Io(orig).into();
        assert_eq!(
            format!("{}", err),
            "Error parsing HTTP message: I/O error: other"
        );
    }

    #[test]
    fn test_error_display() {
        let orig = io::Error::other("other");
        let err = Error::new_io().with_cause(orig);
        assert_eq!("Connection error: other", err.to_string());
    }

    #[test]
    fn test_error_http_response() {
        let orig = io::Error::other("other");
        let err = Error::new_io().with_cause(orig);
        let resp: Response<BoxBody> = err.into();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_payload_error() {
        let err: PayloadError = io::Error::other("ParseError").into();
        assert!(err.to_string().contains("ParseError"));

        let err = PayloadError::Incomplete(None);
        assert_eq!(
            err.to_string(),
            "Payload reached EOF before completing: None"
        );
    }

    macro_rules! from {
        ($from:expr => $error:pat) => {
            match ParseError::from($from) {
                err @ $error => {
                    assert!(err.to_string().len() >= 5);
                }
                err => unreachable!("{:?}", err),
            }
        };
    }

    macro_rules! from_and_cause {
        ($from:expr => $error:pat) => {
            match ParseError::from($from) {
                e @ $error => {
                    let desc = format!("{}", e);
                    assert_eq!(desc, format!("I/O error: {}", $from));
                }
                _ => unreachable!("{:?}", $from),
            }
        };
    }

    #[test]
    fn test_from() {
        from_and_cause!(io::Error::other("other") => ParseError::Io(..));
        from!(httparse::Error::HeaderName => ParseError::Header);
        from!(httparse::Error::HeaderName => ParseError::Header);
        from!(httparse::Error::HeaderValue => ParseError::Header);
        from!(httparse::Error::NewLine => ParseError::Header);
        from!(httparse::Error::Status => ParseError::Status);
        from!(httparse::Error::Token => ParseError::Header);
        from!(httparse::Error::TooManyHeaders => ParseError::TooLarge);
        from!(httparse::Error::Version => ParseError::Version);
    }

    #[cfg(feature = "http2-next")]
    #[test]
    fn test_http2_next_error_traits() {
        use static_assertions::assert_impl_all;

        assert_impl_all!(
            Http2Error: Send,
            Sync,
            Unpin,
            fmt::Debug,
            fmt::Display,
            StdError,
        );

        let h2_err: h2_04::Error = h2_04::Reason::CANCEL.into();
        let err = Http2Error::new(h2_err);

        assert!(!err.is_io());
        assert!(err.get_io().is_none());
        assert!(!err.is_remote());
        assert_eq!(err.reason_code(), Some(u32::from(h2_04::Reason::CANCEL)));
        assert!(err.source().is_none());
        assert!(!err.to_string().is_empty());
        assert!(format!("{err:?}").contains("Http2Error"));

        let payload_err: PayloadError = err.into();
        assert!(matches!(payload_err, PayloadError::Http2(_)));
        assert!(payload_err.source().is_some());

        let h2_err: h2_04::Error = h2_04::Reason::PROTOCOL_ERROR.into();
        let dispatch_err: DispatchError = Http2Error::new(h2_err).into();
        assert!(matches!(dispatch_err, DispatchError::Http2(_)));
        assert!(dispatch_err.source().is_some());
    }
}
