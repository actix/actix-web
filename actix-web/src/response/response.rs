use std::{
    cell::{Ref, RefMut},
    convert::Infallible,
    fmt,
};

use actix_http::{
    body::{BoxBody, EitherBody, MessageBody},
    header::HeaderMap,
    Extensions, Response, ResponseBuilder, ResponseHead, StatusCode,
};
#[cfg(any(feature = "cookies", feature = "cookies-0_18"))]
use actix_http::{
    error::HttpError,
    header::{self, HeaderValue},
};
use bytes::{Bytes, BytesMut};
#[cfg(feature = "cookies")]
use cookie::Cookie;
#[cfg(all(feature = "cookies-0_18", not(feature = "cookies")))]
use cookie_0_18::Cookie;

use crate::{error::Error, HttpRequest, HttpResponseBuilder, Responder};

/// An outgoing response.
pub struct HttpResponse<B = BoxBody> {
    res: Response<B>,
    error: Option<Error>,
}

impl HttpResponse<BoxBody> {
    /// Constructs a response.
    #[inline]
    pub fn new(status: StatusCode) -> Self {
        Self {
            res: Response::new(status),
            error: None,
        }
    }

    /// Constructs a response builder with specific HTTP status.
    #[inline]
    pub fn build(status: StatusCode) -> HttpResponseBuilder {
        HttpResponseBuilder::new(status)
    }

    /// Create an error response.
    #[cold]
    pub fn from_error(error: impl Into<Error>) -> Self {
        let error = error.into();
        let mut response = error.as_response_error().error_response();
        response.error = Some(error);
        response
    }
}

impl<B> HttpResponse<B> {
    /// Constructs a response with body
    #[inline]
    pub fn with_body(status: StatusCode, body: B) -> Self {
        Self {
            res: Response::with_body(status, body),
            error: None,
        }
    }

    /// Returns a reference to response head.
    #[inline]
    pub fn head(&self) -> &ResponseHead {
        self.res.head()
    }

    /// Returns a mutable reference to response head.
    #[inline]
    pub fn head_mut(&mut self) -> &mut ResponseHead {
        self.res.head_mut()
    }

    /// The source `error` for this response
    #[inline]
    pub fn error(&self) -> Option<&Error> {
        self.error.as_ref()
    }

    /// Retrieve the source `error` for this response, leaving a `None` in its place.
    #[inline]
    pub fn take_error(&mut self) -> Option<Error> {
        self.error.take()
    }

    /// Get the response status code
    #[inline]
    pub fn status(&self) -> StatusCode {
        self.res.status()
    }

    /// Set the `StatusCode` for this response
    #[inline]
    pub fn status_mut(&mut self) -> &mut StatusCode {
        self.res.status_mut()
    }

    /// Get the headers from the response
    #[inline]
    pub fn headers(&self) -> &HeaderMap {
        self.res.headers()
    }

