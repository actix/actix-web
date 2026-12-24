use super::{Guard, GuardContext};
use crate::http::header::{Accept, Quality};

/// A guard that verifies that an `Accept` header is present and it contains a compatible MIME type.
///
/// An exception is that matching `*/*` must be explicitly enabled because most browsers send this
/// as part of their `Accept` header for almost every request.
///
/// A pattern such as `image/*` matches if the client accepts any image subtype. For example,
/// `Accept: image/png` passes the guard, as does `Accept: image/*, image/png;q=0` because the client
/// still accepts other image formats.
///
/// For a concrete type, the most specific matching media range decides the outcome. The guard fails
/// when that range has a quality value of 0, so `Acceptable::new(mime::APPLICATION_JSON)` rejects
/// `Accept: application/*, application/json;q=0`.
///
/// # Examples
/// ```
/// use actix_web::{guard::Acceptable, web, HttpResponse};
///
/// web::resource("/images")
///     .guard(Acceptable::new(mime::IMAGE_STAR))
///     .default_service(web::to(|| async {
///         HttpResponse::Ok().body("only called when image responses are acceptable")
///     }));
/// ```
#[derive(Debug, Clone)]
pub struct Acceptable {
    mime: mime::Mime,

    /// Whether to match `*/*` mime type.
    ///
    /// Defaults to false because it's not very useful otherwise.
    match_star_star: bool,

    /// Whether to match structured syntax suffixes, such as `+json`.
    ///
    /// Defaults to false because the handler must be able to serve the concrete media type that
    /// matched, rather than only the configured MIME type.
    match_structured_suffix: bool,
}

impl Acceptable {
    /// Constructs new `Acceptable` guard with the given `mime` type/pattern.
    pub fn new(mime: mime::Mime) -> Self {
        Self {
            mime,
            match_star_star: false,
            match_structured_suffix: false,
        }
    }

    /// Allows `*/*` in the `Accept` header to pass the guard check.
    pub fn match_star_star(mut self) -> Self {
        self.match_star_star = true;
        self
    }

    /// Allows structured syntax suffixes of the configured subtype to pass the guard check.
    ///
    /// For example, `Acceptable::new(mime::APPLICATION_JSON).match_structured_suffix(true)` also
    /// matches `application/problem+json`. The handler must be able to serve the concrete media
    /// type that matched.
    pub fn match_structured_suffix(mut self, enabled: bool) -> Self {
        self.match_structured_suffix = enabled;
        self
    }
}

impl Guard for Acceptable {
    fn check(&self, ctx: &GuardContext<'_>) -> bool {
        let accept = match ctx.header::<Accept>() {
            Some(hdr) => hdr,
            None => return false,
        };

        let target_type = self.mime.type_();
        let target_subtype = self.mime.subtype();
        let wildcard_subtype = target_type != mime::STAR
            && target_subtype == mime::STAR
            && self.mime.suffix().is_none();

        // The most specific matching media range decides the outcome, so that, for example,
        // `application/json;q=0` takes precedence over `application/*` (RFC 9110 §12.5.1).
        let mut best_match = None;
        let mut has_acceptable_suffix = false;

        for item in &accept.0 {
            // A rejected subtype does not rule out other subtypes of the same type.
            if wildcard_subtype
                && item.item.type_() == target_type
                && item.item.subtype() != mime::STAR
                && item.item.suffix() != Some(mime::STAR)
                && item.quality > Quality::ZERO
            {
                return true;
            }

            if self.match_structured_suffix
                && self.mime.suffix().is_none()
                && target_subtype != mime::STAR
                && item.item.type_() == target_type
                && item.item.subtype() != mime::STAR
                && item.item.subtype() != target_subtype
                && item.item.suffix() == Some(target_subtype)
            {
                if item.quality > Quality::ZERO {
                    has_acceptable_suffix = true;
                }
                continue;
            }

            let specificity = match (item.item.type_(), item.item.subtype()) {
                _ if item.item.essence_str() == self.mime.essence_str() => 2,
                // `subtype()` returns `*` for `*+xml`, but only a bare `*` is a wildcard.
                (_, mime::STAR) if item.item.suffix().is_some() => continue,
                (typ, mime::STAR) if typ == target_type => 1,
                (mime::STAR, mime::STAR) if self.match_star_star => 0,
                _ => continue,
            };

            // media type parameters are not compared, so among equally specific ranges the
            // highest quality value is used
            best_match = best_match.max(Some((specificity, item.quality)));
        }

        // a quality value of 0 means "not acceptable" (RFC 9110 §12.4.2)
        has_acceptable_suffix || matches!(best_match, Some((_, quality)) if quality > Quality::ZERO)
    }

