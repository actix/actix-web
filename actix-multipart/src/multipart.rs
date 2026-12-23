//! Multipart response payload support.

use std::{
    cell::RefCell,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use actix_web::{
    dev,
    error::{ParseError, PayloadError},
    http::header::{self, ContentDisposition, HeaderMap, HeaderName, HeaderValue},
    web::{self, Buf as _, Bytes},
    HttpRequest,
};
use futures_core::stream::Stream;
use mime::Mime;

use crate::{
    error::Error,
    field::{BoundarySearch, InnerField},
    payload::{PayloadBuffer, PayloadRef, DEFAULT_BUFFER_LIMIT},
    safety::Safety,
    Field,
};

const MAX_HEADERS: usize = 32;

/// The server-side implementation of `multipart/form-data` requests.
///
/// This will parse the incoming stream into `MultipartItem` instances via its `Stream`
/// implementation. `MultipartItem::Field` contains multipart field. `MultipartItem::Multipart` is
/// used for nested multipart streams.
pub struct Multipart {
    flow: Flow,
    safety: Safety,
}

enum Flow {
    InFlight(Inner),

    /// Error container is Some until an error is returned out of the flow.
    Error(Option<Error>),
}

/// [`Multipart`] extractor configuration.
///
/// Add to your app data to have it picked up by [`Multipart`] extractors.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct MultipartConfig {
    buffer_limit: usize,
}

impl MultipartConfig {
    /// Creates a default multipart extractor configuration.
    pub fn new() -> Self {
        DEFAULT_CONFIG
    }

    /// Sets maximum internal parser buffer size. By default this limit is 64 KiB.
    pub fn buffer_limit(mut self, buffer_limit: usize) -> Self {
        self.buffer_limit = buffer_limit;
        self
    }

    /// Extracts multipart config from app data. Check both `T` and `Data<T>`, in that order, and
    /// fall back to the default multipart config.
    fn from_req(req: &HttpRequest) -> &Self {
        req.app_data::<Self>()
            .or_else(|| req.app_data::<web::Data<Self>>().map(|d| d.as_ref()))
            .unwrap_or(&DEFAULT_CONFIG)
    }
}

const DEFAULT_CONFIG: MultipartConfig = MultipartConfig {
    buffer_limit: DEFAULT_BUFFER_LIMIT,
};

impl Default for MultipartConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl Multipart {
    /// Creates multipart instance from parts.
    pub fn new<S>(headers: &HeaderMap, stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, PayloadError>> + 'static,
    {
        match Self::find_ct_and_boundary(headers) {
            Ok((ct, boundary)) => Self::from_ct_and_boundary(ct, boundary, stream),
            Err(err) => Self::from_error(err),
        }
    }

    /// Creates multipart instance from parts.
    pub(crate) fn from_req(req: &HttpRequest, payload: &mut dev::Payload) -> Self {
        let config = MultipartConfig::from_req(req);

        match Self::find_ct_and_boundary(req.headers()) {
            Ok((ct, boundary)) => Self::from_ct_and_boundary_with_buffer_limit(
                ct,
                boundary,
                payload.take(),
                config.buffer_limit,
            ),
            Err(err) => Self::from_error(err),
        }
    }

    /// Extract Content-Type and boundary info from headers.
    pub(crate) fn find_ct_and_boundary(headers: &HeaderMap) -> Result<(Mime, String), Error> {
        let content_type = headers
            .get(&header::CONTENT_TYPE)
            .ok_or(Error::ContentTypeMissing)?
            .to_str()
            .ok()
            .and_then(|content_type| content_type.parse::<Mime>().ok())
            .ok_or(Error::ContentTypeParse)?;

        if content_type.type_() != mime::MULTIPART {
            return Err(Error::ContentTypeIncompatible);
        }

        let boundary = content_type
            .get_param(mime::BOUNDARY)
            .ok_or(Error::BoundaryMissing)?
            .as_str()
            .to_owned();

        if boundary.is_empty() {
            return Err(Error::BoundaryMissing);
        }

        Ok((content_type, boundary))
    }

    /// Constructs a new multipart reader from given Content-Type, boundary, and stream.
    pub(crate) fn from_ct_and_boundary<S>(ct: Mime, boundary: String, stream: S) -> Multipart
    where
        S: Stream<Item = Result<Bytes, PayloadError>> + 'static,
    {
        Self::from_ct_and_boundary_with_buffer_limit(
            ct,
            boundary,
            stream,
            DEFAULT_CONFIG.buffer_limit,
        )
    }

    fn from_ct_and_boundary_with_buffer_limit<S>(
        ct: Mime,
        boundary: String,
        stream: S,
        buffer_limit: usize,
    ) -> Multipart
    where
        S: Stream<Item = Result<Bytes, PayloadError>> + 'static,
    {
        Multipart {
            safety: Safety::new(),
            flow: Flow::InFlight(Inner {
                payload: PayloadRef::new(PayloadBuffer::new_with_limit(stream, buffer_limit)),
                content_type: ct,
                boundary,
                state: State::FirstBoundary,
                item: Item::None,
            }),
        }
    }

    /// Constructs a new multipart reader from given `MultipartError`.
    pub(crate) fn from_error(err: Error) -> Multipart {
        Multipart {
            flow: Flow::Error(Some(err)),
            safety: Safety::new(),
        }
    }

    /// Return requests parsed Content-Type or raise the stored error.
    pub(crate) fn content_type_or_bail(&mut self) -> Result<mime::Mime, Error> {
        match self.flow {
            Flow::InFlight(ref inner) => Ok(inner.content_type.clone()),
            Flow::Error(ref mut err) => Err(err
                .take()
                .expect("Error should not be taken after it was returned")),
        }
    }
}

impl Stream for Multipart {
    type Item = Result<Field, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        match this.flow {
            Flow::InFlight(ref mut inner) => {
                if let Some(mut buffer) = inner.payload.get_mut(&this.safety) {
                    // check safety and poll read payload to buffer.
                    buffer.poll_stream(cx)?;
                } else if !this.safety.is_clean() {
                    // safety violation
                    return Poll::Ready(Some(Err(Error::NotConsumed)));
                } else {
                    return Poll::Pending;
                }

                inner.poll(&this.safety, cx)
            }

            Flow::Error(ref mut err) => Poll::Ready(Some(Err(err
                .take()
                .expect("Multipart polled after finish")))),
        }
    }
}