    /// Get a mutable reference to the headers
    #[inline]
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.res.headers_mut()
    }

    /// Iterates over the response cookies that cookie (v0.18) can parse.
    #[cfg(feature = "cookies-0_18")]
    pub fn cookies_0_18(&self) -> impl Iterator<Item = cookie_0_18::Cookie<'_>> {
        self.headers()
            .get_all(header::SET_COOKIE)
            .filter_map(|header| cookie_0_18::Cookie::parse_encoded(header.to_str().ok()?).ok())
    }

    /// Appends a cookie (v0.18) Set-Cookie header.
    #[cfg(feature = "cookies-0_18")]
    pub fn add_cookie_0_18(&mut self, cookie: &cookie_0_18::Cookie<'_>) -> Result<(), HttpError> {
        let value = HeaderValue::from_str(&cookie.to_string())?;
        self.headers_mut().append(header::SET_COOKIE, value);
        Ok(())
    }

    /// Appends a removal cookie with the given name, path, and domain using cookie (v0.18).
    #[cfg(feature = "cookies-0_18")]
    pub fn add_removal_cookie_0_18(
        &mut self,
        cookie: &cookie_0_18::Cookie<'_>,
    ) -> Result<(), HttpError> {
        let mut cookie = cookie.clone();
        cookie.make_removal();
        self.add_cookie_0_18(&cookie)
    }

    /// Get an iterator for the cookies set by this response.
    #[cfg(feature = "cookies")]
    pub fn cookies(&self) -> CookieIter<'_> {
        CookieIter {
            iter: self.headers().get_all(header::SET_COOKIE),
        }
    }

    /// Add a cookie to this response.
    ///
    /// # Errors
    /// Returns an error if the cookie results in a malformed `Set-Cookie` header.
    #[cfg(feature = "cookies")]
    pub fn add_cookie(&mut self, cookie: &Cookie<'_>) -> Result<(), HttpError> {
        HeaderValue::from_str(&cookie.to_string())
            .map(|cookie| self.headers_mut().append(header::SET_COOKIE, cookie))
            .map_err(Into::into)
    }

    /// Add a "removal" cookie to the response that matches attributes of given cookie.
    ///
    /// This will cause browsers/clients to remove stored cookies with this name.
    ///
    /// The `Set-Cookie` header added to the response will have:
    /// - name matching given cookie;
    /// - domain matching given cookie;
    /// - path matching given cookie;
    /// - an empty value;
    /// - a max-age of `0`;
    /// - an expiration date far in the past.
    ///
    /// If the cookie you're trying to remove has an explicit path or domain set, those attributes
    /// will need to be included in the cookie passed in here.
    ///
    /// # Errors
    /// Returns an error if the given name results in a malformed `Set-Cookie` header.
    #[cfg(feature = "cookies")]
    pub fn add_removal_cookie(&mut self, cookie: &Cookie<'_>) -> Result<(), HttpError> {
        let mut removal_cookie = cookie.to_owned();
        removal_cookie.make_removal();

        HeaderValue::from_str(&removal_cookie.to_string())
            .map(|cookie| self.headers_mut().append(header::SET_COOKIE, cookie))
            .map_err(Into::into)
    }

    /// Removes all `Set-Cookie` headers for cookies with the given name.
    ///
    /// Returns the number of cookies removed.
    ///
    /// To remove a cookie stored by the client, send a removal cookie.
    ///
    #[cfg(any(feature = "cookies", feature = "cookies-0_18"))]
    #[cfg_attr(
        feature = "cookies",
        doc = "- For cookie (v0.16), use [`add_removal_cookie()`](Self::add_removal_cookie)."
    )]
    #[cfg_attr(
        feature = "cookies-0_18",
        doc = "- For cookie (v0.18), use [`add_removal_cookie_0_18()`](Self::add_removal_cookie_0_18)."
    )]
    pub fn del_cookie(&mut self, name: &str) -> usize {
        let headers = self.headers_mut();

        let vals = headers
            .get_all(header::SET_COOKIE)
            .map(|v| v.to_owned())
            .collect::<Vec<_>>();

        headers.remove(header::SET_COOKIE);

        let mut count: usize = 0;

        for v in vals {
            if let Ok(s) = v.to_str() {
                if let Ok(c) = Cookie::parse_encoded(s) {
                    if c.name() == name {
                        count += 1;
                        continue;
                    }
                }
            }

            // put set-cookie header head back if it does not validate
            headers.append(header::SET_COOKIE, v);
        }

        count
    }

    /// Connection upgrade status
    #[inline]
    pub fn upgrade(&self) -> bool {
        self.res.upgrade()
    }

    /// Keep-alive status for this connection
    pub fn keep_alive(&self) -> bool {
        self.res.keep_alive()
    }

    /// Returns reference to the response-local data/extensions container.
    #[inline]
    pub fn extensions(&self) -> Ref<'_, Extensions> {
        self.res.extensions()
    }

    /// Returns reference to the response-local data/extensions container.
    #[inline]
    pub fn extensions_mut(&mut self) -> RefMut<'_, Extensions> {
        self.res.extensions_mut()
    }

    /// Returns a reference to this response's body.
    #[inline]
    pub fn body(&self) -> &B {
        self.res.body()
    }

    /// Sets new body.
    pub fn set_body<B2>(self, body: B2) -> HttpResponse<B2> {
        HttpResponse {
            res: self.res.set_body(body),
            error: self.error,
        }
    }

    /// Returns split head and body.
    ///
    /// # Implementation Notes
    /// Due to internal performance optimizations, the first element of the returned tuple is an
    /// `HttpResponse` as well but only contains the head of the response this was called on.
    pub fn into_parts(self) -> (HttpResponse<()>, B) {
        let (head, body) = self.res.into_parts();

        (
            HttpResponse {
                res: head,
                error: self.error,
            },
            body,
        )
    }

    /// Drops body and returns new response.
    pub fn drop_body(self) -> HttpResponse<()> {
        HttpResponse {
            res: self.res.drop_body(),
            error: self.error,
        }
    }

    /// Map the current body type to another using a closure, returning a new response.
    ///
    /// Closure receives the response head and the current body type.
    pub fn map_body<F, B2>(self, f: F) -> HttpResponse<B2>
    where
        F: FnOnce(&mut ResponseHead, B) -> B2,
    {
        HttpResponse {
            res: self.res.map_body(f),
            error: self.error,
        }
    }

    /// Map the current body type `B` to `EitherBody::Left(B)`.
    ///
    /// Useful for middleware which can generate their own responses.
    #[inline]
    pub fn map_into_left_body<R>(self) -> HttpResponse<EitherBody<B, R>> {
        self.map_body(|_, body| EitherBody::left(body))
    }

    /// Map the current body type `B` to `EitherBody::Right(B)`.
    ///
    /// Useful for middleware which can generate their own responses.
    #[inline]
    pub fn map_into_right_body<L>(self) -> HttpResponse<EitherBody<L, B>> {
        self.map_body(|_, body| EitherBody::right(body))
    }

    /// Map the current body to a type-erased `BoxBody`.
    #[inline]
    pub fn map_into_boxed_body(self) -> HttpResponse<BoxBody>
    where
        B: MessageBody + 'static,
    {
        self.map_body(|_, body| body.boxed())
    }

    /// Returns the response body, dropping all other parts.
    pub fn into_body(self) -> B {
        self.res.into_body()
    }
}

