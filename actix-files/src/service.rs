use std::{
    ffi::OsStr,
    fmt, fs, io,
    path::{Path, PathBuf},
    rc::Rc,
};

use actix_web::{
    body::BoxBody,
    dev::{self, Service, ServiceRequest, ServiceResponse},
    error::Error,
    guard::Guard,
    http::{header, Method},
    web, HttpResponse,
};
use futures_core::future::LocalBoxFuture;

use crate::{
    named, Directory, DirectoryRenderer, FilesError, HiddenFilesPolicy, HttpService, MimeOverride,
    NamedFile, PathBufWrap, PathFilter,
};

/// Assembled file serving service.
#[derive(Clone)]
pub struct FilesService(pub(crate) Rc<FilesServiceInner>);

impl_more::impl_deref!(FilesService => FilesServiceInner);

impl fmt::Debug for FilesService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(inner) = self;
        let FilesServiceInner {
            directories,
            index,
            show_index,
            redirect_to_slash,
            default: _,
            renderer: _,
            mime_override: _,
            path_filter: _,
            file_flags,
            guards: _,
            follow_symlinks,
            hidden_files,
            try_compressed,
            size_threshold,
            with_permanent_redirect,
        } = inner.as_ref();

        f.debug_struct("FilesService")
            .field("directories", directories)
            .field("index", index)
            .field("show_index", show_index)
            .field("redirect_to_slash", redirect_to_slash)
            .field("with_permanent_redirect", with_permanent_redirect)
            .field("file_flags", file_flags)
            .field("follow_symlinks", follow_symlinks)
            .field("hidden_files", hidden_files)
            .field("try_compressed", try_compressed)
            .field("size_threshold", size_threshold)
            .finish_non_exhaustive()
    }
}

pub struct FilesServiceInner {
    pub(crate) directories: Vec<PathBuf>,
    pub(crate) index: Option<String>,
    pub(crate) show_index: bool,
    pub(crate) redirect_to_slash: bool,
    pub(crate) default: Option<HttpService>,
    pub(crate) renderer: Rc<DirectoryRenderer>,
    pub(crate) mime_override: Option<Rc<MimeOverride>>,
    pub(crate) path_filter: Option<Rc<PathFilter>>,
    pub(crate) file_flags: named::Flags,
    pub(crate) guards: Option<Rc<dyn Guard>>,
    pub(crate) follow_symlinks: bool,
    pub(crate) hidden_files: HiddenFilesPolicy,
    pub(crate) try_compressed: bool,
    pub(crate) size_threshold: u64,
    pub(crate) with_permanent_redirect: bool,
}

impl fmt::Debug for FilesServiceInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilesServiceInner").finish_non_exhaustive()
    }
}

