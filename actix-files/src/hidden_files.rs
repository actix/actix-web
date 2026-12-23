use std::path::{self, Path};

/// Policy for serving hidden files and directories (leading `.` path segments).
///
/// Pass this policy to [`Files::hidden_files_policy()`](crate::Files::hidden_files_policy). By
/// default, [`Files`](crate::Files) allows the top-level `.well-known` directory and denies all
/// other hidden files and directories ([`HiddenFilesPolicy::AllowWellKnown`]).
///
/// For more complex rules, combine [`HiddenFilesPolicy::AllowAll`] with
/// [`Files::path_filter()`](crate::Files::path_filter).
///
/// # Examples
/// ```
/// use actix_files::{Files, HiddenFilesPolicy};
/// use actix_web::App;
///
/// let app = App::new().service(
///     Files::new("/", ".").hidden_files_policy(HiddenFilesPolicy::Deny),
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum HiddenFilesPolicy {
    /// Deny all hidden files and directories.
    Deny,

    /// Allow the top-level `.well-known` directory (RFC 8615), while denying all other hidden
    /// files and directories.
    ///
    /// Nested hidden paths (such as `sub/.well-known` or `.well-known/.secret`) remain denied.
    ///
    /// This is the default policy.
    #[default]
    AllowWellKnown,

    /// Allow all hidden files and directories.
    AllowAll,
}

impl HiddenFilesPolicy {
    /// Returns true if a single non-`.`/`..` URI segment is allowed at the given position.
    pub(crate) fn allows_segment(self, segment: &str, is_first_segment: bool) -> bool {
        match self {
            Self::Deny => !segment.starts_with('.'),

            Self::AllowWellKnown => {
                !segment.starts_with('.') || (is_first_segment && segment == ".well-known")
            }

            Self::AllowAll => true,
        }
    }

    /// Returns true if a canonicalized path is allowed relative to the serving root.
    pub(crate) fn allows_resolved_path(self, directory: &Path, resolved: &Path) -> bool {
        match self {
            Self::AllowAll => true,

            Self::Deny => {
                let relative = resolved.strip_prefix(directory).unwrap_or(resolved);

                !relative.components().any(|component| {
                    matches!(
                        component,
                        path::Component::Normal(name) if name.as_encoded_bytes().starts_with(b".")
                    )
                })
            }

            Self::AllowWellKnown => match resolved.strip_prefix(directory) {
                Ok(relative) => !relative.components().enumerate().any(|(idx, component)| {
                    matches!(
                        component,
                        path::Component::Normal(name)
                            if name.as_encoded_bytes().starts_with(b".")
                                && !(idx == 0 && name.as_encoded_bytes() == b".well-known")
                    )
                }),

                Err(_) => !resolved.components().any(|component| {
                    matches!(
                        component,
                        path::Component::Normal(name) if name.as_encoded_bytes().starts_with(b".")
                    )
                }),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use actix_web::{
        http::StatusCode,
        test::{self, TestRequest},
        web::Bytes,
        App,
    };

    use super::HiddenFilesPolicy;
    use crate::Files;

    #[tokio::test(flavor = "local")]
    async fn hidden_files_policy_for_root_created_after_startup() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let root = std::path::Path::new(dir.path().file_name().unwrap()).join("static");
        let srv = test::init_service(App::new().service(Files::new("/", &root))).await;

        fs::create_dir_all(root.join(".well-known")).unwrap();
        fs::write(root.join(".well-known/token"), "token").unwrap();
        fs::write(root.join("public.txt"), "public").unwrap();

        for uri in ["/public.txt", "/.well-known/token"] {
            let req = TestRequest::with_uri(uri).to_request();
            let resp = test::call_service(&srv, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_hidden_files_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(root.join("public.txt"), "public").unwrap();
        fs::write(root.join(".env"), "secret").unwrap();

        let well_known = root.join(".well-known");
        fs::create_dir_all(well_known.join("acme-challenge")).unwrap();
        fs::write(well_known.join("acme-challenge/token"), "acme-ok").unwrap();
        fs::write(well_known.join(".secret"), "nested-secret").unwrap();

        let nested_well_known = root.join("sub/.well-known");
        fs::create_dir_all(&nested_well_known).unwrap();
        fs::write(nested_well_known.join("token"), "nested-wk").unwrap();

        // Default policy (AllowWellKnown) allows top-level .well-known and rejects other dotfiles
        let srv = test::init_service(App::new().service(Files::new("/", root))).await;

        let req = TestRequest::with_uri("/public.txt").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let req = TestRequest::with_uri("/.well-known/acme-challenge/token").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"acme-ok"));

        for blocked_uri in ["/.env", "/.well-known/.secret", "/sub/.well-known/token"] {
            let req = TestRequest::with_uri(blocked_uri).to_request();
            let resp = test::call_service(&srv, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected {blocked_uri} to be rejected"
            );
        }

        // Explicit Deny rejects .well-known
        let deny_srv = test::init_service(
            App::new().service(Files::new("/", root).hidden_files_policy(HiddenFilesPolicy::Deny)),
        )
        .await;
        let req = TestRequest::with_uri("/.well-known/acme-challenge/token").to_request();
        let resp = test::call_service(&deny_srv, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // AllowAll serves all hidden files
        let allow_all_srv = test::init_service(
            App::new()
                .service(Files::new("/", root).hidden_files_policy(HiddenFilesPolicy::AllowAll)),
        )
        .await;
        for allowed_uri in ["/.env", "/.well-known/.secret", "/sub/.well-known/token"] {
            let req = TestRequest::with_uri(allowed_uri).to_request();
            let resp = test::call_service(&allow_all_srv, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "expected {allowed_uri} to be served under AllowAll"
            );
        }
    }
}
