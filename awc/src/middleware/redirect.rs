use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use actix_http::{header, Method, RequestHead, RequestHeadType, StatusCode, Uri};
use actix_service::Service;
use bytes::Bytes;
use futures_core::ready;
use pin_project_lite::pin_project;

use super::Transform;
use crate::{
    any_body::AnyBody,
    client::{InvalidUrl, SendRequestError},
    connect::{ConnectRequest, ConnectResponse},
    ClientResponse,
};

pub struct Redirect {
    max_redirect_times: u8,
}

impl Default for Redirect {
    fn default() -> Self {
        Self::new()
    }
}

impl Redirect {
    pub fn new() -> Self {
        Self {
            max_redirect_times: 10,
        }
    }

    pub fn max_redirect_times(mut self, times: u8) -> Self {
        self.max_redirect_times = times;
        self
    }
}

impl<S> Transform<S, ConnectRequest> for Redirect
where
    S: Service<ConnectRequest, Response = ConnectResponse, Error = SendRequestError> + 'static,
{
    type Transform = RedirectService<S>;

    fn new_transform(self, service: S) -> Self::Transform {
        RedirectService {
            max_redirect_times: self.max_redirect_times,
            connector: Rc::new(service),
        }
    }
}

pub struct RedirectService<S> {
    max_redirect_times: u8,
    connector: Rc<S>,
}

impl<S> Service<ConnectRequest> for RedirectService<S>
where
    S: Service<ConnectRequest, Response = ConnectResponse, Error = SendRequestError> + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = RedirectServiceFuture<S>;

    actix_service::forward_ready!(connector);

    fn call(&self, req: ConnectRequest) -> Self::Future {
        match req {
            ConnectRequest::Tunnel(head, addr) => {
                let fut = self.connector.call(ConnectRequest::Tunnel(head, addr));
                RedirectServiceFuture::Tunnel { fut }
            }
            ConnectRequest::Client(head, body, addr) => {
                let connector = Rc::clone(&self.connector);
                let max_redirect_times = self.max_redirect_times;

                // backup the uri and method for reuse schema and authority.
                let (uri, method, headers) = match head {
                    RequestHeadType::Owned(ref head) => {
                        (head.uri.clone(), head.method.clone(), head.headers.clone())
                    }
                    RequestHeadType::Rc(ref head, ref extra_headers) => {
                        let mut headers = head.headers.clone();

                        // extra headers replace head headers of the same name, as they do when
                        // the request is sent
                        if let Some(extra_headers) = extra_headers {
                            for name in extra_headers.keys() {
                                headers.remove(name);
                            }

                            for (name, value) in extra_headers.iter() {
                                headers.append(name.clone(), value.clone());
                            }
                        }

                        (head.uri.clone(), head.method.clone(), headers)
                    }
                };

                let body_opt = match body {
                    AnyBody::None => Some(Bytes::new()),
                    AnyBody::Bytes { ref body } => Some(body.clone()),
                    AnyBody::Body { .. } => None,
                };

                let fut = connector.call(ConnectRequest::Client(head, body, addr));

                RedirectServiceFuture::Client {
                    fut,
                    max_redirect_times,
                    uri: Some(uri),
                    method: Some(method),
                    headers: Some(headers),
                    body: body_opt,
                    addr,
                    connector: Some(connector),
                }
            }
        }
    }
}