impl FilesService {
    /// Checks a path for symbolic links below the serving root.
    ///
    /// Skips the check when link following is enabled. Otherwise, checks each component
    /// of `path` after `directory`, including the final entry.
    ///
    /// Returns [`io::ErrorKind::NotFound`] if `path` does not start with `directory` or
    /// if a checked component is a symbolic link. Returns any error from reading metadata.
    fn check_symlinks(&self, directory: &Path, path: &Path) -> io::Result<()> {
        if self.follow_symlinks {
            return Ok(());
        }

        let mut current = directory.to_owned();
        let relative = path
            .strip_prefix(directory)
            .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "Symbolic link disabled"))?;

        for component in relative.components() {
            current.push(component);

            if current.symlink_metadata()?.is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Symbolic link disabled",
                ));
            }
        }

        Ok(())
    }

    /// Opens a file after checking its path.
    ///
    /// `directory` is the canonical path of the configured serving root.
    fn open_named_file(&self, directory: &Path, path: &Path) -> io::Result<NamedFile> {
        let resolved = self.canonicalize_path(directory, path)?;
        let md = resolved.metadata()?;

        // Check before opening because Windows returns PermissionDenied when opening a directory.
        if md.is_dir() {
            return Err(io::Error::from(io::ErrorKind::IsADirectory));
        }

        if !md.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Not a regular file",
            ));
        }

        NamedFile::open(path)
    }

    /// Resolves a path and applies the hidden-file policy to the resolved names.
    ///
    /// `directory` must be the canonical path of the configured serving root. Components below
    /// that root are validated against [`HiddenFilesPolicy`]. If the resolved path is outside the
    /// root, all of its components are checked unless [`HiddenFilesPolicy::AllowAll`] is set.
    ///
    /// Returns [`io::ErrorKind::NotFound`] for a disallowed hidden path, or an error from
    /// [`Path::canonicalize()`] if the path cannot be resolved.
    fn canonicalize_path(&self, directory: &Path, path: &Path) -> io::Result<PathBuf> {
        self.check_symlinks(directory, path)?;

        let resolved = path.canonicalize()?;

        if !self.hidden_files.allows_resolved_path(directory, &resolved) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "hidden file"));
        }

        Ok(resolved)
    }

    /// Calls the default handler for missing paths and permission errors, or returns an empty 404
    /// if no handler is configured. Other I/O errors produce an empty 500. Only errors from the
    /// default handler propagate.
    async fn handle_err(
        &self,
        err: io::Error,
        req: ServiceRequest,
    ) -> Result<ServiceResponse, Error> {
        log::debug!("error handling {}: {}", req.path(), err);

        // Mask permission errors like missing paths so callers cannot probe for forbidden files
        // (RFC 9110 §15.5.4).
        if is_path_miss(&err) || err.kind() == io::ErrorKind::PermissionDenied {
            if let Some(ref default) = self.default {
                return default.call(req).await;
            }

            return Ok(req.into_response(HttpResponse::NotFound().finish()));
        }

        // Preserve genuine server/I/O failures as 500 without leaking raw OS error messages.
        Ok(req.into_response(HttpResponse::InternalServerError().finish()))
    }

    /// Serves the selected representation with the configured file flags and encoding headers.
    fn serve_named_file(
        &self,
        req: ServiceRequest,
        mut named_file: NamedFile,
        encoding: header::ContentEncoding,
    ) -> ServiceResponse {
        if let Some(ref mime_override) = self.mime_override {
            let new_disposition = mime_override(&named_file.content_type.type_());
            named_file.content_disposition.disposition = new_disposition;
        }

        named_file.flags = self.file_flags;

        let (req, _) = req.into_parts();
        let mut res = named_file
            .read_mode_threshold(self.size_threshold)
            .into_response(&req);

        let header_value = match encoding {
            header::ContentEncoding::Brotli => Some("br"),
            header::ContentEncoding::Gzip => Some("gzip"),
            header::ContentEncoding::Zstd => Some("zstd"),
            header::ContentEncoding::Identity => None,
            // Only variants in SUPPORTED_PRECOMPRESSION_ENCODINGS can occur here
            _ => unreachable!(),
        };

        if let Some(header_value) = header_value {
            if res.status().is_success() {
                res.headers_mut().insert(
                    header::CONTENT_ENCODING,
                    header::HeaderValue::from_static(header_value),
                );
            }
        }

        if self.try_compressed {
            // Response representation varies by Accept-Encoding whenever pre-compressed files are
            // considered, including uncompressed fallbacks and requests without Accept-Encoding.
            res.headers_mut().append(
                header::VARY,
                header::HeaderValue::from_static("accept-encoding"),
            );
        }

        ServiceResponse::new(req, res)
    }

    /// Tries compressed representations before opening the original file.
    ///
    /// Returns [`FileLookup::Found`] with the selected file and encoding. Returns
    /// [`FileLookup::NotAcceptable`] only if the original file opens but no encoding is acceptable.
    /// Only errors from `open_identity` propagate.
    fn open_file(
        &self,
        req: &ServiceRequest,
        directory: &Path,
        path: &Path,
        open_identity: impl FnOnce() -> io::Result<NamedFile>,
    ) -> io::Result<FileLookup> {
        if self.try_compressed {
            match find_compressed(req, path, self, directory) {
                found @ FileLookup::Found(..) => return Ok(found),
                FileLookup::NotAcceptable => {
                    // Only report 406 if the original file exists and can be opened.
                    open_identity()?;
                    return Ok(FileLookup::NotAcceptable);
                }
                FileLookup::Fallback => {}
            }
        }

        Ok(FileLookup::Found(
            open_identity()?,
            header::ContentEncoding::Identity,
        ))
    }

    /// Looks up the index file for the directory at `path`.
    ///
    /// Returns [`FileLookup::Fallback`] if no index is configured or the path filter rejects it.
    /// A missing index file returns `NotFound`. Other errors from [`Self::open_file()`] include
    /// `IsADirectory` and `PermissionDenied`.
    fn find_index(
        &self,
        req: &ServiceRequest,
        directory: &Path,
        path: &Path,
    ) -> io::Result<FileLookup> {
        let Some(index) = &self.index else {
            return Ok(FileLookup::Fallback);
        };

        let index_path = path.join(index);

        if let Some(filter) = &self.path_filter {
            if !index_path
                .strip_prefix(directory)
                .is_ok_and(|relative| filter(relative, req.head()))
            {
                return Ok(FileLookup::Fallback);
            }
        }

        self.open_file(req, directory, &index_path, || {
            self.open_named_file(directory, &index_path)
        })
    }

    /// Returns `Some` with a same-origin redirect that adds a trailing slash and keeps the query.
    /// Returns `None` if redirects are disabled or the request path already ends in `/`.
    fn slash_redirect_response(&self, req: &ServiceRequest) -> Option<HttpResponse> {
        if !self.redirect_to_slash || req.path().ends_with('/') {
            return None;
        }

        // Start with one slash so browsers keep the current host. Browsers
        // also treat a leading backslash as a slash in HTTP URLs.
        let path = req.path().trim_start_matches('/');
        let (prefix, path) = match path.strip_prefix('\\') {
            Some(rest) => ("/%5C", rest),
            None => ("/", path),
        };

        let redirect_to = match req.uri().query() {
            Some(query) => format!("{prefix}{path}/?{query}"),
            None => format!("{prefix}{path}/"),
        };

        let response = if self.with_permanent_redirect {
            HttpResponse::PermanentRedirect()
        } else {
            HttpResponse::TemporaryRedirect()
        }
        .insert_header((header::LOCATION, redirect_to))
        .finish();

        Some(response)
    }

    /// Renders a directory listing. Routes renderer errors through [`Self::handle_err()`] so only
    /// an error from the default handler propagates.
    async fn show_index(
        &self,
        req: ServiceRequest,
        dir: Directory,
    ) -> Result<ServiceResponse, Error> {
        match (self.renderer)(&dir, req.request(), self.path_filter.as_deref()) {
            Ok(res) => Ok(res),
            Err(err) => self.handle_err(err, req).await,
        }
    }

    /// Searches the configured roots in order for a validated relative path. When an index is
    /// configured, a later index takes precedence over the first available listing.
    ///
    /// File access errors become HTTP responses. Only errors from the default handler propagate.
    async fn serve_path(
        &self,
        req: ServiceRequest,
        relative: &Path,
    ) -> Result<ServiceResponse, Error> {
        let mut last_miss = None;
        let mut first_index_listing = None;
        let mut found_unrenderable_dir = false;
        let mut found_not_acceptable = false;

        for directory in &self.directories {
            let path = directory.join(relative);
            let resolved = self.canonicalize_path(directory, &path);
            let md = resolved.as_ref().ok().and_then(|p| p.metadata().ok());
            let is_dir = md.as_ref().is_some_and(|m| m.is_dir());

            let result = if is_dir {
                let index = self.find_index(&req, directory, &path);

                // Both outcomes require an accessible index, even when its encoding is rejected.
                if matches!(index, Ok(FileLookup::Found(..) | FileLookup::NotAcceptable)) {
                    if let Some(response) = self.slash_redirect_response(&req) {
                        return Ok(req.into_response(response));
                    }
                }

                index
            } else {
                // A compressed file can exist without the original.
                self.open_file(&req, directory, &path, || {
                    resolved?;

                    if md.is_some_and(|m| !m.is_file()) {
                        return Err(io::Error::new(
                            io::ErrorKind::NotFound,
                            "Not a regular file",
                        ));
                    }

                    NamedFile::open(&path)
                })
            };

            match result {
                Ok(FileLookup::Found(file, encoding)) => {
                    return Ok(self.serve_named_file(req, file, encoding));
                }
                Ok(FileLookup::NotAcceptable) => {
                    found_not_acceptable = true;
                    continue;
                }
                Ok(FileLookup::Fallback) => {
                    if self.index.is_none() {
                        found_unrenderable_dir = true;
                    }
                }
                Err(err) if is_dir && err.kind() == io::ErrorKind::IsADirectory => {
                    found_unrenderable_dir = true;
                }
                Err(err) if is_path_miss(&err) => last_miss = Some(err),
                Err(err) => return self.handle_err(err, req).await,
            }

            if is_dir && self.show_index && first_index_listing.is_none() {
                if let Some(response) = self.slash_redirect_response(&req) {
                    if let Err(err) = check_listing_access(path).await {
                        return self.handle_err(err, req).await;
                    }

                    return Ok(req.into_response(response));
                }

                let dir = Directory::with_options(
                    directory.to_path_buf(),
                    path,
                    self.hidden_files,
                    self.path_filter.clone(),
                );

                if self.index.is_none() {
                    return self.show_index(req, dir).await;
                }

                // A later root can still supply an index.
                first_index_listing = Some(dir);
            }
        }

        if found_not_acceptable {
            return Ok(req.into_response(
                HttpResponse::NotAcceptable()
                    .insert_header((header::VARY, "accept-encoding"))
                    .finish(),
            ));
        }

        if let Some(dir) = first_index_listing {
            return self.show_index(req, dir).await;
        }

        if found_unrenderable_dir {
            return if let Some(ref default) = self.default {
                default.call(req).await
            } else {
                Ok(ServiceResponse::from_err(
                    FilesError::IsDirectory,
                    req.into_parts().0,
                ))
            };
        }

        let err = last_miss
            .filter(|err| err.kind() == io::ErrorKind::NotFound)
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "No such file"));

        self.handle_err(err, req).await
    }
}

