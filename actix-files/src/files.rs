use std::{
    borrow::Cow,
    cell::RefCell,
    ffi::{OsStr, OsString},
    fmt, io,
    path::{Path, PathBuf},
    rc::Rc,
};

use actix_service::{boxed, IntoServiceFactory, ServiceFactory, ServiceFactoryExt as _};
use actix_web::{
    dev::{
        AppService, HttpServiceFactory, RequestHead, ResourceDef, ServiceRequest, ServiceResponse,
    },
    error::Error,
    guard::Guard,
    http::header::DispositionType,
    HttpRequest,
};
use futures_core::future::LocalBoxFuture;

use crate::{
    directory_listing, named,
    service::{FilesService, FilesServiceInner},
    Directory, DirectoryRenderer, HiddenFilesPolicy, HttpNewService, MimeOverride, PathFilter,
};

/// Static files handling service.
///
/// `Files` service must be registered with `App::service()` method.
///
/// # Examples
/// ```
/// use actix_web::App;
/// use actix_files::Files;
///
/// let app = App::new()
///     .service(Files::new("/static", "."));
/// ```
pub struct Files {
    mount_path: String,
    directories: Vec<PathBuf>,
    index: Option<String>,
    show_index: bool,
    redirect_to_slash: bool,
    with_permanent_redirect: bool,
    default: Rc<RefCell<Option<Rc<HttpNewService>>>>,
    renderer: Rc<DirectoryRenderer>,
    mime_override: Option<Rc<MimeOverride>>,
    path_filter: Option<Rc<PathFilter>>,
    file_flags: named::Flags,
    use_guards: Option<Rc<dyn Guard>>,
    guards: Vec<Rc<dyn Guard>>,
    follow_symlinks: bool,
    hidden_files: HiddenFilesPolicy,
    try_compressed: bool,
    read_mode_threshold: u64,
}

impl fmt::Debug for Files {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Files")
    }
}

impl Clone for Files {
    fn clone(&self) -> Self {
        Self {
            directories: self.directories.clone(),
            index: self.index.clone(),
            show_index: self.show_index,
            redirect_to_slash: self.redirect_to_slash,
            with_permanent_redirect: self.with_permanent_redirect,
            default: self.default.clone(),
            renderer: self.renderer.clone(),
            file_flags: self.file_flags,
            mount_path: self.mount_path.clone(),
            mime_override: self.mime_override.clone(),
            path_filter: self.path_filter.clone(),
            use_guards: self.use_guards.clone(),
            guards: self.guards.clone(),
            follow_symlinks: self.follow_symlinks,
            hidden_files: self.hidden_files,
            try_compressed: self.try_compressed,
            read_mode_threshold: self.read_mode_threshold,
        }
    }
}

/// File serving root directories for [`Files`].
///
/// This type is used by [`Files::new`] to accept either one root directory or an ordered
/// collection of root directories.
#[derive(Debug)]
pub struct FilesDirs(Vec<PathBuf>);