#[derive(PartialEq, Debug)]
enum State {
    /// Skip data until first boundary.
    FirstBoundary,

    /// Reading boundary.
    Boundary,

    /// Reading Headers.
    Headers,

    /// Stream EOF.
    Eof,
}

enum Item {
    None,
    Field(Rc<RefCell<InnerField>>),
}

struct Inner {
    /// Request's payload stream & buffer.
    payload: PayloadRef,

    /// Request's Content-Type.
    ///
    /// Guaranteed to have "multipart" top-level media type, i.e., `multipart/*`.
    content_type: Mime,

    /// Field boundary.
    boundary: String,

    state: State,
    item: Item,
}

impl Inner {
    fn read_field_headers(payload: &mut PayloadBuffer) -> Result<Option<HeaderMap>, Error> {
        // The boundary line already consumed its CRLF. A blank line here means no headers.
        if payload.buf.starts_with(b"\r\n") {
            payload.buf.advance(2);
            return Ok(Some(HeaderMap::new()));
        }

        match payload.read_until(b"\r\n\r\n")? {
            None => {
                if payload.eof {
                    Err(Error::Incomplete)
                } else {
                    Ok(None)
                }
            }

            Some(bytes) => {
                let mut hdrs = [httparse::EMPTY_HEADER; MAX_HEADERS];

                match httparse::parse_headers(&bytes, &mut hdrs).map_err(ParseError::from)? {
                    httparse::Status::Complete((_, hdrs)) => {
                        // convert headers
                        let mut headers = HeaderMap::with_capacity(hdrs.len());

                        for h in hdrs {
                            let name =
                                HeaderName::try_from(h.name).map_err(|_| ParseError::Header)?;
                            let value =
                                HeaderValue::try_from(h.value).map_err(|_| ParseError::Header)?;
                            headers.append(name, value);
                        }

                        Ok(Some(headers))
                    }

                    httparse::Status::Partial => Err(ParseError::Header.into()),
                }
            }
        }
    }