impl<B> fmt::Debug for HttpResponse<B>
where
    B: MessageBody,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("error", &self.error)
            .field("res", &self.res)
            .finish()
    }
}

impl<B> From<Response<B>> for HttpResponse<B> {
    fn from(res: Response<B>) -> Self {
        HttpResponse { res, error: None }
    }
}

impl From<Error> for HttpResponse {
    fn from(err: Error) -> Self {
        HttpResponse::from_error(err)
    }
}

impl<I, E> From<Result<I, E>> for HttpResponse
where
    I: Into<HttpResponse>,
    E: Into<Error>,
{
    fn from(res: Result<I, E>) -> Self {
        match res {
            Ok(val) => val.into(),
            Err(err) => HttpResponse::from_error(err),
        }
    }
}

impl From<ResponseBuilder> for HttpResponse<EitherBody<()>> {
    fn from(builder: ResponseBuilder) -> Self {
        HttpResponse {
            res: Response::from(builder),
            error: None,
        }
    }
}

impl From<Infallible> for HttpResponse {
    fn from(val: Infallible) -> Self {
        match val {}
    }
}

impl From<&'static str> for HttpResponse<&'static str> {
    fn from(val: &'static str) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<&'static [u8]> for HttpResponse<&'static [u8]> {
    fn from(val: &'static [u8]) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<String> for HttpResponse<String> {
    fn from(val: String) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<&String> for HttpResponse<String> {
    fn from(val: &String) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<Vec<u8>> for HttpResponse<Vec<u8>> {
    fn from(val: Vec<u8>) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<&Vec<u8>> for HttpResponse<Vec<u8>> {
    fn from(val: &Vec<u8>) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<Bytes> for HttpResponse<Bytes> {
    fn from(val: Bytes) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<BytesMut> for HttpResponse<BytesMut> {
    fn from(val: BytesMut) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl From<bytestring::ByteString> for HttpResponse<bytestring::ByteString> {
    fn from(val: bytestring::ByteString) -> Self {
        HttpResponse {
            res: Response::from(val),
            error: None,
        }
    }
}

impl<B> From<HttpResponse<B>> for Response<B> {
    fn from(res: HttpResponse<B>) -> Self {
        // this impl will always be called as part of dispatcher
        res.res
    }
}

// Rationale for cfg(test): this impl causes false positives on a clippy lint (async_yields_async)
// when returning an HttpResponse from an async function/closure and it's not very useful outside of
// tests anyway.
#[cfg(test)]
mod response_fut_impl {
    use std::{
        future::Future,
        mem,
        pin::Pin,
        task::{Context, Poll},
    };

    use super::*;

    // Future is only implemented for BoxBody payload type because it's the most useful for making
    // simple handlers without async blocks. Making it generic over all MessageBody types requires a
    // future impl on Response which would cause its body field to be, undesirably, Option<B>.
    //
    // This impl is not particularly efficient due to the Response construction and should probably
    // not be invoked if performance is important. Prefer an async fn/block in such cases.
    impl Future for HttpResponse<BoxBody> {
        type Output = Result<Response<BoxBody>, Error>;

        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            if let Some(err) = self.error.take() {
                return Poll::Ready(Err(err));
            }

            Poll::Ready(Ok(mem::replace(
                &mut self.res,
                Response::new(StatusCode::default()),
            )))
        }
    }
}

impl<B> Responder for HttpResponse<B>
where
    B: MessageBody + 'static,
{
    type Body = B;

    #[inline]
    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        self
    }
}

#[cfg(feature = "cookies")]
pub struct CookieIter<'a> {
    iter: std::slice::Iter<'a, HeaderValue>,
}

#[cfg(feature = "cookies")]
impl<'a> Iterator for CookieIter<'a> {
    type Item = Cookie<'a>;

    #[inline]
    fn next(&mut self) -> Option<Cookie<'a>> {
        self.iter
            .find_map(|header| Cookie::parse_encoded(header.to_str().ok()?).ok())
    }
}

#[cfg(test)]
mod tests {
    use static_assertions::assert_impl_all;

    use super::*;
    use crate::http::header::{CONTENT_TYPE, COOKIE};

    assert_impl_all!(HttpResponse: Responder);
    assert_impl_all!(HttpResponse<String>: Responder);
    assert_impl_all!(HttpResponse<&'static str>: Responder);
    assert_impl_all!(HttpResponse<crate::body::None>: Responder);

    #[test]
    fn test_debug() {
        let resp = HttpResponse::Ok()
            .append_header((COOKIE, HeaderValue::from_static("cookie1=value1; ")))
            .append_header((COOKIE, HeaderValue::from_static("cookie2=value2; ")))
            .finish();
        let dbg = format!("{:?}", resp);
        assert!(dbg.contains("HttpResponse"));
    }

    #[test]
    fn from_body_types() {
        fn assert_ok<B>(res: impl Into<HttpResponse<B>>, content_type: &str) {
            let res = res.into();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.headers().get(CONTENT_TYPE).unwrap().to_str().unwrap(),
                content_type
            );
            assert!(res.error().is_none());
        }

        let text = "text/plain; charset=utf-8";
        assert_ok("test", text);
        let string = "test".to_owned();
        assert_ok(&string, text);
        assert_ok(string, text);
        assert_ok(bytestring::ByteString::from_static("test"), text);

        let binary = "application/octet-stream";
        assert_ok(b"test".as_ref(), binary);
        let vec = b"test".to_vec();
        assert_ok(&vec, binary);
        assert_ok(vec, binary);
        assert_ok(Bytes::from_static(b"test"), binary);
        assert_ok(BytesMut::from("test"), binary);
    }

    #[test]
    fn from_response_builder() {
        let res = HttpResponse::from(Response::build(StatusCode::ACCEPTED));
        assert_eq!(res.status(), StatusCode::ACCEPTED);
        assert!(res.error().is_none());
    }

    #[test]
    fn from_result() {
        let res = HttpResponse::from(Ok::<_, Error>(HttpResponse::Accepted()));
        assert_eq!(res.status(), StatusCode::ACCEPTED);
        assert!(res.error().is_none());

        let err = crate::error::ErrorBadRequest("error");
        let res = HttpResponse::from(Err::<HttpResponse, _>(err));
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(res.error().is_some());
    }

    #[test]
    fn test_take_error() {
        let err = crate::error::ErrorBadRequest("error");
        let mut resp = HttpResponse::from_error(err);
        assert!(resp.error().is_some());

        let err = resp.take_error();
        assert!(err.is_some());
        assert!(resp.error().is_none());
    }
}

#[cfg(test)]
#[cfg(feature = "cookies")]
mod cookie_tests {
    use super::*;

    #[test]
    fn cookies_skip_non_ascii_header() {
        let mut res = HttpResponse::Ok().finish();
        res.add_cookie(&Cookie::new("a", "é")).unwrap();
        res.add_cookie(&Cookie::new("b", "1")).unwrap();

        assert_eq!(res.headers().get_all(header::SET_COOKIE).count(), 2);
        assert_eq!(res.cookies().collect::<Vec<_>>(), [Cookie::new("b", "1")]);
    }

    #[test]
    fn removal_cookies() {
        let mut res = HttpResponse::Ok().finish();
        let cookie = Cookie::new("foo", "");
        res.add_removal_cookie(&cookie).unwrap();
        let set_cookie_hdr = res.headers().get(header::SET_COOKIE).unwrap();
        assert_eq!(
            &set_cookie_hdr.as_bytes()[..25],
            &b"foo=; Max-Age=0; Expires="[..],
            "unexpected set-cookie value: {:?}",
            set_cookie_hdr.to_str()
        );
    }
}
