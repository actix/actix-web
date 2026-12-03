use actix_http::{RequestHeadType, ResponseHead};
use http_1 as wire;

use super::error::SendRequestError;
use crate::BoxError;

pub(super) fn conversion_error<E: Into<BoxError>>(err: E) -> SendRequestError {
    SendRequestError::Custom(err.into(), Box::new("HTTP/2 message conversion"))
}

pub(super) fn request_head(head: &RequestHeadType) -> Result<wire::Request<()>, SendRequestError> {
    let mut req = wire::Request::new(());
    *req.uri_mut() = head
        .as_ref()
        .uri
        .to_string()
        .parse()
        .map_err(|err: wire::uri::InvalidUri| conversion_error(err))?;
    *req.method_mut() = head
        .as_ref()
        .method
        .as_str()
        .parse()
        .map_err(|err: wire::method::InvalidMethod| conversion_error(err))?;
    *req.version_mut() = wire::Version::HTTP_2;
    Ok(req)
}

pub(super) fn append_header(
    headers: &mut wire::HeaderMap,
    key: &http::header::HeaderName,
    value: &http::header::HeaderValue,
) -> Result<(), SendRequestError> {
    let name =
        wire::header::HeaderName::from_bytes(key.as_str().as_bytes()).map_err(conversion_error)?;
    let mut converted =
        wire::header::HeaderValue::from_bytes(value.as_bytes()).map_err(conversion_error)?;
    converted.set_sensitive(value.is_sensitive());
    headers.append(name, converted);
    Ok(())
}

pub(super) fn converted_response_head(
    parts: &wire::response::Parts,
) -> Result<ResponseHead, SendRequestError> {
    let status = http::StatusCode::from_u16(parts.status.as_u16()).map_err(conversion_error)?;
    let mut head = ResponseHead::new(status);
    head.version = http::Version::HTTP_2;

    for (name, value) in &parts.headers {
        let name = http::header::HeaderName::from_bytes(name.as_str().as_bytes())
            .map_err(conversion_error)?;
        let mut converted =
            http::header::HeaderValue::from_bytes(value.as_bytes()).map_err(conversion_error)?;
        converted.set_sensitive(value.is_sensitive());
        head.headers.append(name, converted);
    }

    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_conversion_retains_duplicates_bytes_and_sensitivity() {
        let mut head = actix_http::RequestHead::default();
        head.method = http::Method::from_bytes(b"CUSTOM").unwrap();
        head.uri = "https://example.test/a%2Fb?q=%FF".parse().unwrap();
        let head = RequestHeadType::Owned(head);

        let mut req = request_head(&head).unwrap();
        let one = http::HeaderValue::from_static("one");
        let two = http::HeaderValue::from_static("two");
        let name = http::HeaderName::from_static("x-repeat");
        append_header(req.headers_mut(), &name, &one).unwrap();
        append_header(req.headers_mut(), &name, &two).unwrap();
        let mut secret = http::HeaderValue::from_bytes(b"\x80secret").unwrap();
        secret.set_sensitive(true);
        append_header(
            req.headers_mut(),
            &http::HeaderName::from_static("x-private"),
            &secret,
        )
        .unwrap();

        assert_eq!(req.method().as_str(), "CUSTOM");
        assert_eq!(req.uri(), "https://example.test/a%2Fb?q=%FF");
        assert_eq!(req.version(), wire::Version::HTTP_2);
        assert_eq!(
            req.headers().get_all("x-repeat").iter().collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert_eq!(req.headers()["x-private"].as_bytes(), b"\x80secret");
        assert!(req.headers()["x-private"].is_sensitive());
    }

    #[test]
    fn response_conversion_retains_duplicates_bytes_and_sensitivity() {
        let mut response = wire::Response::builder()
            .status(201)
            .header("set-cookie", "a=1")
            .header("set-cookie", "b=2")
            .body(())
            .unwrap();
        let mut value = wire::HeaderValue::from_bytes(b"\x80secret").unwrap();
        value.set_sensitive(true);
        response.headers_mut().insert("x-private", value);
        let (parts, ()) = response.into_parts();

        let head = converted_response_head(&parts).unwrap();

        assert_eq!(head.status, 201);
        assert_eq!(head.version, http::Version::HTTP_2);
        assert_eq!(
            head.headers.get_all("set-cookie").collect::<Vec<_>>(),
            ["a=1", "b=2"]
        );
        assert_eq!(
            head.headers.get("x-private").unwrap().as_bytes(),
            b"\x80secret"
        );
        assert!(head.headers.get("x-private").unwrap().is_sensitive());
    }
}