impl From<&Path> for FilesDirs {
    fn from(dir: &Path) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<&PathBuf> for FilesDirs {
    fn from(dir: &PathBuf) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<PathBuf> for FilesDirs {
    fn from(dir: PathBuf) -> Self {
        Self(vec![dir])
    }
}

impl From<&str> for FilesDirs {
    fn from(dir: &str) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<&String> for FilesDirs {
    fn from(dir: &String) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<String> for FilesDirs {
    fn from(dir: String) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<&OsStr> for FilesDirs {
    fn from(dir: &OsStr) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<OsString> for FilesDirs {
    fn from(dir: OsString) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<&OsString> for FilesDirs {
    fn from(dir: &OsString) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<Box<Path>> for FilesDirs {
    fn from(dir: Box<Path>) -> Self {
        Self(vec![dir.into()])
    }
}

impl From<Cow<'_, Path>> for FilesDirs {
    fn from(dir: Cow<'_, Path>) -> Self {
        Self(vec![dir.into()])
    }
}

impl<P, const N: usize> From<[P; N]> for FilesDirs
where
    P: Into<PathBuf>,
{
    fn from(dirs: [P; N]) -> Self {
        Self(dirs.into_iter().map(Into::into).collect())
    }
}

impl<P, const N: usize> From<&[P; N]> for FilesDirs
where
    P: Clone + Into<PathBuf>,
{
    fn from(dirs: &[P; N]) -> Self {
        Self(dirs.iter().cloned().map(Into::into).collect())
    }
}

impl<P> From<&[P]> for FilesDirs
where
    P: Clone + Into<PathBuf>,
{
    fn from(dirs: &[P]) -> Self {
        Self(dirs.iter().cloned().map(Into::into).collect())
    }
}

impl<P> From<Vec<P>> for FilesDirs
where
    P: Into<PathBuf>,
{
    fn from(dirs: Vec<P>) -> Self {
        Self(dirs.into_iter().map(Into::into).collect())
    }
}

impl Files {
    /// Create new `Files` instance for a specified base directory.
    ///
    /// # Argument Order
    /// The first argument (`mount_path`) is the root URL at which the static files are served.
    /// For example, `/assets` will serve files at `example.com/assets/...`.
    ///
    /// The second argument (`serve_from`) is the location on disk that files are served from. This
    /// can be a single path or an ordered collection of paths. Relative paths are resolved from the
    /// current working directory.
    ///
    /// When multiple directories are provided, they are checked in order. The first directory that
    /// can serve the requested path is used.
    ///
    /// Directory listings are generated from the first matching directory and are not merged across
    /// roots. When [`Files::index_file()`] is configured, later roots are searched if an earlier
    /// matching directory does not contain the index file.
    ///
    /// Empty root collections never match files; requests fall through to the default handler, or
    /// return `404 Not Found` if none is configured.
    ///
    /// # Implementation Notes
    /// If the mount path is set as the root path `/`, services registered after this one will
    /// be inaccessible. Register more specific handlers and services first.
    ///
    /// If a non-empty path cannot be canonicalized at startup, `Files` logs an error and keeps
    /// the original path. This allows the directory to be created after startup.
    ///
    /// `Files` utilizes the existing Tokio thread-pool for blocking filesystem operations.
    /// The number of running threads is adjusted over time as needed, up to a maximum of 512 times
    /// the number of server [workers](actix_web::HttpServer::workers), by default.
    ///
    /// # Panics
    /// Panics if `serve_from` is an empty path or contains an empty path.
    /// Use `"."` to serve the current working directory.
    pub fn new<T: Into<FilesDirs>>(mount_path: &str, serve_from: T) -> Files {
        fn canonicalized(FilesDirs(roots): FilesDirs) -> Vec<PathBuf> {
            roots
                .into_iter()
                .map(|orig_dir| {
                    assert!(
                        !orig_dir.as_os_str().is_empty(),
                        "Files::new received an empty path in `serve_from`. \
                         Use \".\" only if you intend to serve the current working directory."
                    );

                    orig_dir.canonicalize().unwrap_or_else(|_| {
                        log::error!("Specified path is not a directory: {:?}", orig_dir);

                        // The directory may be created after startup.
                        orig_dir
                    })
                })
                .collect()
        }

        Files {
            mount_path: mount_path.trim_end_matches('/').to_owned(),
            directories: canonicalized(serve_from.into()),
            index: None,
            show_index: false,
            redirect_to_slash: false,
            with_permanent_redirect: false,
            default: Rc::new(RefCell::new(None)),
            renderer: Rc::new(directory_listing),
            mime_override: None,
            path_filter: None,
            file_flags: named::Flags::default(),
            use_guards: None,
            guards: Vec::new(),
            follow_symlinks: true,
            hidden_files: HiddenFilesPolicy::default(),
            try_compressed: false,
            read_mode_threshold: 0,
        }
    }

    /// Show files listing for directories.
    ///
    /// By default show files listing is disabled.
    ///
    /// When used with [`Files::index_file()`], files listing is shown as a fallback
    /// when the index file is not found.
    pub fn show_files_listing(mut self) -> Self {
        self.show_index = true;
        self
    }

    /// Redirects to a slash-ended path when browsing a directory.
    ///
    /// Redirects are disabled by default. When enabled, the service redirects only after it opens
    /// the index file or verifies that it can read the directory for a listing.
    ///
    /// When multiple root directories are configured, a matching directory in an earlier root can
    /// trigger a redirect before later roots are checked for a file at the same path.
    pub fn redirect_to_slash_directory(mut self) -> Self {
        self.redirect_to_slash = true;
        self
    }

    /// Redirect with permanent redirect status code (308).
    ///
    /// By default redirect with temporary redirect status code (307).
    pub fn with_permanent_redirect(mut self) -> Self {
        self.with_permanent_redirect = true;
        self
    }

    /// Set custom directory renderer.
    ///
    /// Use [`Directory::entries()`] to iterate visible directory entries without reimplementing
    /// hidden-file filtering and percent-encoding.
    pub fn files_listing_renderer<F>(mut self, f: F) -> Self
    where
        for<'r, 's> F:
            Fn(&'r Directory, &'s HttpRequest) -> Result<ServiceResponse, io::Error> + 'static,
    {
        self.renderer = Rc::new(move |dir, req, _| f(dir, req));
        self
    }

    /// Set custom directory renderer with path-filter access.
    ///
    /// Pass `path_filter` to [`Directory::entries()`] so custom renderers respect
    /// [`Files::path_filter()`] and the configured hidden-file policy.
    pub fn files_listing_renderer_with_filter<F>(mut self, f: F) -> Self
    where
        F: Fn(&Directory, &HttpRequest, Option<&PathFilter>) -> Result<ServiceResponse, io::Error>
            + 'static,
    {
        self.renderer = Rc::new(f);
        self
    }

    /// Specifies MIME override callback.
    pub fn mime_override<F>(mut self, f: F) -> Self
    where
        F: Fn(&mime::Name<'_>) -> DispositionType + 'static,
    {
        self.mime_override = Some(Rc::new(f));
        self
    }

    /// Sets whether to follow symbolic links.
    ///
    /// When disabled, a symbolic link in any path component below a configured root makes
    /// that file or directory unavailable. This also applies to index files and precompressed
    /// variants. Lookup continues in later roots as it would for a missing file.
    /// Directory listings can still show link names.
    ///
    /// The service checks paths before opening them. Use serving directories that untrusted
    /// processes cannot modify during a request.
    ///
    /// Defaults to `true`.
    ///
    /// # Examples
    ///
    /// ```
    /// use actix_files::Files;
    ///
    /// let files = Files::new("/", "./static").follow_symlinks(false);
    /// ```
    pub fn follow_symlinks(mut self, follow: bool) -> Self {
        self.follow_symlinks = follow;
        self
    }

    /// Sets path filtering closure.
    ///
    /// The path provided to the closure is relative to `serve_from` path.
    /// You can safely join this path with the `serve_from` path to get the real path.
    /// However, the real path may not exist since the filter is called before checking path existence.
    ///
    /// If the filter rejects a request path, the service calls [`Files::default_handler()`] if set.
    /// Otherwise, it returns `404 Not Found`.
    ///
    /// With [`Files::index_file()`], the filter also checks the index file path relative to the
    /// serving root. The service skips rejected index files and checks any remaining roots before
    /// showing a directory listing, if enabled.
    ///
    /// The default listing from [`Files::show_files_listing()`] also applies the filter to each
    /// visible entry. It passes the path relative to the serving root and the request head for the
    /// listing. Entry paths can contain non-UTF-8 names. If your filter requires UTF-8, return
    /// `false` when [`Path::to_str()`] returns `None`. The listing omits rejected entries.
    ///
    /// Custom renderers set with [`Files::files_listing_renderer()`] must filter their own entries.
    ///
    /// # Examples
    /// ```
    /// use actix_files::Files;
    ///
    /// // Accept only request paths with the .png extension.
    /// let images = Files::new("/images", "./static")
    ///     .path_filter(|path, _| path.extension().is_some_and(|ext| ext == "png"));
    /// ```
    pub fn path_filter<F>(mut self, f: F) -> Self
    where
        F: Fn(&Path, &RequestHead) -> bool + 'static,
    {
        self.path_filter = Some(Rc::new(f));
        self
    }

    /// Sets index file for directory requests.
    ///
    /// When a directory is requested, this value is appended to the directory's path on disk.
    /// Therefore, the index file path is relative to the served directory (the `serve_from` path
    /// passed to [`Files::new`]) and should not include the `serve_from` prefix.
    ///
    /// For example, to serve `./static/index.html` when mounting `Files::new("/", "./static")`,
    /// configure it as `.index_file("index.html")` (not `.index_file("./static/index.html")`).
    ///
    /// If the index file is not found, files listing is shown as a fallback if
    /// [`Files::show_files_listing()`] is set.
    pub fn index_file<T: Into<String>>(mut self, index: T) -> Self {
        self.index = Some(index.into());
        self
    }

    /// Sets the size threshold that determines file read mode (sync/async).
    ///
    /// When a file is smaller than the threshold (bytes), the reader will use synchronous
    /// (blocking) file reads. For larger files, it switches to async reads to avoid blocking the
    /// main thread.
    ///
    /// Tweaking this value according to your expected usage may lead to significant performance
    /// gains (or losses in other handlers, if `size` is too high).
    ///
    /// Default is 0, meaning all files are read asynchronously.
    pub fn read_mode_threshold(mut self, size: u64) -> Self {
        self.read_mode_threshold = size;
        self
    }

    /// Specifies whether to use ETag or not.
    ///
    /// Default is true.
    pub fn use_etag(mut self, value: bool) -> Self {
        self.file_flags.set(named::Flags::ETAG, value);
        self
    }

    /// Specifies whether to use Last-Modified or not.
    ///
    /// Default is true.
    pub fn use_last_modified(mut self, value: bool) -> Self {
        self.file_flags.set(named::Flags::LAST_MD, value);
        self
    }

    /// Specifies whether text responses should signal a UTF-8 encoding.
    ///
    /// Default is false (but will default to true in a future version).
    pub fn prefer_utf8(mut self, value: bool) -> Self {
        self.file_flags.set(named::Flags::PREFER_UTF8, value);
        self
    }

    /// Adds a routing guard.
    ///
    /// Use this to allow multiple chained file services that respond to strictly different
    /// properties of a request. Due to the way routing works, if a guard check returns true and the
    /// request starts being handled by the file service, it will not be able to back-out and try
    /// the next service, you will simply get a 404 (or 405) error response.
    ///
    /// To allow `POST` requests to retrieve files, see [`Files::method_guard()`].
    ///
    /// # Examples
    /// ```
    /// use actix_web::{guard::Header, App};
    /// use actix_files::Files;
    ///
    /// App::new().service(
    ///     Files::new("/","/my/site/files")
    ///         .guard(Header("Host", "example.com"))
    /// );
    /// ```
    pub fn guard<G: Guard + 'static>(mut self, guard: G) -> Self {
        self.guards.push(Rc::new(guard));
        self
    }

    /// Specifies guard to check before fetching directory listings or files.
    ///
    /// Note that this guard has no effect on routing; it's main use is to guard on the request's
    /// method just before serving the file, only allowing `GET` and `HEAD` requests by default.
    /// See [`Files::guard`] for routing guards.
    pub fn method_guard<G: Guard + 'static>(mut self, guard: G) -> Self {
        self.use_guards = Some(Rc::new(guard));
        self
    }

    /// See [`Files::method_guard`].
    #[doc(hidden)]
    #[deprecated(since = "0.6.0", note = "Renamed to `method_guard`.")]
    pub fn use_guards<G: Guard + 'static>(self, guard: G) -> Self {
        self.method_guard(guard)
    }

    /// Disable `Content-Disposition` header.
    ///
    /// By default Content-Disposition` header is enabled.
    pub fn disable_content_disposition(mut self) -> Self {
        self.file_flags.remove(named::Flags::CONTENT_DISPOSITION);
        self
    }

    /// Sets the default handler for missing paths and filesystem permission errors.
    ///
    /// If the service cannot access an index file because of its permissions, it calls this
    /// handler even when directory listings are enabled.
    ///
    /// # Examples
    /// Setting a fallback static file handler:
    /// ```
    /// use actix_files::{Files, NamedFile};
    /// use actix_web::dev::{ServiceRequest, ServiceResponse, fn_service};
    ///
    /// # fn run() -> Result<(), actix_web::Error> {
    /// let files = Files::new("/", "./static")
    ///     .index_file("index.html")
    ///     .default_handler(fn_service(|req: ServiceRequest| async {
    ///         let (req, _) = req.into_parts();
    ///         let file = NamedFile::open("./static/404.html")?;
    ///         let res = file.into_response(&req);
    ///         Ok(ServiceResponse::new(req, res))
    ///     }));
    /// # Ok(())
    /// # }
    /// ```
    pub fn default_handler<F, U>(mut self, f: F) -> Self
    where
        F: IntoServiceFactory<U, ServiceRequest>,
        U: ServiceFactory<ServiceRequest, Config = (), Response = ServiceResponse, Error = Error>
            + 'static,
    {
        // create and configure default resource
        self.default = Rc::new(RefCell::new(Some(Rc::new(boxed::factory(
            f.into_factory().map_init_err(|_| ()),
        )))));

        self
    }

    /// Sets the policy for serving hidden files and directories (leading `.` path segments).
    ///
    /// By default, the top-level `.well-known` directory is allowed and all other hidden files and
    /// directories are denied ([`HiddenFilesPolicy::AllowWellKnown`]).
    ///
    /// For more complex rules, combine [`HiddenFilesPolicy::AllowAll`] with
    /// [`Files::path_filter()`].
    pub fn hidden_files_policy(mut self, policy: HiddenFilesPolicy) -> Self {
        self.hidden_files = policy;
        self
    }

    /// Enables serving hidden files and directories, allowing a leading dots in url fragments.
    ///
    /// This is equivalent to calling [`Files::hidden_files_policy()`] with
    /// [`HiddenFilesPolicy::AllowAll`].
    #[deprecated(note = "Use `Files::hidden_files_policy(HiddenFilesPolicy::AllowAll)` instead.")]
    pub fn use_hidden_files(self) -> Self {
        self.hidden_files_policy(HiddenFilesPolicy::AllowAll)
    }

    /// Attempts to search for a suitable pre-compressed version of a file on disk before falling
    /// back to the uncompressed version.
    ///
    /// Currently, `.gz`, `.br`, and `.zst` files are supported.
    pub fn try_compressed(mut self) -> Self {
        self.try_compressed = true;
        self
    }
}

impl HttpServiceFactory for Files {
    fn register(mut self, config: &mut AppService) {
        let guards = if self.guards.is_empty() {
            None
        } else {
            let guards = std::mem::take(&mut self.guards);
            Some(
                guards
                    .into_iter()
                    .map(|guard| -> Box<dyn Guard> { Box::new(guard) })
                    .collect::<Vec<_>>(),
            )
        };

        if self.default.borrow().is_none() {
            *self.default.borrow_mut() = Some(config.default_service());
        }

        let rdef = if config.is_root() {
            ResourceDef::root_prefix(&self.mount_path)
        } else {
            ResourceDef::prefix(&self.mount_path)
        };

        config.register_service(rdef, guards, self, None)
    }
}

impl ServiceFactory<ServiceRequest> for Files {
    type Response = ServiceResponse;
    type Error = Error;
    type Config = ();
    type Service = FilesService;
    type InitError = ();
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, _: ()) -> Self::Future {
        let mut inner = FilesServiceInner {
            directories: self.directories.clone(),
            index: self.index.clone(),
            show_index: self.show_index,
            redirect_to_slash: self.redirect_to_slash,
            default: None,
            renderer: self.renderer.clone(),
            mime_override: self.mime_override.clone(),
            path_filter: self.path_filter.clone(),
            file_flags: self.file_flags,
            guards: self.use_guards.clone(),
            follow_symlinks: self.follow_symlinks,
            hidden_files: self.hidden_files,
            try_compressed: self.try_compressed,
            size_threshold: self.read_mode_threshold,
            with_permanent_redirect: self.with_permanent_redirect,
        };

        if let Some(ref default) = *self.default.borrow() {
            let fut = default.new_service(());
            Box::pin(async {
                match fut.await {
                    Ok(default) => {
                        inner.default = Some(default);
                        Ok(FilesService(Rc::new(inner)))
                    }
                    Err(_) => Err(()),
                }
            })
        } else {
            Box::pin(async move { Ok(FilesService(Rc::new(inner))) })
        }
    }
}

#[cfg(test)]
mod tests {
    use actix_web::{
        http::StatusCode,
        test::{self, TestRequest},
        App, HttpResponse,
    };

    use super::*;

    #[tokio::test(flavor = "local")]
    async fn service_debug_shows_configuration() {
        let service = Files::new("/", "./tests")
            .index_file("home.html")
            .follow_symlinks(false)
            .new_service(())
            .await
            .unwrap();

        let debug = format!("{service:?}");
        assert!(debug.starts_with("FilesService {"));
        assert!(debug.contains(r#"index: Some("home.html")"#));
        assert!(debug.contains("follow_symlinks: false"));
    }

    #[tokio::test(flavor = "local")]
    async fn custom_files_listing_renderer() {
        let srv = test::init_service(
            App::new().service(
                Files::new("/", "./tests")
                    .show_files_listing()
                    .files_listing_renderer(|dir, req| {
                        Ok(ServiceResponse::new(
                            req.clone(),
                            HttpResponse::Ok().body(dir.path.to_str().unwrap().to_owned()),
                        ))
                    }),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/").to_request();
        let res = test::call_service(&srv, req).await;

        assert_eq!(res.status(), StatusCode::OK);
        let body = test::read_body(res).await;
        let body_str = std::str::from_utf8(&body).unwrap();
        let actual_path = Path::new(&body_str);
        let expected_path = Path::new("actix-files/tests");
        assert!(
            actual_path.ends_with(expected_path),
            "body {:?} does not end with {:?}",
            actual_path,
            expected_path
        );
    }

    #[tokio::test(flavor = "local")]
    async fn custom_files_listing_renderer_uses_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("visible.txt"), "ok").unwrap();
        std::fs::write(root.path().join(".secret"), "no").unwrap();
        std::fs::write(root.path().join("skip.log"), "no").unwrap();
        std::fs::create_dir(root.path().join(".well-known")).unwrap();
        std::fs::write(root.path().join(".well-known/token"), "ok").unwrap();

        let srv = test::init_service(
            App::new().service(
                Files::new("/", root.path())
                    .show_files_listing()
                    .path_filter(|path, _| path.extension().is_none_or(|ext| ext != "log"))
                    .files_listing_renderer(|dir, req| {
                        let mut names: Vec<_> = dir
                            .entries(req)?
                            .into_iter()
                            .map(|entry| {
                                assert!(entry.url.starts_with('/'));
                                assert!(!entry.name.is_empty());
                                entry.name
                            })
                            .collect();
                        names.sort();
                        Ok(ServiceResponse::new(
                            req.clone(),
                            HttpResponse::Ok().body(names.join(",")),
                        ))
                    }),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = test::read_body(res).await;
        let names = std::str::from_utf8(&body).unwrap();
        assert!(names.contains("visible.txt"));
        assert!(names.contains(".well-known"));
        assert!(!names.contains(".secret"));
        assert!(!names.contains("skip.log"));
    }
}
