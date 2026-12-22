use actix_http::{
    header,
    uri::{Authority, Uri},
    RequestHead, Version,
};

use super::{Guard, GuardContext};
use crate::info::ForwardedInfo;

/// Creates a guard that matches requests targeting a specific host.
///
/// # Matching Host
/// By default, the guard checks the `Host` header for HTTP/1 requests and falls back to the request
/// target's host. For HTTP/2 and later, it uses the request target's host. The guard ignores the
/// port and returns false if it cannot determine the host.
///
/// # Matching Scheme
/// Use `Host(host).scheme(scheme)` to match the scheme. The guard checks the request target first,
/// then the `Host` header. For a path such as `/admin` with no explicit scheme, the guard uses the
/// listener configuration (`https` for TLS, otherwise `http`). If the scheme is unknown, the guard
/// matches on the host alone.
///
/// A matching scheme does not prove that the connection uses TLS.
///
/// # Reverse Proxies
/// The guard ignores forwarding headers by default. Use `Host(host).trust_forwarded(true)` only if
/// every request comes through a trusted proxy that removes or replaces client-supplied forwarding
/// headers. The guard does not verify the proxy's identity.
///
/// With this option enabled, the guard uses the first `host` and `proto` values from `Forwarded`.
/// For each missing value, it checks `X-Forwarded-Host` or `X-Forwarded-Proto` before applying the
/// matching rules above.
///
/// ```
/// use actix_web::guard::Host;
///
/// let guard = Host("example.com").scheme("https").trust_forwarded(true);
/// ```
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
        trust_forwarded: false,
    }
}

fn get_host_uri(req: &RequestHead, forwarded_host: Option<&str>) -> Option<Uri> {
    if let Some(host) = forwarded_host {
        return host.parse::<Authority>().ok().map(Uri::from);
    }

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
    trust_forwarded: bool,
}

impl HostGuard {
    /// Set request scheme to match
    pub fn scheme<H: AsRef<str>>(mut self, scheme: H) -> HostGuard {
        self.scheme = Some(scheme.as_ref().to_string());
        self
    }

    /// Enables matching against the host and scheme supplied by a trusted proxy.
    ///
    /// Disabled by default. Only enable this if a trusted proxy removes or replaces client-supplied
    /// `Forwarded`, `X-Forwarded-Host`, and `X-Forwarded-Proto` headers on every request.
    pub fn trust_forwarded(mut self, enabled: bool) -> Self {
        self.trust_forwarded = enabled;
        self
    }
}

impl Guard for HostGuard {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        let forwarded = if self.trust_forwarded {
            ForwardedInfo::new(ctx.head())
        } else {
            ForwardedInfo::default()
        };

        let Some(req_host_uri) = get_host_uri(ctx.head(), forwarded.host) else {
            return false;
        };

        if req_host_uri.host() != Some(self.host.as_str()) {
            return false;
        }

        if let Some(ref scheme) = self.scheme {
            let target = &ctx.head().uri;

            if let Some(actual) = forwarded
                .scheme
                .or_else(|| target.scheme_str())
                .or_else(|| req_host_uri.scheme_str())
            {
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
        let forwarded = if self.trust_forwarded {
            ", trust_forwarded=true"
        } else {
            ""
        };

        if let Some(ref scheme) = self.scheme {
            format!("Host({}, scheme={scheme}{forwarded})", self.host)
        } else {
            format!("Host({}{forwarded})", self.host)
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

        if self.trust_forwarded {
            details.push(super::GuardDetail::Generic(
                "trust_forwarded=true".to_owned(),
            ));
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
    fn forwarded_host_and_scheme_are_opt_in() {
        let req = TestRequest::get()
            .uri("http://internal/p")
            .insert_header((header::FORWARDED, r#"host="example.com:443";proto=https"#))
            .insert_header(("x-forwarded-host", "other.example.com"))
            .insert_header(("x-forwarded-proto", "http"))
            .to_srv_request();
        let ctx = req.guard_ctx();

        assert!(Host("internal").scheme("http").check(&ctx));
        assert!(!Host("example.com").check(&ctx));
        assert!(Host("example.com")
            .scheme("https")
            .trust_forwarded(true)
            .check(&ctx));
        assert!(!Host("example.com")
            .scheme("http")
            .trust_forwarded(true)
            .check(&ctx));
        assert!(!Host("internal").trust_forwarded(true).check(&ctx));
    }

    #[test]
    fn forwarded_proto_with_x_forwarded_host() {
        let req = TestRequest::get()
            .insert_header((header::HOST, "internal"))
            .insert_header((header::FORWARDED, "proto=https"))
            .insert_header(("x-forwarded-host", "example.com"))
            .to_srv_request();
        let ctx = req.guard_ctx();

        assert!(!Host("example.com").check(&ctx));
        assert!(Host("example.com")
            .scheme("https")
            .trust_forwarded(true)
            .check(&ctx));
    }

    #[test]
    fn x_forwarded_proto_with_original_host() {
        let req = TestRequest::get()
            .insert_header((header::HOST, "example.com"))
            .insert_header(("x-forwarded-proto", "https, http"))
            .to_srv_request();
        let ctx = req.guard_ctx();

        let guard = Host("example.com").scheme("https");
        assert!(!guard.check(&ctx));

        let guard = guard.trust_forwarded(true);
        assert!(guard.check(&ctx));
        assert!(!guard.trust_forwarded(false).check(&ctx));
    }

    #[test]
    fn x_forwarded_host_with_original_scheme() {
        let req = TestRequest::get()
            .uri("https://internal/p")
            .insert_header(("x-forwarded-host", "example.com:443, internal"))
            .to_srv_request();
        let ctx = req.guard_ctx();

        assert!(Host("example.com")
            .trust_forwarded(true)
            .scheme("https")
            .check(&ctx));
        assert!(!Host("example.com")
            .trust_forwarded(true)
            .scheme("http")
            .check(&ctx));
    }

    #[test]
    fn trust_forwarded_without_forwarding_headers() {
        let req = TestRequest::get().to_srv_request();
        assert!(!Host("localhost")
            .trust_forwarded(true)
            .check(&req.guard_ctx()));

        let req = TestRequest::get()
            .version(Version::HTTP_2)
            .uri("https://example.com/p")
            .insert_header((header::HOST, "other.example.com"))
            .to_srv_request();
        assert!(Host("example.com")
            .scheme("https")
            .trust_forwarded(true)
            .check(&req.guard_ctx()));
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

        let host = host.trust_forwarded(true);
        assert_eq!(
            host.name(),
            "Host(example.com, scheme=https, trust_forwarded=true)"
        );
        assert!(host.details().unwrap().iter().any(|detail| matches!(
            detail, crate::guard::GuardDetail::Generic(value) if value == "trust_forwarded=true"
        )));
    }
}