    /// Reads a field boundary from the payload buffer (and discards it).
    ///
    /// Reads "in-between" and "final" boundaries. E.g. for boundary = "foo":
    ///
    /// ```plain
    /// --foo    <-- in-between fields
    /// --foo--  <-- final boundary; an epilogue may follow its CRLF
    /// ```
    ///
    /// Returns:
    ///
    /// - `Ok(Some(true))` - final field boundary read
    /// - `Ok(Some(false))` - field boundary read
    /// - `Ok(None)` - boundary not found, more data needs reading
    /// - `Err(BoundaryMissing)` - multipart boundary is missing
    fn read_boundary(payload: &mut PayloadBuffer, boundary: &str) -> Result<Option<bool>, Error> {
        if boundary.is_empty() {
            return Err(Error::BoundaryMissing);
        }

        // TODO: need to read epilogue
        // Read a complete line, or the remaining bytes at EOF. A partial line must wait
        // for more input while the stream is open. Examples: b"--foo \t\r\n", b"--foo-- \t".
        let chunk = match payload.readline_or_eof()? {
            // TODO: this might be okay as a let Some() else return Ok(None)
            None => return Ok(payload.eof.then_some(true)),
            Some(chunk) => chunk,
        };

        const BOUNDARY_MARKER: &[u8] = b"--";
        const LINE_BREAK: &[u8] = b"\r\n";

        // Remove the leading "--", shared by intermediate and closing delimiters.
        // For example, b"--foo-- \t\r\n" becomes b"foo-- \t\r\n".
        let Some(chunk) = chunk.as_ref().strip_prefix(BOUNDARY_MARKER) else {
            return Err(Error::BoundaryMissing);
        };

        // Remove the boundary value. For "foo", the remaining suffix is now
        // b" \t\r\n" (intermediate) or b"-- \t\r\n" (closing), for example.
        let Some(chunk) = chunk.strip_prefix(boundary.as_bytes()) else {
            return Err(Error::BoundaryMissing);
        };

        // An intermediate delimiter requires CRLF, preceded only by optional spaces/tabs.
        // For b" \t\r\n", removing CRLF and padding leaves an empty slice.
        if let Some(padding) = chunk.strip_suffix(LINE_BREAK) {
            if trim_transport_padding(padding).is_empty() {
                return Ok(Some(false));
            }
        }

        // The original suffix is unchanged by the intermediate-delimiter check above.
        // A closing delimiter may omit CRLF at EOF: b"-- \t\r\n" or b"-- \t".
        let chunk = chunk.strip_suffix(LINE_BREAK).unwrap_or(chunk);

        // After removing padding, only the closing "--" may remain.
        if trim_transport_padding(chunk) == BOUNDARY_MARKER {
            return Ok(Some(true));
        }

        Err(Error::BoundaryMissing)
    }

    fn skip_until_boundary(
        payload: &mut PayloadBuffer,
        boundary: &str,
    ) -> Result<Option<bool>, Error> {
        if boundary.is_empty() {
            return Err(Error::BoundaryMissing);
        }

        let mut eof = false;
        let boundary = boundary.as_bytes();

        loop {
            match payload.readline()? {
                Some(chunk) => {
                    if chunk.is_empty() {
                        return Err(Error::BoundaryMissing);
                    }

                    let Some(line) = chunk.as_ref().strip_suffix(b"\r\n") else {
                        continue;
                    };
                    let line = trim_transport_padding(line);

                    if let Some(line) = line.strip_prefix(b"--") {
                        if line == boundary {
                            break;
                        }

                        if line.strip_suffix(b"--") == Some(boundary) {
                            eof = true;
                            break;
                        }
                    }
                }
                None => {
                    return if payload.eof {
                        Err(Error::Incomplete)
                    } else {
                        Ok(None)
                    };
                }
            }
        }
        Ok(Some(eof))
    }

    fn poll(&mut self, safety: &Safety, cx: &Context<'_>) -> Poll<Option<Result<Field, Error>>> {
        if self.state == State::Eof {
            Poll::Ready(None)
        } else {
            // release field
            loop {
                // Nested multipart streams of fields has to be consumed
                // before switching to next
                if safety.current() {
                    let stop = match self.item {
                        Item::Field(ref mut field) => match field.borrow_mut().poll(safety) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(Some(Ok(_))) => continue,
                            Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
                            Poll::Ready(None) => true,
                        },
                        Item::None => false,
                    };
                    if stop {
                        self.item = Item::None;
                    }
                    if let Item::None = self.item {
                        break;
                    }
                }
            }

            let field_headers = if let Some(mut payload) = self.payload.get_mut(safety) {
                match self.state {
                    // read until first boundary
                    State::FirstBoundary => {
                        match Inner::skip_until_boundary(&mut payload, &self.boundary)? {
                            None => return Poll::Pending,
                            Some(eof) => {
                                if eof {
                                    self.state = State::Eof;
                                    return Poll::Ready(None);
                                } else {
                                    self.state = State::Headers;
                                }
                            }
                        }
                    }

                    // read boundary
                    State::Boundary => match Inner::read_boundary(&mut payload, &self.boundary)? {
                        None => return Poll::Pending,
                        Some(eof) => {
                            if eof {
                                self.state = State::Eof;
                                return Poll::Ready(None);
                            } else {
                                self.state = State::Headers;
                            }
                        }
                    },

                    _ => {}
                }

                // read field headers for next field
                if self.state == State::Headers {
                    if let Some(headers) = Inner::read_field_headers(&mut payload)? {
                        self.state = State::Boundary;
                        headers
                    } else {
                        return Poll::Pending;
                    }
                } else {
                    unreachable!()
                }
            } else {
                log::debug!("NotReady: field is in flight");
                return Poll::Pending;
            };

            let field_content_disposition = field_headers
                .get(&header::CONTENT_DISPOSITION)
                .and_then(|cd| ContentDisposition::from_raw(cd).ok())
                .filter(|content_disposition| {
                    matches!(
                        content_disposition.disposition,
                        header::DispositionType::FormData,
                    )
                });

            let (form_field_name, length) = if self.content_type.subtype() == mime::FORM_DATA {
                // According to RFC 7578 §4.2, which relates to "multipart/form-data" requests
                // specifically, fields must have a Content-Disposition header, its disposition
                // type must be set as "form-data", and it must have a name parameter.

                let Some(cd) = &field_content_disposition else {
                    return Poll::Ready(Some(Err(Error::ContentDispositionMissing)));
                };

                let Some(field_name) = cd.get_name() else {
                    return Poll::Ready(Some(Err(Error::ContentDispositionNameMissing)));
                };

                // RFC 7578 §4.8 requires us to ignore a form part's Content-Length.
                (Some(field_name.to_owned()), None)
            } else {
                (None, field_headers.get(&header::CONTENT_LENGTH))
            };

            // TODO: check out other multipart/* RFCs for specific requirements

            let field_content_type: Option<Mime> = field_headers
                .get(&header::CONTENT_TYPE)
                .and_then(|ct| ct.to_str().ok())
                .and_then(|ct| ct.parse().ok());

            self.state = State::Boundary;

            // nested multipart stream is not supported
            if let Some(mime) = &field_content_type {
                if mime.type_() == mime::MULTIPART {
                    return Poll::Ready(Some(Err(Error::Nested)));
                }
            }

            let field_inner = InnerField::new_in_rc(
                self.payload.clone(),
                self.boundary.clone(),
                BoundarySearch::new(&self.boundary, field_content_type.as_ref()),
                length,
            )?;

            self.item = Item::Field(Rc::clone(&field_inner));

            Poll::Ready(Some(Ok(Field::new(
                field_content_type,
                field_content_disposition,
                form_field_name,
                field_headers,
                safety.clone(cx),
                field_inner,
            ))))
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // InnerMultipartItem::Field has to be dropped first because of Safety.
        self.item = Item::None;
    }
}