pin_project! {
    #[project = RedirectServiceProj]
    pub enum RedirectServiceFuture<S>
    where
        S: Service<ConnectRequest, Response = ConnectResponse, Error = SendRequestError>,
        S: 'static
    {
        Tunnel { #[pin] fut: S::Future },
        Client {
            #[pin]
            fut: S::Future,
            max_redirect_times: u8,
            uri: Option<Uri>,
            method: Option<Method>,
            headers: Option<header::HeaderMap>,
            // None means the body cannot be replayed. An empty body can be replayed.
            body: Option<Bytes>,
            // Socket address supplied by the caller for this origin. DNS resolution in the
            // connector never populates this field.
            addr: Option<SocketAddr>,
            connector: Option<Rc<S>>,
        }
    }
}

impl<S> Future for RedirectServiceFuture<S>
where
    S: Service<ConnectRequest, Response = ConnectResponse, Error = SendRequestError> + 'static,
{
    type Output = Result<ConnectResponse, SendRequestError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.as_mut().project() {
            RedirectServiceProj::Tunnel { fut } => fut.poll(cx),
            RedirectServiceProj::Client {
                fut,
                max_redirect_times,
                uri,
                method,
                headers,
                body,
                addr,
                connector,
            } => match ready!(fut.poll(cx))? {
                ConnectResponse::Client(res) => match res.head().status {
                    StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
                        if *max_redirect_times > 0
                            && res.headers().contains_key(header::LOCATION) =>
                    {
                        // 307 and 308 repeat the request as it was sent. 301 and 302 may only
                        // change POST to GET (RFC 9110 §15.4.2 and §15.4.3), so other methods are
                        // repeated as sent too.
                        let reuse_body = match res.head().status {
                            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => true,
                            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => !matches!(
                                method.as_ref(),
                                Some(&Method::GET | &Method::HEAD | &Method::POST)
                            ),
                            _ => false,
                        };

                        let mut body = body.take();
                        let body_new = if reuse_body {
                            let Some(bytes) = &body else {
                                return Poll::Ready(Ok(ConnectResponse::Client(res)));
                            };

                            AnyBody::Bytes {
                                body: bytes.clone(),
                            }
                        } else {
                            // A later redirect can repeat this request without a body.
                            body = Some(Bytes::new());
                            AnyBody::None
                        };

                        let prev_uri = uri.take().unwrap();

                        // rebuild uri from the location header value.
                        let next_uri = build_next_uri(&res, &prev_uri)?;

                        // The caller may have validated this address. Do not reuse it for a
                        // different origin or bypass that validation by resolving a new host.
                        if addr.is_some() && is_cross_origin(&prev_uri, &next_uri) {
                            return Poll::Ready(Ok(ConnectResponse::Client(res)));
                        }

                        // take ownership of states that could be reused
                        let addr = addr.take();
                        let connector = connector.take();

                        // reset method
                        let prev_method = method.take().unwrap();
                        let method = if reuse_body {
                            prev_method.clone()
                        } else {
                            match prev_method {
                                Method::GET | Method::HEAD => prev_method.clone(),
                                _ => Method::GET,
                            }
                        };

                        let mut headers = headers.take().unwrap();

                        // the body is not sent again, so drop the headers that describe it
                        // (RFC 9110 §15.4)
                        if method != prev_method {
                            headers.remove(header::CONTENT_TYPE);
                            headers.remove(header::CONTENT_ENCODING);
                            headers.remove(header::CONTENT_LANGUAGE);
                            headers.remove(header::CONTENT_LOCATION);
                        }

                        // no 100 Continue to wait for without a body (RFC 9110 §10.1.1)
                        if !matches!(body_new, AnyBody::Bytes { ref body } if !body.is_empty()) {
                            headers.remove(header::EXPECT);
                        }

                        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);

                        // use a new request head.
                        let mut head = RequestHead::default();
                        head.uri = next_uri.clone();
                        head.method = method.clone();
                        head.headers = headers.clone();

                        let head = RequestHeadType::Owned(head);

                        let mut max_redirect_times = *max_redirect_times;
                        max_redirect_times -= 1;

                        let fut = connector
                            .as_ref()
                            .unwrap()
                            .call(ConnectRequest::Client(head, body_new, addr));

                        self.set(RedirectServiceFuture::Client {
                            fut,
                            max_redirect_times,
                            uri: Some(next_uri),
                            method: Some(method),
                            headers: Some(headers),
                            body,
                            addr,
                            connector,
                        });

                        self.poll(cx)
                    }
                    _ => Poll::Ready(Ok(ConnectResponse::Client(res))),
                },
                _ => unreachable!("ConnectRequest::Tunnel is not handled by Redirect"),
            },
        }
    }
}