    #[cfg(feature = "experimental-introspection")]
    fn name(&self) -> String {
        let mut options = String::new();
        if self.match_star_star {
            options.push_str(", match_star_star=true");
        }
        if self.match_structured_suffix {
            options.push_str(", match_structured_suffix=true");
        }
        format!("Acceptable({}{})", self.mime, options)
    }

    #[cfg(feature = "experimental-introspection")]
    fn details(&self) -> Option<Vec<super::GuardDetail>> {
        let mut details = Vec::new();
        details.push(super::GuardDetail::Generic(format!("mime={}", self.mime)));
        if self.match_star_star {
            details.push(super::GuardDetail::Generic(
                "match_star_star=true".to_string(),
            ));
        }
        if self.match_structured_suffix {
            details.push(super::GuardDetail::Generic(
                "match_structured_suffix=true".to_string(),
            ));
        }
        Some(details)
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::{http::header, test::TestRequest};

    #[test]
    fn test_acceptable() {
        let req = TestRequest::default().to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/json"))
            .to_srv_request();
        assert!(Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "text/html, application/json"))
            .to_srv_request();
        assert!(Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));
    }

    #[test_case("image/png", true; "png")]
    #[test_case("image/webp", true; "webp")]
    #[test_case("image/svg+xml", true; "svg with suffix")]
    #[test_case("image/*", true; "image wildcard")]
    #[test_case("image/avif,image/webp,*/*;q=0.8", true; "list with fallback")]
    #[test_case("image/*;q=0, image/png;q=0.5", true; "allowed png")]
    #[test_case("image/png;q=0, image/*", true; "allowed wildcard")]
    #[test_case("image/png;q=0", false; "excluded png")]
    #[test_case("image/*+xml", false; "suffix wildcard")]
    #[test_case("text/html", false; "other media type")]
    #[test_case("*/*", false; "any media type")]
    fn test_acceptable_wildcard_subtype(accept: &str, expected: bool) {
        let guard = Acceptable::new(mime::IMAGE_STAR);

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, accept))
            .to_srv_request();

        assert_eq!(guard.check(&req.guard_ctx()), expected, "{accept}");
    }

    #[test]
    fn test_acceptable_zero_quality() {
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/json;q=0"))
            .to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/*;q=0"))
            .to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/*;q=0"))
            .to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON)
            .match_star_star()
            .check(&req.guard_ctx()));

        // more specific range takes precedence, regardless of order
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/*, application/json;q=0"))
            .to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/*, application/json;q=0"))
            .to_srv_request();
        assert!(!Acceptable::new(mime::APPLICATION_JSON)
            .match_star_star()
            .check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/*;q=0, application/json;q=0.5"))
            .to_srv_request();
        assert!(Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/*;q=0, application/*"))
            .to_srv_request();
        assert!(Acceptable::new(mime::APPLICATION_JSON)
            .match_star_star()
            .check(&req.guard_ctx()));

        // parameters are not compared, so an equally specific non-zero range still passes
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "text/html;level=1;q=0, text/html"))
            .to_srv_request();
        assert!(Acceptable::new(mime::TEXT_HTML).check(&req.guard_ctx()));
    }

    #[test]
    fn test_acceptable_star() {
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "text/html, */*;q=0.8"))
            .to_srv_request();

        assert!(Acceptable::new(mime::APPLICATION_JSON)
            .match_star_star()
            .check(&req.guard_ctx()));
    }

    #[test_case("application/problem+json", true; "exact match")]
    #[test_case("application/Problem+JSON; charset=utf-8", true; "mixed case with charset")]
    #[test_case("application/problem+xml", false; "different suffix")]
    #[test_case("application/problem", false; "missing suffix")]
    #[test_case("application/*", true; "wildcard")]
    #[test_case("application/*, application/problem+xml;q=0", true; "wildcard excluding xml")]
    fn test_acceptable_suffixed_target(accept: &str, expected: bool) {
        let guard = Acceptable::new("application/problem+json".parse().unwrap());

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, accept))
            .to_srv_request();

        assert_eq!(guard.check(&req.guard_ctx()), expected, "{accept}");
    }

    #[test_case("application/xml", false; "xml")]
    #[test_case("application/*", true; "application wildcard")]
    #[test_case("application/*+xml", false; "xml suffix wildcard")]
    fn test_acceptable_suffix_wildcard(accept: &str, expected: bool) {
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, accept))
            .to_srv_request();

        let guard = Acceptable::new(mime::APPLICATION_JSON);
        assert_eq!(guard.check(&req.guard_ctx()), expected, "{accept}");

        let guard = guard.match_structured_suffix(true);
        assert_eq!(guard.check(&req.guard_ctx()), expected, "{accept}");
    }

    #[test]
    fn test_acceptable_structured_suffix() {
        let guard = || Acceptable::new(mime::APPLICATION_JSON).match_structured_suffix(true);

        for accept in ["application/problem+json", "application/vnd.example+json"] {
            let req = TestRequest::default()
                .insert_header((header::ACCEPT, accept))
                .to_srv_request();
            assert!(guard().check(&req.guard_ctx()), "{accept}");
        }

        for accept in ["application/problem+json", "application/vnd.example+json"] {
            let req = TestRequest::default()
                .insert_header((header::ACCEPT, accept))
                .to_srv_request();
            assert!(!Acceptable::new(mime::APPLICATION_JSON).check(&req.guard_ctx()));
            assert!(!Acceptable::new(mime::APPLICATION_JSON)
                .match_structured_suffix(false)
                .check(&req.guard_ctx()));
        }

        for accept in ["text/example+json", "application/atom+xml"] {
            let req = TestRequest::default()
                .insert_header((header::ACCEPT, accept))
                .to_srv_request();
            assert!(!guard().check(&req.guard_ctx()), "{accept}");
        }

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/problem+json;q=0"))
            .to_srv_request();
        assert!(!guard().check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/*, application/json;q=0"))
            .to_srv_request();
        assert!(!guard().match_star_star().check(&req.guard_ctx()));

        // q=0 on a structured-suffix subtype does not block wildcard or plain fallback
        for accept in [
            "application/*, application/problem+json;q=0",
            "application/problem+json;q=0, application/*",
            "application/*, application/*+json;q=0",
        ] {
            let req = TestRequest::default()
                .insert_header((header::ACCEPT, accept))
                .to_srv_request();
            assert!(guard().check(&req.guard_ctx()), "{accept}");
        }

        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/*, application/problem+json;q=0"))
            .to_srv_request();
        assert!(guard().match_star_star().check(&req.guard_ctx()));

        let req = TestRequest::default()
            .insert_header((
                header::ACCEPT,
                "application/json;q=0, application/problem+json",
            ))
            .to_srv_request();
        assert!(guard().check(&req.guard_ctx()));

        // A guard whose target already has a suffix does not treat its subtype as a suffix
        let problem_guard = Acceptable::new("application/problem+json".parse().unwrap())
            .match_structured_suffix(true);
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/vnd.foo+problem"))
            .to_srv_request();
        assert!(!problem_guard.check(&req.guard_ctx()));

        // Wildcard targets do not match `+*` suffixes
        let star_guard =
            Acceptable::new("application/*".parse().unwrap()).match_structured_suffix(true);
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "application/foo+*"))
            .to_srv_request();
        assert!(!star_guard.check(&req.guard_ctx()));
        let star_star_guard = Acceptable::new(mime::STAR_STAR).match_structured_suffix(true);
        let req = TestRequest::default()
            .insert_header((header::ACCEPT, "*/foo+*"))
            .to_srv_request();
        assert!(!star_star_guard.check(&req.guard_ctx()));
    }

    #[cfg(feature = "experimental-introspection")]
    #[test]
    fn acceptable_guard_details_include_mime() {
        let guard = Acceptable::new(mime::APPLICATION_JSON)
            .match_star_star()
            .match_structured_suffix(true);
        let details = guard.details().expect("Missing guard details");

        assert!(details.iter().any(|detail| match detail {
            crate::guard::GuardDetail::Generic(value) => value == "match_star_star=true",
            _ => false,
        }));
        assert!(details.iter().any(|detail| match detail {
            crate::guard::GuardDetail::Generic(value) => value == "match_structured_suffix=true",
            _ => false,
        }));
        let expected = format!("mime={}", mime::APPLICATION_JSON);
        assert!(details.iter().any(|detail| match detail {
            crate::guard::GuardDetail::Generic(value) => value == &expected,
            _ => false,
        }));
        assert_eq!(
            guard.name(),
            format!(
                "Acceptable({}, match_star_star=true, match_structured_suffix=true)",
                mime::APPLICATION_JSON
            )
        );
    }
}