/// Opens the directory without reading its entries before redirecting to a listing.
///
/// Propagates [`fs::read_dir()`] errors. A failed blocking task returns [`io::ErrorKind::Other`].
async fn check_listing_access(path: PathBuf) -> io::Result<()> {
    web::block(move || fs::read_dir(path).map(drop))
        .await
        .map_err(io::Error::other)?
}

fn is_path_miss(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::InvalidFilename
            | io::ErrorKind::InvalidInput
    )
}

impl Service<ServiceRequest> for FilesService {
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    dev::always_ready!();

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let is_method_valid = if let Some(guard) = &self.guards {
            // execute user defined guards
            (**guard).check(&req.guard_ctx())
        } else {
            // default behavior
            matches!(*req.method(), Method::HEAD | Method::GET)
        };

        let this = self.clone();

        Box::pin(async move {
            if !is_method_valid {
                let mut res = HttpResponse::MethodNotAllowed();
                res.insert_header(header::ContentType(mime::TEXT_PLAIN_UTF_8));
                if this.guards.is_none() {
                    res.insert_header(header::Allow(vec![Method::GET, Method::HEAD]));
                }
                return Ok(req.into_response(
                    res.body("Request did not meet this resource's requirements."),
                ));
            }

            let path_on_disk = match PathBufWrap::parse_path_with_policy(
                req.match_info().unprocessed(),
                this.hidden_files,
            ) {
                Ok(item) => item,
                Err(err) => return Ok(req.error_response(err)),
            };

            if let Some(filter) = &this.path_filter {
                if !filter(path_on_disk.as_ref(), req.head()) {
                    if let Some(ref default) = this.default {
                        return default.call(req).await;
                    } else {
                        return Ok(req.into_response(HttpResponse::NotFound().finish()));
                    }
                }
            }

            this.serve_path(req, path_on_disk.as_ref()).await
        })
    }
}