fn build_next_uri(res: &ClientResponse, prev_uri: &Uri) -> Result<Uri, SendRequestError> {
    // responses without this header are not processed
    let location = res.headers().get(header::LOCATION).unwrap();

    // try to parse the location and resolve to a full URI but fall back to default if it fails
    let uri = Uri::try_from(location.as_bytes()).unwrap_or_else(|_| Uri::default());

    let uri = if uri.scheme().is_none() || uri.authority().is_none() {
        let builder = Uri::builder()
            .scheme(prev_uri.scheme().cloned().unwrap())
            .authority(prev_uri.authority().cloned().unwrap());

        // scheme-relative address
        if location.as_bytes().starts_with(b"//") {
            let scheme = prev_uri.scheme_str().unwrap();
            let mut full_url: Vec<u8> = scheme.as_bytes().to_vec();
            full_url.push(b':');
            full_url.extend(location.as_bytes());

            return Uri::try_from(full_url)
                .map_err(|_| SendRequestError::Url(InvalidUrl::MissingScheme));
        }
        // when scheme or authority is missing treat the location value as path and query,
        // resolving a relative path against the previous one
        let path = if location.as_bytes().starts_with(b"/") {
            location.as_bytes().to_owned()
        } else {
            resolve_relative_path(prev_uri, location.as_bytes())
        };

        builder
            .path_and_query(path)
            .build()
            .map_err(|err| SendRequestError::Url(InvalidUrl::HttpError(err)))?
    } else {
        uri
    };

    Ok(uri)
}

// resolves a relative reference against the previous URI (RFC 3986 §5.2.2 - §5.2.4)
fn resolve_relative_path(base: &Uri, reference: &[u8]) -> Vec<u8> {
    // the fragment is never sent
    let reference = match reference.iter().position(|&b| b == b'#') {
        Some(idx) => &reference[..idx],
        None => reference,
    };

    let (path, query) = match reference.iter().position(|&b| b == b'?') {
        Some(idx) => reference.split_at(idx),
        None => (reference, &b""[..]),
    };

    let base_path = base.path();

    // an empty path keeps the base path, and the base query unless one is given
    if path.is_empty() {
        let query = match (query.is_empty(), base.query()) {
            (true, Some(base_query)) => [b"?", base_query.as_bytes()].concat(),
            _ => query.to_vec(),
        };

        return [base_path.as_bytes(), &query].concat();
    }

    let base_dir = &base_path[..base_path.rfind('/').map_or(0, |idx| idx + 1)];
    let merged = [base_dir.as_bytes(), path].concat();

    let segments = merged
        .strip_prefix(b"/")
        .unwrap_or(&merged)
        .split(|&b| b == b'/')
        .collect::<Vec<_>>();

    let mut output = Vec::with_capacity(segments.len());

    for (idx, segment) in segments.iter().enumerate() {
        match *segment {
            b"." | b".." => {
                if *segment == b".." {
                    output.pop();
                }

                // a trailing dot segment leaves a trailing slash
                if idx == segments.len() - 1 {
                    output.push(&b""[..]);
                }
            }
            segment => output.push(segment),
        }
    }

    [b"/", output.join(&b'/').as_slice(), query].concat()
}

fn is_cross_origin(prev_uri: &Uri, next_uri: &Uri) -> bool {
    next_uri.host() != prev_uri.host()
        || next_uri.port() != prev_uri.port()
        || next_uri.scheme() != prev_uri.scheme()
}

