use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
    str::FromStr,
};

#[expect(deprecated, reason = "preserve the public ready future type")]
use actix_utils::future::{ready, Ready};
use actix_web::{dev::Payload, FromRequest, HttpRequest};

use crate::{error::UriSegmentError, HiddenFilesPolicy};

/// Secure path traversal guard.
///
/// This struct parses a request-uri [`PathBuf`](std::path::PathBuf).
#[derive(Debug, PartialEq, Eq)]
pub struct PathBufWrap(PathBuf);

impl_more::impl_as_ref!(PathBufWrap => Path);

impl FromStr for PathBufWrap {
    type Err = UriSegmentError;

    fn from_str(path: &str) -> Result<Self, Self::Err> {
        Self::parse_path_with_policy(path, HiddenFilesPolicy::Deny)
    }
}

impl PathBufWrap {
    /// Parse a safe path from the unprocessed tail of a supplied
    /// [`HttpRequest`](actix_web::HttpRequest), given the choice of allowing hidden files to be
    /// considered valid segments.
    ///
    /// This uses [`HttpRequest::match_info`](actix_web::HttpRequest::match_info) and
    /// [`Path::unprocessed`](actix_web::dev::Path::unprocessed), which returns the part of the
    /// path not matched by route patterns. This is useful for mounted services (eg. `Files`),
    /// where only the tail should be parsed.
    ///
    /// Path traversal is guarded by this method.
    #[inline]
    pub fn parse_unprocessed_req(
        req: &HttpRequest,
        hidden_files: bool,
    ) -> Result<Self, UriSegmentError> {
        let policy = if hidden_files {
            HiddenFilesPolicy::AllowAll
        } else {
            HiddenFilesPolicy::Deny
        };

        Self::parse_unprocessed_req_with_policy(req, policy)
    }

    /// Parse a safe path from the unprocessed tail of a supplied
    /// [`HttpRequest`](actix_web::HttpRequest) using the given [`HiddenFilesPolicy`].
    ///
    /// Path traversal is guarded by this method.
    #[inline]
    pub fn parse_unprocessed_req_with_policy(
        req: &HttpRequest,
        policy: HiddenFilesPolicy,
    ) -> Result<Self, UriSegmentError> {
        Self::parse_path_with_policy(req.match_info().unprocessed(), policy)
    }

    /// Parse a safe path from the full request path of a supplied
    /// [`HttpRequest`](actix_web::HttpRequest), given the choice of allowing hidden files to be
    /// considered valid segments.
    ///
    /// This uses [`HttpRequest::path`](actix_web::HttpRequest::path), and is more appropriate
    /// for non-mounted handlers that want the entire request path.
    ///
    /// Path traversal is guarded by this method.
    #[inline]
    pub fn parse_req_path(req: &HttpRequest, hidden_files: bool) -> Result<Self, UriSegmentError> {
        let policy = if hidden_files {
            HiddenFilesPolicy::AllowAll
        } else {
            HiddenFilesPolicy::Deny
        };

        Self::parse_req_path_with_policy(req, policy)
    }

    /// Parse a safe path from the full request path of a supplied
    /// [`HttpRequest`](actix_web::HttpRequest) using the given [`HiddenFilesPolicy`].
    ///
    /// Path traversal is guarded by this method.
    #[inline]
    pub fn parse_req_path_with_policy(
        req: &HttpRequest,
        policy: HiddenFilesPolicy,
    ) -> Result<Self, UriSegmentError> {
        Self::parse_path_with_policy(req.path(), policy)
    }

    /// Parse a path, giving the choice of allowing hidden files to be considered valid segments.
    ///
    /// Path traversal is guarded by this method.
    #[deprecated(note = "Use `PathBufWrap::parse_path_with_policy()` instead.")]
    pub fn parse_path(path: &str, hidden_files: bool) -> Result<Self, UriSegmentError> {
        let policy = if hidden_files {
            HiddenFilesPolicy::AllowAll
        } else {
            HiddenFilesPolicy::Deny
        };

        Self::parse_path_with_policy(path, policy)
    }

    /// Parse a path using the given [`HiddenFilesPolicy`].
    ///
    /// Path traversal is guarded by this method.
    pub fn parse_path_with_policy(
        path: &str,
        policy: HiddenFilesPolicy,
    ) -> Result<Self, UriSegmentError> {
        let mut buf = PathBuf::new();

        // equivalent to `path.split('/').count()`
        let mut segment_count = path.matches('/').count() + 1;

        // we can decode the whole path here (instead of per-segment decoding)
        // because we will reject `%2F` in paths using `segment_count`.
        let path = percent_encoding::percent_decode_str(path)
            .decode_utf8()
            .map_err(|_| UriSegmentError::NotValidUtf8)?;

        // disallow decoding `%2F` into `/`
        if let Cow::Owned(ref path) = path {
            if segment_count != path.matches('/').count() + 1 {
                return Err(UriSegmentError::BadChar('/'));
            }
        }

        for segment in path.split('/') {
            let is_first_segment = buf.as_os_str().is_empty();

            if segment == "." {
                return Err(UriSegmentError::BadStart('.'));
            } else if segment == ".." {
                segment_count -= 1;
                buf.pop();
            } else if !policy.allows_segment(segment, is_first_segment) {
                return Err(UriSegmentError::BadStart('.'));
            } else if segment.starts_with('*') {
                return Err(UriSegmentError::BadStart('*'));
            } else if segment.ends_with(':') {
                return Err(UriSegmentError::BadEnd(':'));
            } else if segment.ends_with('>') {
                return Err(UriSegmentError::BadEnd('>'));
            } else if segment.ends_with('<') {
                return Err(UriSegmentError::BadEnd('<'));
            } else if segment.is_empty() {
                segment_count -= 1;
                continue;
            } else if cfg!(windows) && segment.contains('\\') {
                return Err(UriSegmentError::BadChar('\\'));
            } else if cfg!(windows) && segment.contains(':') {
                return Err(UriSegmentError::BadChar(':'));
            } else {
                buf.push(segment)
            }
        }

        // make sure we agree with stdlib parser
        for (i, component) in buf.components().enumerate() {
            assert!(
                matches!(component, Component::Normal(_)),
                "component `{:?}` is not normal",
                component
            );
            assert!(i < segment_count);
        }

        Ok(PathBufWrap(buf))
    }
}

