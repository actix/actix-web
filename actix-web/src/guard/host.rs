use actix_http::{header, uri::Uri, RequestHead, Version};

use super::{Guard, GuardContext};

/// Creates a guard that matches requests targeting a specific host.
///
/// # Matching Host
/// This guard will:
/// - match against the `Host` header, if present;
/// - fall-back to matching against the request target's host, if present;
/// - return false if host cannot be determined;
///
/// # Matching Scheme
/// Use `Host(host).scheme(scheme)` to match the scheme. The guard checks the request target first,
/// then the `Host` header. For a path such as `/admin` with no explicit scheme, the guard uses the
/// listener configuration (`https` for TLS, otherwise `http`). If the scheme is unknown, the guard
/// matches on the host alone.
///
/// A matching scheme does not prove that the connection uses TLS.
///
/// # Examples
/// The `Host` guard can be used to set up a form of [virtual hosting] within a single app.
/// Overlapping scope prefixes are usually discouraged, but when combined with non-overlapping guard
/// definitions they become safe to use in this way. Without these host guards, only routes under
/// the first-to-be-defined scope would be accessible. You can test this locally using `127.0.0.1`
/// and `localhost` as the `Host` guards.
/// ```
/// use actix_web::{web, http::Method, guard, App, HttpResponse};
///
/// App::new()
///     .service(
///         web::scope("")
///             .guard(guard::Host("www.rust-lang.org"))
///             .default_service(web::to(|| async {
///                 HttpResponse::Ok().body("marketing site")
///             })),
///     )
///     .service(
///         web::scope("")
///             .guard(guard::Host("play.rust-lang.org"))
///             .default_service(web::to(|| async {
///                 HttpResponse::Ok().body("playground frontend")
///             })),
///     );
/// ```
///
/// The following example routes requests with the `https` scheme to a separate handler.
/// ```
/// use actix_web::{web, guard::Host, HttpResponse};
///
/// web::scope("/admin")
///     .guard(Host("admin.rust-lang.org").scheme("https"))
///     .default_service(web::to(|| async {
///         HttpResponse::Ok().body("admin dashboard")
///     }));
/// ```
///
/// [virtual hosting]: https://en.wikipedia.org/wiki/Virtual_hosting
#[allow(non_snake_case)]
pub fn Host(host: impl AsRef<str>) -> HostGuard {
    HostGuard {
        host: host.as_ref().to_string(),
        scheme: None,
    }
}

fn get_host_uri(req: &RequestHead) -> Option<Uri> {
    req.headers
        .get(header::HOST)
        .and_then(|host_value| host_value.to_str().ok())
        .filter(|_| req.version < Version::HTTP_2)
        .or_else(|| req.uri.host())
        .and_then(|host| host.parse().ok())
}

#[doc(hidden)]
pub struct HostGuard {
    host: String,
    scheme: Option<String>,
}

impl HostGuard {
    /// Set request scheme to match
    pub fn scheme<H: AsRef<str>>(mut self, scheme: H) -> HostGuard {
        self.scheme = Some(scheme.as_ref().to_string());
        self
    }
}