/// Flate doesn't have an accepted file extension, so it is not included here.
const SUPPORTED_PRECOMPRESSION_ENCODINGS: &[header::ContentEncoding] = &[
    header::ContentEncoding::Brotli,
    header::ContentEncoding::Gzip,
    header::ContentEncoding::Zstd,
    header::ContentEncoding::Identity,
];

#[allow(clippy::large_enum_variant)]
enum FileLookup {
    Found(NamedFile, header::ContentEncoding),
    /// Try the original file after compression lookup, or a listing after index lookup.
    Fallback,
    NotAcceptable,
}

/// Searches disk for an acceptable alternate encoding of the content at the given path, as
/// preferred by the request's `Accept-Encoding` header.
///
/// Skips files that fail to open. Returns [`FileLookup::Fallback`] to try the original file or
/// [`FileLookup::NotAcceptable`] if negotiation rejects every remaining encoding.
fn find_compressed(
    req: &ServiceRequest,
    original_path: &Path,
    service: &FilesService,
    directory: &Path,
) -> FileLookup {
    use actix_web::HttpMessage;
    use header::{AcceptEncoding, ContentEncoding, Encoding};

    // Retrieve the content type and content disposition based on the original filename. If we
    // can't get these successfully, don't even try to find a compressed file.
    let (content_type, content_disposition) =
        match crate::named::get_content_type_and_disposition(original_path) {
            Ok(values) => values,
            Err(_) => return FileLookup::Fallback,
        };

    let Some(accept_encoding) = req.get_header::<AcceptEncoding>() else {
        return FileLookup::Fallback;
    };

    let mut supported = SUPPORTED_PRECOMPRESSION_ENCODINGS
        .iter()
        .copied()
        .map(Encoding::Known)
        .collect::<Vec<_>>();

    // Only move the original content-type/disposition into the chosen compressed file once.
    let mut content_type = Some(content_type);
    let mut content_disposition = Some(content_disposition);

    loop {
        // Select next acceptable encoding (honouring q=0 rejections) from remaining supported set.
        let Some(chosen) = accept_encoding.negotiate(supported.iter()) else {
            return FileLookup::NotAcceptable;
        };

        let encoding = match chosen {
            Encoding::Known(enc) => enc,
            // No supported encoding should ever be unknown here.
            Encoding::Unknown(_) => return FileLookup::Fallback,
        };

        // Identity indicates there is no acceptable pre-compressed representation.
        if encoding == ContentEncoding::Identity {
            return FileLookup::Fallback;
        }

        let extension = match encoding {
            ContentEncoding::Brotli => ".br",
            ContentEncoding::Gzip => ".gz",
            ContentEncoding::Zstd => ".zst",
            ContentEncoding::Identity => unreachable!(),
            // Only variants in SUPPORTED_PRECOMPRESSION_ENCODINGS can occur here.
            _ => unreachable!(),
        };

        let mut compressed_path = original_path.to_owned();
        let Some(mut filename) = compressed_path.file_name().map(OsStr::to_owned) else {
            return FileLookup::Fallback;
        };

        filename.push(extension);
        compressed_path.set_file_name(filename);

        match service.open_named_file(directory, &compressed_path) {
            Ok(mut named_file) => {
                named_file.content_type = content_type.take().unwrap();
                named_file.content_disposition = content_disposition.take().unwrap();
                return FileLookup::Found(named_file, encoding);
            }
            // Ignore errors while searching disk for a suitable encoding.
            Err(_) => {
                supported.retain(|enc| enc != &chosen);
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::{path::Path, process::Command};

    use actix_web::{
        http::{header, StatusCode},
        test, App,
    };

    use crate::{
        fixtures::{dir, file, temp_dir},
        Files, HiddenFilesPolicy,
    };

    fn short_name(path: &Path) -> String {
        let output = Command::new("cmd")
            .args([
                "/D",
                "/C",
                "for %I in (\"%ACTIX_ALIAS_TEST_PATH%\") do @echo %~snxI",
            ])
            .env("ACTIX_ALIAS_TEST_PATH", path)
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "Short-name lookup should succeed for {path:?}"
        );

        let name = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        assert!(
            !name.is_empty() && !name.starts_with('.'),
            "Path {path:?} should have a nonempty short name without a leading dot, got {name:?}"
        );
        assert_eq!(
            path.canonicalize().unwrap(),
            path.with_file_name(&name).canonicalize().unwrap(),
            "Short name {name:?} should resolve to {path:?}"
        );

        name
    }

    #[tokio::test(flavor = "local")]
    #[ignore = "requires an NTFS temporary directory with 8.3 name creation enabled"]
    async fn hidden_short_names() {
        let temp = temp_dir([
            file(".static/public.txt", "public"),
            file(".static/.env", "secret"),
            file(".static/.git/config", "secret"),
            file(".static/.git/index.html", "secret"),
            file(".static/.git/only.gz", "compressed secret"),
            dir(".static/.git/empty"),
            file(".static/.config.gz", "compressed secret"),
        ]);
        let root = temp.join(".static");

        let env = short_name(&root.join(".env"));
        let git = short_name(&root.join(".git"));
        let compressed = short_name(&root.join(".config.gz"));
        let compressed_stem = Path::new(&compressed)
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap();

        for allow_hidden in [false, true] {
            let mut files = Files::new("/", &root)
                .index_file("index.html")
                .show_files_listing()
                .try_compressed();

            if allow_hidden {
                files = files.hidden_files_policy(HiddenFilesPolicy::AllowAll);
            }

            let app = test::init_service(App::new().service(files)).await;

            let req = test::TestRequest::with_uri("/public.txt").to_request();
            assert_eq!(
                test::call_service(&app, req).await.status(),
                StatusCode::OK,
                "Public files should be served with allow_hidden={allow_hidden}"
            );

            for uri in [
                format!("/{env}"),
                format!("/{git}/config"),
                format!("/{git}/"),
                format!("/{git}/only"),
                format!("/{git}/empty/"),
                format!("/{compressed_stem}"),
            ] {
                let req = test::TestRequest::with_uri(&uri)
                    .insert_header((header::ACCEPT_ENCODING, "gzip"))
                    .to_request();
                let res = test::call_service(&app, req).await;

                assert_eq!(
                    res.status(),
                    if allow_hidden {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    },
                    "Request to {uri} should return the expected status for allow_hidden={allow_hidden}"
                );
            }
        }
    }
}