#[expect(deprecated, reason = "preserve the public ready future type")]
impl FromRequest for PathBufWrap {
    type Error = UriSegmentError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        // Uses the unprocessed tail of the request path and disallows hidden files.
        ready(req.match_info().unprocessed().parse())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_buf() {
        assert_eq!(
            PathBufWrap::from_str("/test/.tt").map(|t| t.0),
            Err(UriSegmentError::BadStart('.'))
        );
        assert_eq!(
            PathBufWrap::from_str("/test/*tt").map(|t| t.0),
            Err(UriSegmentError::BadStart('*'))
        );
        assert_eq!(
            PathBufWrap::from_str("/test/tt:").map(|t| t.0),
            Err(UriSegmentError::BadEnd(':'))
        );
        assert_eq!(
            PathBufWrap::from_str("/test/tt<").map(|t| t.0),
            Err(UriSegmentError::BadEnd('<'))
        );
        assert_eq!(
            PathBufWrap::from_str("/test/tt>").map(|t| t.0),
            Err(UriSegmentError::BadEnd('>'))
        );
        assert_eq!(
            PathBufWrap::from_str("/seg1/seg2/").unwrap().0,
            PathBuf::from_iter(vec!["seg1", "seg2"])
        );
        assert_eq!(
            PathBufWrap::from_str("/seg1/../seg2/").unwrap().0,
            PathBuf::from_iter(vec!["seg2"])
        );
    }

    #[test]
    #[expect(deprecated, reason = "test deprecated parse_path shim")]
    fn test_parse_path() {
        assert_eq!(
            PathBufWrap::parse_path("/test/.tt", false).map(|t| t.0),
            Err(UriSegmentError::BadStart('.'))
        );

        assert_eq!(
            PathBufWrap::parse_path("/test/.tt", true).unwrap().0,
            PathBuf::from_iter(vec!["test", ".tt"])
        );

        assert_eq!(
            PathBufWrap::parse_path("/test/./file.txt", true).map(|t| t.0),
            Err(UriSegmentError::BadStart('.'))
        );
    }

    #[test]
    fn test_parse_path_with_policy() {
        let policy = HiddenFilesPolicy::AllowWellKnown;

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/.well-known/acme-challenge/token", policy)
                .unwrap()
                .0,
            PathBuf::from_iter(vec![".well-known", "acme-challenge", "token"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/sub/../.well-known/security.txt", policy)
                .unwrap()
                .0,
            PathBuf::from_iter(vec![".well-known", "security.txt"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/.well-known/.secret", policy),
            Err(UriSegmentError::BadStart('.'))
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/sub/.well-known/token", policy),
            Err(UriSegmentError::BadStart('.'))
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/.env", policy),
            Err(UriSegmentError::BadStart('.'))
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/.well-known/token", HiddenFilesPolicy::Deny),
            Err(UriSegmentError::BadStart('.'))
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/.env", HiddenFilesPolicy::AllowAll)
                .unwrap()
                .0,
            PathBuf::from_iter(vec![".env"])
        );
    }

    #[test]
    fn path_traversal() {
        assert_eq!(
            PathBufWrap::parse_path_with_policy("/../README.md", HiddenFilesPolicy::Deny)
                .unwrap()
                .0,
            PathBuf::from_iter(vec!["README.md"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("/../README.md", HiddenFilesPolicy::AllowAll)
                .unwrap()
                .0,
            PathBuf::from_iter(vec!["README.md"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy(
                "/../../../../../../../../../../etc/passwd",
                HiddenFilesPolicy::Deny,
            )
            .unwrap()
            .0,
            PathBuf::from_iter(vec!["etc/passwd"])
        );
    }

    #[test]
    fn encoded_slash_is_rejected() {
        assert_eq!(
            PathBufWrap::parse_path_with_policy("/test%2Ffile.txt", HiddenFilesPolicy::Deny),
            Err(UriSegmentError::BadChar('/'))
        );
    }

    #[test]
    #[cfg_attr(windows, should_panic)]
    fn windows_drive_traversal() {
        // detect issues in windows that could lead to path traversal
        // see <https://github.com/SergioBenitez/Rocket/issues/1949

        assert_eq!(
            PathBufWrap::parse_path_with_policy("C:test.txt", HiddenFilesPolicy::Deny)
                .unwrap()
                .0,
            PathBuf::from_iter(vec!["C:test.txt"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy("C:../whatever", HiddenFilesPolicy::Deny)
                .unwrap()
                .0,
            PathBuf::from_iter(vec!["C:../whatever"])
        );

        assert_eq!(
            PathBufWrap::parse_path_with_policy(":test.txt", HiddenFilesPolicy::Deny)
                .unwrap()
                .0,
            PathBuf::from_iter(vec![":test.txt"])
        );
    }
}