impl Guard for HostGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        // parse host URI from header or request target
        let req_host_uri = match get_host_uri(ctx.head()) {
            Some(uri) => uri,

            // no match if host cannot be determined
            None => return false,
        };

        match req_host_uri.host() {
            // fall through to scheme checks
            Some(uri_host) if self.host == uri_host => {}

            // Either:
            // - request's host does not match guard's host;
            // - It was possible that the parsed URI from request target did not contain a host.
            _ => return false,
        }

        if let Some(ref scheme) = self.scheme {
            let target = &ctx.head().uri;

            if let Some(actual) = target.scheme_str().or_else(|| req_host_uri.scheme_str()) {
                return scheme == actual;
            }

            // An origin-form target only contains the path and optional query.
            if target.path().starts_with('/') {
                let actual = if ctx.req.app_config().secure() {
                    "https"
                } else {
                    "http"
                };

                return scheme == actual;
            }
        }

        // all conditions passed
        true
    }

    #[cfg(feature = "experimental-introspection")]
    fn name(&self) -> String {
        if let Some(ref scheme) = self.scheme {
            format!("Host({}, scheme={})", self.host, scheme)
        } else {
            format!("Host({})", self.host)
        }
    }

    #[cfg(feature = "experimental-introspection")]
    fn details(&self) -> Option<Vec<super::GuardDetail>> {
        let mut details = vec![super::GuardDetail::Headers(vec![(
            "host".to_string(),
            self.host.clone(),
        )])];

        if let Some(ref scheme) = self.scheme {
            details.push(super::GuardDetail::Generic(format!("scheme={scheme}")));
        }

        Some(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::TestRequest;

    #[test]
    fn host_not_from_header_if_http2() {
        let req = TestRequest::default()
            .uri("www.rust-lang.org")
            .insert_header((
                header::HOST,
                header::HeaderValue::from_static("www.example.com"),
            ))
            .to_srv_request();

        let host = Host("www.example.com");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org");
        assert!(!host.check(&req.guard_ctx()));

        let req = TestRequest::default()
            .version(actix_http::Version::HTTP_2)
            .uri("www.rust-lang.org")
            .insert_header((
                header::HOST,
                header::HeaderValue::from_static("www.example.com"),
            ))
            .to_srv_request();

        let host = Host("www.example.com");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org");
        assert!(host.check(&req.guard_ctx()));
    }

    #[test]
    fn host_scheme_from_request_target() {
        let http = Host("example.com").scheme("http");
        let https = Host("example.com").scheme("https");

        for scheme in ["http", "https"] {
            let uri = format!("{scheme}://example.com/p");

            for req in [
                TestRequest::get()
                    .uri(&uri)
                    .insert_header((header::HOST, "example.com")),
                TestRequest::get().uri(&uri),
            ] {
                let req = req.to_srv_request();
                let ctx = req.guard_ctx();

                assert_eq!(req.connection_info().scheme(), scheme);
                assert_eq!(http.check(&ctx), scheme == "http");
                assert_eq!(https.check(&ctx), scheme == "https");
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn host_scheme_from_secure_listener() {
        use actix_service::{IntoServiceFactory as _, ServiceFactory as _};

        use crate::{dev::AppConfig, test::call_service, web, App, HttpResponse};

        let http = web::get().guard(Host("example.com").scheme("http"));
        let https = web::get().guard(Host("example.com").scheme("https"));

        let app = App::new()
            .route("/", http.to(HttpResponse::BadRequest))
            .route("/", https.to(HttpResponse::Ok))
            .into_factory()
            .new_service(AppConfig::default().with_secure(true))
            .await
            .unwrap();

        let req = TestRequest::get()
            .insert_header((header::HOST, "example.com"))
            .to_request();

        assert!(call_service(&app, req).await.status().is_success());
    }

    #[test]
    fn host_from_header() {
        let req = TestRequest::default()
            .insert_header((
                header::HOST,
                header::HeaderValue::from_static("www.rust-lang.org"),
            ))
            .to_srv_request();

        let host = Host("www.rust-lang.org");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org").scheme("http");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org").scheme("https");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org").scheme("https");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("crates.io");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("localhost");
        assert!(!host.check(&req.guard_ctx()));
    }

    #[test]
    fn host_without_header() {
        let req = TestRequest::default()
            .uri("www.rust-lang.org")
            .to_srv_request();

        let host = Host("www.rust-lang.org");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org").scheme("https");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org").scheme("https");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("crates.io");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("localhost");
        assert!(!host.check(&req.guard_ctx()));
    }

    #[test]
    fn host_scheme() {
        let req = TestRequest::default()
            .insert_header((
                header::HOST,
                header::HeaderValue::from_static("https://www.rust-lang.org"),
            ))
            .to_srv_request();

        let host = Host("www.rust-lang.org").scheme("https");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org");
        assert!(host.check(&req.guard_ctx()));

        let host = Host("www.rust-lang.org").scheme("http");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("blog.rust-lang.org").scheme("https");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("crates.io").scheme("https");
        assert!(!host.check(&req.guard_ctx()));

        let host = Host("localhost");
        assert!(!host.check(&req.guard_ctx()));
    }

    #[cfg(feature = "experimental-introspection")]
    #[test]
    fn host_guard_details_include_host_and_scheme() {
        let host = Host("example.com").scheme("https");
        let details = host.details().expect("Missing guard details");

        assert!(details.iter().any(|detail| match detail {
            crate::guard::GuardDetail::Headers(headers) => headers
                .iter()
                .any(|(name, value)| name == "host" && value == "example.com"),
            _ => false,
        }));
        assert!(details.iter().any(|detail| match detail {
            crate::guard::GuardDetail::Generic(value) => value == "scheme=https",
            _ => false,
        }));
        assert_eq!(host.name(), "Host(example.com, scheme=https)");
    }
}