/// Strips the transport padding (spaces and tabs) that RFC 2046 §5.1.1 allows between a boundary
/// delimiter and the line-break that ends it.
fn trim_transport_padding(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .rposition(|&b| b != b' ' && b != b'\t')
        .map_or(0, |i| i + 1);
    &line[..end]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use actix_http::h1;
    use actix_web::{
        http::header::{DispositionParam, DispositionType},
        rt,
        test::TestRequest,
        web::{BufMut as _, BytesMut},
        FromRequest,
    };
    use assert_matches::assert_matches;
    use futures_test::stream::StreamTestExt as _;
    use futures_util::{stream, StreamExt as _};
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::UnboundedReceiverStream;

    use super::*;

    const BOUNDARY: &str = "abbc761f78ff4d7cb7573b5a23f96ef0";

    #[tokio::test(flavor = "local")]
    async fn test_boundary() {
        let headers = HeaderMap::new();
        match Multipart::find_ct_and_boundary(&headers) {
            Err(Error::ContentTypeMissing) => {}
            _ => unreachable!("should not happen"),
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("test"),
        );

        match Multipart::find_ct_and_boundary(&headers) {
            Err(Error::ContentTypeParse) => {}
            _ => unreachable!("should not happen"),
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("multipart/mixed"),
        );
        match Multipart::find_ct_and_boundary(&headers) {
            Err(Error::BoundaryMissing) => {}
            _ => unreachable!("should not happen"),
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/mixed; boundary=\"5c02368e880e436dab70ed54e1c58209\"",
            ),
        );

        assert_eq!(
            Multipart::find_ct_and_boundary(&headers).unwrap().1,
            "5c02368e880e436dab70ed54e1c58209",
        );
    }

    fn create_stream() -> (
        mpsc::UnboundedSender<Result<Bytes, PayloadError>>,
        impl Stream<Item = Result<Bytes, PayloadError>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();

        (
            tx,
            UnboundedReceiverStream::new(rx).map(|res| res.map_err(|_| panic!())),
        )
    }

    fn create_simple_request_with_header() -> (Bytes, HeaderMap) {
        let (body, headers) = crate::test::create_form_data_payload_and_headers_with_boundary(
            BOUNDARY,
            "file",
            Some("fn.txt".to_owned()),
            Some(mime::TEXT_PLAIN_UTF_8),
            Bytes::from_static(b"data"),
        );

        let mut buf = BytesMut::with_capacity(body.len() + 14);

        // add junk before form to test pre-boundary data rejection
        buf.put("testasdadsad\r\n".as_bytes());

        buf.put(body);

        (buf.freeze(), headers)
    }

    // TODO: use test utility when multi-file support is introduced
    fn create_double_request_with_header() -> (Bytes, HeaderMap) {
        let bytes = Bytes::from(
            "testasdadsad\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"fn.txt\"\r\n\
             Content-Type: text/plain; charset=utf-8\r\nContent-Length: 4\r\n\r\n\
             test\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"fn.txt\"\r\n\
             Content-Type: text/plain; charset=utf-8\r\nContent-Length: 4\r\n\r\n\
             data\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0--\r\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/mixed; boundary=\"abbc761f78ff4d7cb7573b5a23f96ef0\"",
            ),
        );
        (bytes, headers)
    }

    fn create_header(content_type: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(content_type),
        );
        headers
    }

    fn create_multipart_with_buffer_limit(
        body: impl Stream<Item = Result<Bytes, PayloadError>> + 'static,
        buffer_limit: usize,
    ) -> Multipart {
        Multipart::from_ct_and_boundary_with_buffer_limit(
            "multipart/mixed; boundary=\"a\"".parse().unwrap(),
            "a".to_owned(),
            body,
            buffer_limit,
        )
    }

    #[tokio::test(flavor = "local")]
    async fn empty_boundary_does_not_panic() {
        let payload = stream::once(async { Ok(Bytes::from_static(b"\n")) });
        let ct = "multipart/mixed; boundary=\"a\"".parse().unwrap();

        let mut multipart = Multipart::from_ct_and_boundary(ct, String::new(), payload);
        let res = multipart.next().await.unwrap();
        assert_matches!(res, Err(Error::BoundaryMissing));
    }

    #[tokio::test(flavor = "local")]
    async fn short_line_with_one_byte_boundary_does_not_panic() {
        let bytes = Bytes::from_static(b"\n");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("multipart/mixed; boundary=\"a\""),
        );
        let payload = stream::once(async { Ok(bytes) });

        let mut multipart = Multipart::new(&headers, payload);
        let res = multipart.next().await.unwrap();
        assert_matches!(res, Err(Error::Incomplete));
    }

    #[tokio::test(flavor = "local")]
    async fn short_final_boundary_with_one_byte_boundary_does_not_panic() {
        let bytes = Bytes::from_static(b"--\n");
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("multipart/mixed; boundary=\"a\""),
        );
        let payload = stream::once(async { Ok(bytes) });

        let mut multipart = Multipart::new(&headers, payload);
        let res = multipart.next().await.unwrap();
        assert_matches!(res, Err(Error::Incomplete));
    }

    #[tokio::test(flavor = "local")]
    async fn headerless_part_preserves_next_part() {
        let bytes = Bytes::from_static(
            b"--abc\r\n\r\nhello\r\n\
            --abc\r\nContent-Type: text/plain\r\n\r\nworld\r\n\
            --abc--\r\n",
        );
        let headers = create_header("multipart/mixed; boundary=abc");
        let mut multipart = Multipart::new(&headers, stream::once(async { Ok(bytes) }));

        let mut field = multipart.next().await.unwrap().unwrap();
        assert!(field.headers().is_empty());
        assert_eq!(get_whole_field(&mut field).await, "hello");
        drop(field);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert_eq!(field.content_type(), Some(&mime::TEXT_PLAIN));
        assert_eq!(get_whole_field(&mut field).await, "world");
        drop(field);

        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn headerless_part_with_split_blank_line() {
        let headers = create_header("multipart/mixed; boundary=abc");
        let payload = stream::iter([
            Ok(Bytes::from_static(b"--abc\r\n\r")),
            Ok(Bytes::from_static(b"\nhello\r\n--abc--\r\n")),
        ])
        .interleave_pending();
        let mut multipart = Multipart::new(&headers, payload);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert!(field.headers().is_empty());
        assert_eq!(get_whole_field(&mut field).await, "hello");
        drop(field);

        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn one_byte_boundary_parses_valid_body() {
        let bytes = Bytes::from_static(
            b"preamble\r\n\
            --a\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 3\r\n\
            \r\n\
            one\r\n\
            --a\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 3\r\n\
            \r\n\
            two\r\n\
            --a--\r\n",
        );
        let headers = create_header("multipart/mixed; boundary=\"a\"");
        let payload = stream::once(async { Ok(bytes) });

        let mut multipart = Multipart::new(&headers, payload);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert_eq!(get_whole_field(&mut field).await, "one");
        drop(field);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert_eq!(get_whole_field(&mut field).await, "two");
        drop(field);

        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn form_data_ignores_part_content_length() {
        let headers = create_header("multipart/form-data; boundary=abc");

        // The first length cuts "hello" short. The second includes the entire next part.
        for length in [3, 63] {
            let body = format!(
                "--abc\r\n\
                 Content-Disposition: form-data; name=\"a\"\r\n\
                 Content-Length: {length}\r\n\r\n\
                 hello\r\n\
                 --abc\r\n\
                 Content-Disposition: form-data; name=\"b\"\r\n\r\n\
                 world\r\n\
                 --abc--\r\n"
            );
            let mut multipart = Multipart::new(&headers, stream::iter([Ok(Bytes::from(body))]));

            for (name, value) in [("a", "hello"), ("b", "world")] {
                let mut field = multipart.next().await.unwrap().unwrap();
                assert_eq!(field.name(), Some(name));
                assert_eq!(get_whole_field(&mut field).await, value, "length {length}");
            }

            assert!(multipart.next().await.is_none());
        }
    }

    #[tokio::test(flavor = "local")]
    async fn one_byte_boundary_parses_when_split_across_chunks() {
        let bytes = Bytes::from_static(
            b"x\r\n\
            --a\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 4\r\n\
            \r\n\
            data\r\n\
            --a--\r\n",
        );
        let headers = create_header("multipart/mixed; boundary=\"a\"");
        let payload = stream::iter(bytes)
            .map(|byte| Ok(Bytes::copy_from_slice(&[byte])))
            .interleave_pending();

        let mut multipart = Multipart::new(&headers, payload);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert_eq!(get_whole_field(&mut field).await, "data");
        drop(field);

        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn short_preamble_lines_before_boundary_are_skipped() {
        let bytes = Bytes::from_static(
            b"\n\
            -\r\n\
            --a\r\n\
            Content-Type: text/plain\r\n\
            Content-Length: 4\r\n\
            \r\n\
            data\r\n\
            --a--\r\n",
        );
        let headers = create_header("multipart/mixed; boundary=\"a\"");
        let payload = stream::once(async { Ok(bytes) });

        let mut multipart = Multipart::new(&headers, payload);

        let mut field = multipart.next().await.unwrap().unwrap();
        assert_eq!(get_whole_field(&mut field).await, "data");
        drop(field);

        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn first_boundary_can_be_final() {
        let bytes = Bytes::from_static(b"--a--\r\n");
        let headers = create_header("multipart/mixed; boundary=\"a\"");
        let payload = stream::once(async { Ok(bytes) });

        let mut multipart = Multipart::new(&headers, payload);
        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn malformed_preamble_over_buffer_limit_errors() {
        let body = stream::iter(
            [b"aaaaaaaa", b"bbbbbbbb", b"cccccccc"].map(|chunk| Ok(Bytes::from_static(chunk))),
        );

        let mut multipart = create_multipart_with_buffer_limit(body, 16);
        let res = multipart.next().await.unwrap();

        assert_matches!(res, Err(Error::Payload(PayloadError::Overflow)));
    }

    #[tokio::test(flavor = "local")]
    async fn malformed_headers_over_buffer_limit_errors() {
        let body = stream::iter(
            [
                Bytes::from_static(b"--a\r\n"),
                Bytes::from_static(b"X-Long: 12345678"),
                Bytes::from_static(b"9012345678901234"),
                Bytes::from_static(b"5678901234567890"),
            ]
            .map(Ok),
        );

        let mut multipart = create_multipart_with_buffer_limit(body, 24);
        let res = multipart.next().await.unwrap();

        assert_matches!(res, Err(Error::Payload(PayloadError::Overflow)));
    }

    #[tokio::test(flavor = "local")]
    async fn raw_extractor_uses_configured_buffer_limit() {
        let (req, mut payload) = TestRequest::default()
            .insert_header((header::CONTENT_TYPE, "multipart/mixed; boundary=\"a\""))
            .app_data(MultipartConfig::default().buffer_limit(16))
            .set_payload(Bytes::from_static(b"aaaaaaaabbbbbbbbcccccccc"))
            .to_http_parts();

        let mut multipart = Multipart::from_request(&req, &mut payload).await.unwrap();
        let res = multipart.next().await.unwrap();

        assert_matches!(res, Err(Error::Payload(PayloadError::Overflow)));
    }

    #[tokio::test(flavor = "local")]
    async fn valid_large_field_streams_through_small_parser_buffer() {
        let mut bytes = BytesMut::new();
        bytes.put(&b"--a\r\nContent-Length: 100\r\n\r\n"[..]);
        bytes.put(&[b'x'; 100][..]);
        bytes.put(&b"\r\n--a--\r\n"[..]);
        let body = stream::once(async { Ok(bytes.freeze()) });

        let mut multipart = create_multipart_with_buffer_limit(body, 32);
        let mut field = multipart.next().await.unwrap().unwrap();

        assert_eq!(
            get_whole_field(&mut field).await,
            Bytes::from(vec![b'x'; 100])
        );
        drop(field);
        assert!(multipart.next().await.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart_no_end_crlf() {
        let (sender, payload) = create_stream();
        let (mut bytes, headers) = create_double_request_with_header();
        let bytes_stripped = bytes.split_to(bytes.len() - 2); // strip crlf

        sender.send(Ok(bytes_stripped)).unwrap();
        drop(sender); // eof

        let mut multipart = Multipart::new(&headers, payload);

        match multipart.next().await.unwrap() {
            Ok(_) => {}
            _ => unreachable!(),
        }

        match multipart.next().await.unwrap() {
            Ok(_) => {}
            _ => unreachable!(),
        }

        match multipart.next().await {
            None => {}
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn empty_chunks_wake_multipart() {
        let (body, headers) = crate::test::create_form_data_payload_and_headers_with_boundary(
            "x",
            "a",
            None,
            None,
            Bytes::from_static(b"hello"),
        );

        for empties in [0, 15, 16, 30, 31, 40] {
            let mut chunks = vec![Ok(body.slice(..10))];
            chunks.extend((0..empties).map(|_| Ok(Bytes::new())));
            chunks.push(Ok(body.slice(10..)));

            let mut multipart = Multipart::new(&headers, stream::iter(chunks));
            let mut field = loop {
                let (waker, wakes) = futures_test::task::new_count_waker();
                let mut cx = Context::from_waker(&waker);

                if let Poll::Ready(field) = Pin::new(&mut multipart).poll_next(&mut cx) {
                    break field.unwrap().unwrap();
                }

                // The input is always ready, so only the parser can schedule the next poll.
                assert!(wakes.get() > 0, "missing wake with {empties} empty chunks");
            };

            assert_eq!(field.name(), Some("a"));
            assert_eq!(field.bytes(5).await.unwrap().unwrap(), "hello");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart() {
        let (sender, payload) = create_stream();
        let (bytes, headers) = create_double_request_with_header();

        sender.send(Ok(bytes)).unwrap();

        let mut multipart = Multipart::new(&headers, payload);
        match multipart.next().await {
            Some(Ok(mut field)) => {
                let cd = field.content_disposition().unwrap();
                assert_eq!(cd.disposition, DispositionType::FormData);
                assert_eq!(cd.parameters[0], DispositionParam::Name("file".into()));

                assert_eq!(field.content_type().unwrap().type_(), mime::TEXT);
                assert_eq!(field.content_type().unwrap().subtype(), mime::PLAIN);

                match field.next().await.unwrap() {
                    Ok(chunk) => assert_eq!(chunk, "test"),
                    _ => unreachable!(),
                }
                match field.next().await {
                    None => {}
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }

        match multipart.next().await.unwrap() {
            Ok(mut field) => {
                assert_eq!(field.content_type().unwrap().type_(), mime::TEXT);
                assert_eq!(field.content_type().unwrap().subtype(), mime::PLAIN);

                match field.next().await {
                    Some(Ok(chunk)) => assert_eq!(chunk, "data"),
                    _ => unreachable!(),
                }
                match field.next().await {
                    None => {}
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }

        match multipart.next().await {
            None => {}
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart_transport_padding() {
        let (sender, payload) = create_stream();
        let bytes = Bytes::from(
            "--abbc761f78ff4d7cb7573b5a23f96ef0  \r\n\
             Content-Disposition: form-data; name=\"first\"\r\n\r\n\
             test\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\t\r\n\
             Content-Disposition: form-data; name=\"second\"\r\n\r\n\
             data\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0-- \t\r\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/form-data; boundary=\"abbc761f78ff4d7cb7573b5a23f96ef0\"",
            ),
        );
        sender.send(Ok(bytes)).unwrap();
        drop(sender); // eof

        let mut multipart = Multipart::new(&headers, payload);
        for (name, data) in [("first", "test"), ("second", "data")] {
            let mut field = multipart.next().await.unwrap().unwrap();
            assert_eq!(field.name(), Some(name));
            assert_eq!(get_whole_field(&mut field).await, data);
        }
        assert!(multipart.next().await.is_none());
    }

    // Loops, collecting all bytes until end-of-field
    async fn get_whole_field(field: &mut Field) -> BytesMut {
        let mut b = BytesMut::new();
        loop {
            match field.next().await {
                Some(Ok(chunk)) => b.extend_from_slice(&chunk),
                None => return b,
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_stream() {
        let (bytes, headers) = create_double_request_with_header();
        let payload = stream::iter(bytes)
            .map(|byte| Ok(Bytes::copy_from_slice(&[byte])))
            .interleave_pending();

        let mut multipart = Multipart::new(&headers, payload);
        match multipart.next().await.unwrap() {
            Ok(mut field) => {
                let cd = field.content_disposition().unwrap();
                assert_eq!(cd.disposition, DispositionType::FormData);
                assert_eq!(cd.parameters[0], DispositionParam::Name("file".into()));

                assert_eq!(field.content_type().unwrap().type_(), mime::TEXT);
                assert_eq!(field.content_type().unwrap().subtype(), mime::PLAIN);

                assert_eq!(get_whole_field(&mut field).await, "test");
            }
            _ => unreachable!(),
        }

        match multipart.next().await {
            Some(Ok(mut field)) => {
                assert_eq!(field.content_type().unwrap().type_(), mime::TEXT);
                assert_eq!(field.content_type().unwrap().subtype(), mime::PLAIN);

                assert_eq!(get_whole_field(&mut field).await, "data");
            }
            _ => unreachable!(),
        }

        match multipart.next().await {
            None => {}
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart_from_error() {
        let err = Error::ContentTypeMissing;
        let mut multipart = Multipart::from_error(err);
        assert!(multipart.next().await.unwrap().is_err())
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart_from_boundary() {
        let (_, payload) = create_stream();
        let (_, headers) = create_simple_request_with_header();
        let (ct, boundary) = Multipart::find_ct_and_boundary(&headers).unwrap();
        let _ = Multipart::from_ct_and_boundary(ct, boundary, payload);
    }

    #[tokio::test(flavor = "local")]
    async fn test_multipart_payload_consumption() {
        // with sample payload and HttpRequest with no headers
        let (_sender, inner_payload) = h1::Payload::create(false);
        let mut payload = actix_web::dev::Payload::from(inner_payload);
        let req = TestRequest::default().to_http_request();

        // multipart should generate an error
        let mut mp = Multipart::from_request(&req, &mut payload).await.unwrap();
        assert!(mp.next().await.unwrap().is_err());

        // and should not consume the payload
        match payload {
            actix_web::dev::Payload::H1 { .. } => {} //expected
            _ => unreachable!(),
        }
    }

    #[tokio::test(flavor = "local")]
    async fn no_content_disposition_form_data() {
        let bytes = Bytes::from(
            "testasdadsad\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Length: 4\r\n\
             \r\n\
             test\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/form-data; boundary=\"abbc761f78ff4d7cb7573b5a23f96ef0\"",
            ),
        );
        let payload = stream::iter(bytes)
            .map(|byte| Ok(Bytes::copy_from_slice(&[byte])))
            .interleave_pending();

        let mut multipart = Multipart::new(&headers, payload);
        let res = multipart.next().await.unwrap();
        assert_matches!(
            res.expect_err(
                "according to RFC 7578, form-data fields require a content-disposition header"
            ),
            Error::ContentDispositionMissing
        );
    }

    #[tokio::test(flavor = "local")]
    async fn no_content_disposition_non_form_data() {
        let bytes = Bytes::from(
            "testasdadsad\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Length: 4\r\n\
             \r\n\
             test\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/mixed; boundary=\"abbc761f78ff4d7cb7573b5a23f96ef0\"",
            ),
        );
        let payload = stream::iter(bytes)
            .map(|byte| Ok(Bytes::copy_from_slice(&[byte])))
            .interleave_pending();

        let mut multipart = Multipart::new(&headers, payload);
        let res = multipart.next().await.unwrap();
        res.unwrap();
    }

    #[tokio::test(flavor = "local")]
    async fn no_name_in_form_data_content_disposition() {
        let bytes = Bytes::from(
            "testasdadsad\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n\
             Content-Disposition: form-data; filename=\"fn.txt\"\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Length: 4\r\n\
             \r\n\
             test\r\n\
             --abbc761f78ff4d7cb7573b5a23f96ef0\r\n",
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(
                "multipart/form-data; boundary=\"abbc761f78ff4d7cb7573b5a23f96ef0\"",
            ),
        );
        let payload = stream::iter(bytes)
            .map(|byte| Ok(Bytes::copy_from_slice(&[byte])))
            .interleave_pending();

        let mut multipart = Multipart::new(&headers, payload);
        let res = multipart.next().await.unwrap();
        assert_matches!(
            res.expect_err("according to RFC 7578, form-data fields require a name attribute"),
            Error::ContentDispositionNameMissing
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_drop_multipart_dont_hang() {
        let (sender, payload) = create_stream();
        let (bytes, headers) = create_simple_request_with_header();
        sender.send(Ok(bytes)).unwrap();
        drop(sender); // eof

        let mut multipart = Multipart::new(&headers, payload);
        let mut field = multipart.next().await.unwrap().unwrap();

        drop(multipart);

        // should fail immediately
        match field.next().await {
            Some(Err(Error::NotConsumed)) => {}
            _ => panic!(),
        };
    }

    #[tokio::test(flavor = "local")]
    async fn test_drop_field_awaken_multipart() {
        let (sender, payload) = create_stream();
        let (bytes, headers) = create_double_request_with_header();
        sender.send(Ok(bytes)).unwrap();
        drop(sender); // eof

        let mut multipart = Multipart::new(&headers, payload);
        let mut field = multipart.next().await.unwrap().unwrap();

        let task = rt::spawn(async move {
            rt::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(field.next().await.unwrap().unwrap(), "test");
            drop(field);
        });

        // dropping field should awaken current task
        let _ = multipart.next().await.unwrap().unwrap();
        task.await.unwrap();
    }
}