fn remove_sensitive_headers(headers: &mut header::HeaderMap, prev_uri: &Uri, next_uri: &Uri) {
    if is_cross_origin(prev_uri, next_uri) {
        headers.remove(header::COOKIE);
        headers.remove(header::AUTHORIZATION);
        headers.remove(header::PROXY_AUTHORIZATION);

        // an explicit Host would still name the previous origin
        headers.remove(header::HOST);
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use actix_web::{web, App, Error, HttpRequest, HttpResponse};

    use super::*;
    use crate::{http::header::HeaderValue, ClientBuilder};

    #[tokio::test(flavor = "local")]
    async fn basic_redirect() {
        let client = ClientBuilder::new()
            .disable_redirects()
            .wrap(Redirect::new().max_redirect_times(10))
            .finish();

        let srv = actix_test::start(|| {
            App::new()
                .service(web::resource("/test").route(web::to(|| async {
                    Ok::<_, Error>(HttpResponse::BadRequest())
                })))
                .service(web::resource("/").route(web::to(|| async {
                    Ok::<_, Error>(
                        HttpResponse::Found()
                            .append_header(("location", "/test"))
                            .finish(),
                    )
                })))
        });

        let res = client.get(srv.url("/")).send().await.unwrap();

        assert_eq!(res.status().as_u16(), 400);
    }

    #[tokio::test(flavor = "local")]
    async fn redirect_with_explicit_address_stops_at_origin_change() {
        let target = actix_test::start(|| {
            App::new().default_service(web::to(|| async { HttpResponse::Ok().finish() }))
        });
        let location = target.url("/end");

        let source = actix_test::start(move || {
            App::new()
                .service(web::redirect("/start", "/next"))
                .service(
                    web::redirect("/next", location.clone()).using_status_code(StatusCode::FOUND),
                )
        });

        let client = ClientBuilder::new().finish();
        let res = client
            .get("http://source.invalid/start")
            .address(source.addr())
            .send()
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers().get(header::LOCATION).unwrap(),
            target.url("/end").as_str()
        );

        let res = client.get(target.url("/end")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn redirect_relative_without_leading_slash() {
        let client = ClientBuilder::new().finish();

        let srv = actix_test::start(|| {
            App::new()
                .service(web::resource("/").route(web::to(|| async {
                    HttpResponse::Found()
                        .insert_header(("location", "abc/"))
                        .finish()
                })))
                .service(
                    web::resource("/abc/")
                        .route(web::to(|| async { HttpResponse::Accepted().finish() })),
                )
        });

        let res = client.get(srv.url("/")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test(flavor = "local")]
    async fn redirect_without_location() {
        let client = ClientBuilder::new()
            .disable_redirects()
            .wrap(Redirect::new().max_redirect_times(10))
            .finish();

        let srv = actix_test::start(|| {
            App::new().service(web::resource("/").route(web::to(|| async {
                Ok::<_, Error>(HttpResponse::Found().finish())
            })))
        });

        let res = client.get(srv.url("/")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_limit() {
        let client = ClientBuilder::new()
            .disable_redirects()
            .wrap(Redirect::new().max_redirect_times(1))
            .connector(crate::Connector::new())
            .finish();

        let srv = actix_test::start(|| {
            App::new()
                .service(web::resource("/").route(web::to(|| async {
                    Ok::<_, Error>(
                        HttpResponse::Found()
                            .insert_header(("location", "/test"))
                            .finish(),
                    )
                })))
                .service(web::resource("/test").route(web::to(|| async {
                    Ok::<_, Error>(
                        HttpResponse::Found()
                            .insert_header(("location", "/test2"))
                            .finish(),
                    )
                })))
                .service(web::resource("/test2").route(web::to(|| async {
                    Ok::<_, Error>(HttpResponse::BadRequest())
                })))
        });

        let res = client.get(srv.url("/")).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "/test2"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_status_kind_307_308() {
        let srv = actix_test::start(|| {
            async fn root() -> HttpResponse {
                HttpResponse::TemporaryRedirect()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn test(req: HttpRequest, body: Bytes) -> HttpResponse {
                if req.method() == Method::POST && !body.is_empty() {
                    HttpResponse::Ok().finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            App::new()
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test").route(web::to(test)))
        });

        let res = srv.post("/").send_body("Hello").await.unwrap();
        assert_eq!(res.status().as_u16(), 200);
    }

    #[tokio::test(flavor = "local")]
    async fn redirect_does_not_replay_streamed_put() {
        for status in [
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            let srv = actix_test::start(move || {
                App::new()
                    .route(
                        "/upload",
                        web::put().to(move |body: Bytes| async move {
                            assert_eq!(body, "data");

                            HttpResponse::build(status)
                                .insert_header((header::LOCATION, "/store"))
                                .finish()
                        }),
                    )
                    .route(
                        "/store",
                        web::put().to(|body: Bytes| async move { HttpResponse::Ok().body(body) }),
                    )
            });

            let mut res = srv.put("/upload").send_body("data").await.unwrap();
            assert_eq!(res.body().await.unwrap(), "data");

            let stream = futures_util::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from_static(b"data"))
            });
            let res = srv.put("/upload").send_stream(stream).await.unwrap();

            assert_eq!(res.status(), status);
            assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/store");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn redirect_can_repeat_get_after_streamed_put() {
        let srv = actix_test::start(|| {
            App::new()
                .service(web::redirect("/upload", "/next").using_status_code(StatusCode::SEE_OTHER))
                .service(
                    web::redirect("/next", "/end")
                        .using_status_code(StatusCode::TEMPORARY_REDIRECT),
                )
                .route(
                    "/end",
                    web::get().to(|| async { HttpResponse::Ok().finish() }),
                )
        });

        let stream = futures_util::stream::once(async {
            Ok::<_, std::io::Error>(Bytes::from_static(b"data"))
        });
        let res = srv.put("/upload").send_stream(stream).await.unwrap();

        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_status_kind_301_302_303() {
        let srv = actix_test::start(|| {
            async fn root() -> HttpResponse {
                HttpResponse::Found()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn test(req: HttpRequest, body: Bytes) -> HttpResponse {
                if (req.method() == Method::GET || req.method() == Method::HEAD) && body.is_empty()
                {
                    HttpResponse::Ok().finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            App::new()
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test").route(web::to(test)))
        });

        let res = srv.post("/").send_body("Hello").await.unwrap();
        assert_eq!(res.status().as_u16(), 200);

        let res = srv.post("/").send().await.unwrap();
        assert_eq!(res.status().as_u16(), 200);
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_301_302_keep_methods_other_than_post() {
        let srv = actix_test::start(|| {
            async fn moved() -> HttpResponse {
                HttpResponse::MovedPermanently()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn found() -> HttpResponse {
                HttpResponse::Found()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn see_other() -> HttpResponse {
                HttpResponse::SeeOther()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn test(req: HttpRequest, body: Bytes) -> HttpResponse {
                HttpResponse::Ok().body(format!("{} {}", req.method(), body.len()))
            }

            App::new()
                .service(web::resource("/moved").route(web::to(moved)))
                .service(web::resource("/found").route(web::to(found)))
                .service(web::resource("/see-other").route(web::to(see_other)))
                .service(web::resource("/test").route(web::to(test)))
        });

        for path in ["/moved", "/found"] {
            let mut res = srv.put(path).send_body("Hello").await.unwrap();
            assert_eq!(res.body().await.unwrap(), "PUT 5");

            let mut res = srv.delete(path).send().await.unwrap();
            assert_eq!(res.body().await.unwrap(), "DELETE 0");

            let mut res = srv.post(path).send_body("Hello").await.unwrap();
            assert_eq!(res.body().await.unwrap(), "GET 0");
        }

        // 303 still changes every method other than GET and HEAD to GET
        let mut res = srv.put("/see-other").send_body("Hello").await.unwrap();
        assert_eq!(res.body().await.unwrap(), "GET 0");
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_headers() {
        let srv = actix_test::start(|| {
            async fn root(req: HttpRequest) -> HttpResponse {
                if req
                    .headers()
                    .get("custom")
                    .unwrap_or(&HeaderValue::from_str("").unwrap())
                    == "value"
                {
                    HttpResponse::Found()
                        .append_header(("location", "/test"))
                        .finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            async fn test(req: HttpRequest) -> HttpResponse {
                if req
                    .headers()
                    .get("custom")
                    .unwrap_or(&HeaderValue::from_str("").unwrap())
                    == "value"
                {
                    HttpResponse::Ok().finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            App::new()
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test").route(web::to(test)))
        });

        let client = ClientBuilder::new()
            .add_default_header(("custom", "value"))
            .disable_redirects()
            .finish();
        let res = client.get(srv.url("/")).send().await.unwrap();
        assert_eq!(res.status().as_u16(), 302);

        let client = ClientBuilder::new()
            .add_default_header(("custom", "value"))
            .finish();
        let res = client.get(srv.url("/")).send().await.unwrap();
        assert_eq!(res.status().as_u16(), 200);

        let client = ClientBuilder::new().finish();
        let res = client
            .get(srv.url("/"))
            .insert_header(("custom", "value"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_cross_origin_headers() {
        // defining two services to have two different origins
        let srv2 = actix_test::start(|| {
            async fn root(req: HttpRequest) -> HttpResponse {
                if req.headers().get(header::AUTHORIZATION).is_none() {
                    HttpResponse::Ok().finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            App::new().service(web::resource("/").route(web::to(root)))
        });
        let srv2_port: u16 = srv2.addr().port();

        let srv1 = actix_test::start(move || {
            async fn root(req: HttpRequest) -> HttpResponse {
                let port = *req.app_data::<u16>().unwrap();
                if req.headers().get(header::AUTHORIZATION).is_some() {
                    HttpResponse::Found()
                        .append_header(("location", format!("http://localhost:{}/", port).as_str()))
                        .finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            async fn test1(req: HttpRequest) -> HttpResponse {
                if req.headers().get(header::AUTHORIZATION).is_some() {
                    HttpResponse::Found()
                        .append_header(("location", "/test2"))
                        .finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            async fn test2(req: HttpRequest) -> HttpResponse {
                if req.headers().get(header::AUTHORIZATION).is_some() {
                    HttpResponse::Ok().finish()
                } else {
                    HttpResponse::InternalServerError().finish()
                }
            }

            App::new()
                .app_data(srv2_port)
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test1").route(web::to(test1)))
                .service(web::resource("/test2").route(web::to(test2)))
        });

        // send a request to different origins, http://srv1/ then http://srv2/. So it should remove the header
        let client = ClientBuilder::new()
            .add_default_header((header::AUTHORIZATION, "auth_key_value"))
            .finish();
        let res = client.get(srv1.url("/")).send().await.unwrap();
        assert_eq!(res.status().as_u16(), 200);

        // send a request to same origin, http://srv1/test1 then http://srv1/test2. So it should NOT remove any header
        let res = client.get(srv1.url("/test1")).send().await.unwrap();
        assert_eq!(res.status().as_u16(), 200);
    }

    #[tokio::test(flavor = "local")]
    async fn test_double_slash_redirect() {
        let client = ClientBuilder::new()
            .disable_redirects()
            .wrap(Redirect::new().max_redirect_times(10))
            .finish();

        let srv = actix_test::start(|| {
            App::new()
                .service(web::resource("/test").route(web::to(|| async {
                    Ok::<_, Error>(HttpResponse::BadRequest())
                })))
                .service(
                    web::resource("/").route(web::to(|req: HttpRequest| async move {
                        Ok::<_, Error>(
                            HttpResponse::Found()
                                .append_header((
                                    "location",
                                    format!(
                                        "//localhost:{}/test",
                                        req.app_config().local_addr().port()
                                    )
                                    .as_str(),
                                ))
                                .finish(),
                        )
                    })),
                )
        });

        let res = client.get(srv.url("/")).send().await.unwrap();

        assert_eq!(res.status().as_u16(), 400);
    }

    #[tokio::test(flavor = "local")]
    async fn test_remove_sensitive_headers() {
        fn gen_headers() -> header::HeaderMap {
            let mut headers = header::HeaderMap::new();
            headers.insert(header::USER_AGENT, HeaderValue::from_str("value").unwrap());
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str("value").unwrap(),
            );
            headers.insert(
                header::PROXY_AUTHORIZATION,
                HeaderValue::from_str("value").unwrap(),
            );
            headers.insert(header::COOKIE, HeaderValue::from_str("value").unwrap());
            headers.insert(header::HOST, HeaderValue::from_str("value").unwrap());
            headers
        }

        // Same origin
        let prev_uri = Uri::from_str("https://host/path1").unwrap();
        let next_uri = Uri::from_str("https://host/path2").unwrap();
        let mut headers = gen_headers();
        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);
        assert_eq!(headers.len(), 5);

        // different schema
        let prev_uri = Uri::from_str("http://host/").unwrap();
        let next_uri = Uri::from_str("https://host/").unwrap();
        let mut headers = gen_headers();
        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);
        assert_eq!(headers.len(), 1);

        // different host
        let prev_uri = Uri::from_str("https://host1/").unwrap();
        let next_uri = Uri::from_str("https://host2/").unwrap();
        let mut headers = gen_headers();
        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);
        assert_eq!(headers.len(), 1);

        // different port
        let prev_uri = Uri::from_str("https://host:12/").unwrap();
        let next_uri = Uri::from_str("https://host:23/").unwrap();
        let mut headers = gen_headers();
        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);
        assert_eq!(headers.len(), 1);

        // different everything!
        let prev_uri = Uri::from_str("http://host1:12/path1").unwrap();
        let next_uri = Uri::from_str("https://host2:23/path2").unwrap();
        let mut headers = gen_headers();
        remove_sensitive_headers(&mut headers, &prev_uri, &next_uri);
        assert_eq!(headers.len(), 1);
    }

    #[test]
    fn test_resolve_relative_path() {
        // examples from RFC 3986 §5.4.1
        let base = Uri::from_static("http://a/b/c/d;p?q");

        for (reference, expected) in [
            ("g", "/b/c/g"),
            ("./g", "/b/c/g"),
            ("g/", "/b/c/g/"),
            ("?y", "/b/c/d;p?y"),
            ("#s", "/b/c/d;p?q"),
            ("g#s", "/b/c/g"),
            ("g?y#s", "/b/c/g?y"),
            ("", "/b/c/d;p?q"),
            ("g?y", "/b/c/g?y"),
            (";x", "/b/c/;x"),
            (".", "/b/c/"),
            ("./", "/b/c/"),
            ("..", "/b/"),
            ("../", "/b/"),
            ("../g", "/b/g"),
            ("../..", "/"),
            ("../../", "/"),
            ("../../g", "/g"),
            ("../../../g", "/g"),
            ("g.", "/b/c/g."),
            ("..g", "/b/c/..g"),
            ("./../g", "/b/g"),
            ("g/./h", "/b/c/g/h"),
            ("g/../h", "/b/c/h"),
        ] {
            assert_eq!(
                resolve_relative_path(&base, reference.as_bytes()),
                expected.as_bytes(),
                "reference: {reference}",
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_relative_to_current_path() {
        let srv = actix_test::start(|| {
            App::new()
                .service(web::resource("/a/b").route(web::to(|| async {
                    HttpResponse::Found()
                        .insert_header(("location", "c?x=1"))
                        .finish()
                })))
                .service(
                    web::resource("/a/c").route(web::to(|req: HttpRequest| async move {
                        HttpResponse::Ok().body(req.query_string().to_owned())
                    })),
                )
        });

        let mut res = srv.get("/a/b").send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.body().await.unwrap(), "x=1");
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_keeps_frozen_request_extra_headers() {
        let srv = actix_test::start(|| {
            async fn root() -> HttpResponse {
                HttpResponse::TemporaryRedirect()
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn test(req: HttpRequest, body: Bytes) -> HttpResponse {
                let header = |name| {
                    req.headers()
                        .get(name)
                        .map(|val| val.to_str().unwrap().to_owned())
                        .unwrap_or_default()
                };

                HttpResponse::Ok().body(format!(
                    "{} {} {}",
                    header(header::CONTENT_TYPE),
                    header(header::HeaderName::from_static("x-extra")),
                    String::from_utf8_lossy(&body),
                ))
            }

            App::new()
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test").route(web::to(test)))
        });

        let req = srv.post("/").freeze().unwrap();

        let mut res = req
            .extra_header(("x-extra", "1"))
            .send_json("Hello")
            .await
            .unwrap();
        assert_eq!(res.body().await.unwrap(), "application/json 1 \"Hello\"");

        // an extra header replaces a head header of the same name
        let req = srv
            .post("/")
            .insert_header((header::CONTENT_TYPE, "text/plain"))
            .freeze()
            .unwrap();

        let mut res = req
            .extra_header((header::CONTENT_TYPE, "application/json"))
            .send_body("{}")
            .await
            .unwrap();
        assert_eq!(res.body().await.unwrap(), "application/json  {}");
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_to_get_drops_body_headers() {
        let srv = actix_test::start(|| {
            async fn root(req: HttpRequest) -> HttpResponse {
                let status = match req.query_string() {
                    "303" => StatusCode::SEE_OTHER,
                    "307" => StatusCode::TEMPORARY_REDIRECT,
                    _ => StatusCode::FOUND,
                };

                HttpResponse::build(status)
                    .append_header(("location", "/test"))
                    .finish()
            }

            async fn test(req: HttpRequest) -> HttpResponse {
                let mut names = [
                    header::CONTENT_TYPE,
                    header::CONTENT_ENCODING,
                    header::CONTENT_LANGUAGE,
                    header::CONTENT_LOCATION,
                    header::EXPECT,
                ]
                .into_iter()
                .filter(|name| req.headers().contains_key(name))
                .map(|name| name.to_string())
                .collect::<Vec<_>>();
                names.insert(0, req.method().to_string());

                HttpResponse::Ok().body(names.join(" "))
            }

            App::new()
                .service(web::resource("/").route(web::to(root)))
                .service(web::resource("/test").route(web::to(test)))
        });

        // 302 changes POST to GET
        let mut res = srv
            .post("/")
            .insert_header((header::CONTENT_LANGUAGE, "en"))
            .insert_header((header::CONTENT_ENCODING, "identity"))
            .insert_header((header::CONTENT_LOCATION, "/doc"))
            .send_json(&"Hello")
            .await
            .unwrap();
        assert_eq!(res.body().await.unwrap(), "GET");

        // the extra headers of a frozen request too
        let req = srv.post("/").freeze().unwrap();
        let mut res = req.send_form(&[("a", "b")]).await.unwrap();
        assert_eq!(res.body().await.unwrap(), "GET");

        // 303 changes PUT to GET, and there is no body left to expect a 100 Continue for
        let mut res = srv
            .put("/?303")
            .insert_header((header::EXPECT, "100-continue"))
            .send_body("Hello")
            .await
            .unwrap();
        assert_eq!(res.body().await.unwrap(), "GET");

        // 307 repeats the body, so its headers stay
        let mut res = srv
            .put("/?307")
            .insert_header((header::EXPECT, "100-continue"))
            .send_json(&"Hello")
            .await
            .unwrap();
        assert_eq!(res.body().await.unwrap(), "PUT content-type expect");
    }
}
