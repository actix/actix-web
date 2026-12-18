use std::{net::SocketAddr, rc::Rc};

use actix_service::{boxed, IntoServiceFactory, ServiceFactory, ServiceFactoryExt as _};

use crate::{
    data::Data,
    dev::{Extensions, ResourceDef},
    error::Error,
    guard::Guard,
    resource::Resource,
    rmap::ResourceMap,
    route::Route,
    service::{
        AppServiceFactory, BoxedHttpServiceFactory, HttpServiceFactory, ServiceFactoryWrapper,
        ServiceRequest, ServiceResponse,
    },
};

type Guards = Vec<Box<dyn Guard>>;

/// Application configuration
pub struct AppService {
    config: AppConfig,
    root: bool,
    default: Rc<BoxedHttpServiceFactory>,
    #[allow(clippy::type_complexity)]
    services: Vec<(
        ResourceDef,
        BoxedHttpServiceFactory,
        Option<Guards>,
        Option<Rc<ResourceMap>>,
    )>,
    #[cfg(feature = "experimental-introspection")]
    pub current_prefix: String,
    #[cfg(feature = "experimental-introspection")]
    pub(crate) introspector:
        std::rc::Rc<std::cell::RefCell<crate::introspection::IntrospectionCollector>>,
    #[cfg(feature = "experimental-introspection")]
    pub(crate) scope_id_stack: Vec<usize>,
    #[cfg(feature = "experimental-introspection")]
    pending_scope_id: Option<usize>,
}

impl AppService {
    /// Crate server settings instance.
    pub(crate) fn new(config: AppConfig, default: Rc<BoxedHttpServiceFactory>) -> Self {
        AppService {
            config,
            default,
            root: true,
            services: Vec::new(),
            #[cfg(feature = "experimental-introspection")]
            current_prefix: "".to_string(),
            #[cfg(feature = "experimental-introspection")]
            introspector: std::rc::Rc::new(std::cell::RefCell::new(
                crate::introspection::IntrospectionCollector::new(),
            )),
            #[cfg(feature = "experimental-introspection")]
            scope_id_stack: Vec::new(),
            #[cfg(feature = "experimental-introspection")]
            pending_scope_id: None,
        }
    }

    /// Check if root is being configured
    pub fn is_root(&self) -> bool {
        self.root
    }

    #[allow(clippy::type_complexity)]
    #[cfg(feature = "experimental-introspection")]
    pub(crate) fn into_services(
        self,
    ) -> (
        AppConfig,
        Vec<(
            ResourceDef,
            BoxedHttpServiceFactory,
            Option<Guards>,
            Option<Rc<ResourceMap>>,
        )>,
        std::rc::Rc<std::cell::RefCell<crate::introspection::IntrospectionCollector>>,
    ) {
        (self.config, self.services, self.introspector)
    }

    #[allow(clippy::type_complexity)]
    #[cfg(not(feature = "experimental-introspection"))]
    pub(crate) fn into_services(
        self,
    ) -> (
        AppConfig,
        Vec<(
            ResourceDef,
            BoxedHttpServiceFactory,
            Option<Guards>,
            Option<Rc<ResourceMap>>,
        )>,
    ) {
        (self.config, self.services)
    }

    /// Clones inner config and default service, returning new `AppService` with empty service list
    /// marked as non-root.
    pub(crate) fn clone_config(&self) -> Self {
        AppService {
            config: self.config.clone(),
            default: Rc::clone(&self.default),
            services: Vec::new(),
            root: false,
            #[cfg(feature = "experimental-introspection")]
            current_prefix: self.current_prefix.clone(),
            #[cfg(feature = "experimental-introspection")]
            introspector: std::rc::Rc::clone(&self.introspector),
            #[cfg(feature = "experimental-introspection")]
            scope_id_stack: self.scope_id_stack.clone(),
            #[cfg(feature = "experimental-introspection")]
            pending_scope_id: None,
        }
    }

    /// Maps factories registered by the callback without changing routing metadata.
    pub(crate) fn map_registered_services(
        &mut self,
        register: impl FnOnce(&mut Self),
        map: impl Fn(BoxedHttpServiceFactory) -> BoxedHttpServiceFactory,
    ) {
        let start = self.services.len();
        register(self);

        let services = self.services.split_off(start);
        self.services.extend(
            services
                .into_iter()
                .map(|(rdef, factory, guards, nested)| (rdef, map(factory), guards, nested)),
        );
    }

    /// Returns reference to configuration.
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Returns default handler factory.
    pub fn default_service(&self) -> Rc<BoxedHttpServiceFactory> {
        Rc::clone(&self.default)
    }

    /// Register HTTP service.
    pub fn register_service<F, S>(
        &mut self,
        rdef: ResourceDef,
        guards: Option<Vec<Box<dyn Guard>>>,
        factory: F,
        nested: Option<Rc<ResourceMap>>,
    ) where
        F: IntoServiceFactory<S, ServiceRequest>,
        S: ServiceFactory<
                ServiceRequest,
                Response = ServiceResponse,
                Error = Error,
                Config = (),
                InitError = (),
            > + 'static,
    {
        #[cfg(feature = "experimental-introspection")]
        {
            use std::borrow::Borrow;

            // Extract methods and guards for introspection
            let guard_list: &[Box<dyn Guard>] = guards.borrow().as_ref().map_or(&[], |v| &v[..]);
            let methods = guard_list
                .iter()
                .flat_map(|g| g.details().unwrap_or_default())
                .flat_map(|d| {
                    if let crate::guard::GuardDetail::HttpMethods(v) = d {
                        v.into_iter()
                            .filter_map(|s| s.parse().ok())
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    }
                })
                .collect::<Vec<_>>();
            let guard_names = guard_list.iter().map(|g| g.name()).collect::<Vec<_>>();
            let guard_details = crate::introspection::guard_reports_from_iter(guard_list.iter());

            let is_resource = nested.is_none();
            let full_paths = crate::introspection::expand_patterns(&self.current_prefix, &rdef);
            let patterns = rdef
                .pattern_iter()
                .map(|pattern| pattern.to_string())
                .collect::<Vec<_>>();
            let resource_name = rdef.name().map(|name| name.to_string());
            let is_prefix = rdef.is_prefix();
            let scope_id = if nested.is_some() {
                self.pending_scope_id.take()
            } else {
                None
            };
            let parent_scope_id = self.scope_id_stack.last().copied();

            for full_path in full_paths {
                let info = crate::introspection::RouteInfo::new(
                    full_path,
                    methods.clone(),
                    guard_names.clone(),
                    guard_details.clone(),
                    patterns.clone(),
                    resource_name.clone(),
                );
                self.introspector.borrow_mut().register_service(
                    info,
                    is_resource,
                    is_prefix,
                    scope_id,
                    parent_scope_id,
                );
            }
        }

        self.services
            .push((rdef, boxed::factory(factory.into_factory()), guards, nested));
    }

    /// Update the current path prefix.
    #[cfg(feature = "experimental-introspection")]
    pub(crate) fn update_prefix(&mut self, prefix: &str) {
        let next = ResourceDef::root_prefix(prefix);

        if self.current_prefix.is_empty() {
            self.current_prefix = next.pattern().unwrap_or("").to_string();
            return;
        }

        let current = ResourceDef::root_prefix(&self.current_prefix);
        let joined = current.join(&next);
        self.current_prefix = joined.pattern().unwrap_or("").to_string();
    }

    #[cfg(feature = "experimental-introspection")]
    pub(crate) fn prepare_scope_id(&mut self) -> usize {
        let scope_id = self.introspector.borrow_mut().next_scope_id();
        self.pending_scope_id = Some(scope_id);
        scope_id
    }
}

/// Connection settings for an application.
///
/// [`HttpServer`](crate::HttpServer) supplies these settings automatically. If you serve an
/// [`App`](crate::App) with a custom server, create a separate configuration for each listener.
///
/// # Security
///
/// These settings describe the server's configuration. They do not enable TLS or enforce
/// transport security.
///
/// Incorrect settings can cause generated URLs to use an insecure scheme or an unintended host.
///
/// The configured scheme and host are fallbacks. Request headers and the request URI can take
/// precedence over these settings. See [`ConnectionInfo`](crate::dev::ConnectionInfo) for details.
///
/// When generating security-sensitive URLs, such as password reset links, use a trusted origin
/// or validate the generated URL against one.
#[must_use]
#[derive(Debug, Clone)]
pub struct AppConfig {
    secure: bool,
    host: String,
    addr: SocketAddr,
}

impl AppConfig {
    /// Creates a configuration for a plain HTTP listener bound to `local_addr`.
    ///
    /// The host defaults to the listener's IP address and port. Use [`with_host()`](Self::with_host())
    /// to supply a different host and [`with_secure()`](Self::with_secure()) for a TLS listener.
    ///
    /// # Examples
    ///
    /// ```
    /// use actix_web::dev::AppConfig;
    ///
    /// let local_addr = "127.0.0.1:8443".parse().unwrap();
    /// let config = AppConfig::new(local_addr);
    ///
    /// assert_eq!(config.local_addr(), local_addr);
    /// assert_eq!(config.host(), "127.0.0.1:8443");
    /// assert!(!config.secure());
    ///
    /// let config = config.with_secure(true).with_host("example.com");
    ///
    /// assert!(config.secure());
    /// assert_eq!(config.host(), "example.com");
    /// ```
    pub fn new(local_addr: SocketAddr) -> Self {
        Self::from_parts(false, local_addr.to_string(), local_addr)
    }

    /// Sets whether the listener uses TLS.
    ///
    /// This setting determines the fallback URL scheme when the request supplies none.
    /// Configure TLS separately on the server.
    pub fn with_secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    /// Sets the fallback host for URL generation.
    ///
    /// Supply a hostname with an optional port, without a scheme or path.
    /// See [`ConnectionInfo::host()`](crate::dev::ConnectionInfo::host()) for the order of precedence.
    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    pub(crate) fn from_parts(secure: bool, host: String, addr: SocketAddr) -> Self {
        AppConfig { secure, host, addr }
    }

    /// Needed in actix-test crate. Semver exempt.
    #[doc(hidden)]
    #[deprecated(note = "Use `AppConfig::new(addr).with_secure(secure).with_host(host)` instead.")]
    pub fn __priv_test_new(secure: bool, host: String, addr: SocketAddr) -> Self {
        Self::from_parts(secure, host, addr)
    }

    /// Returns the fallback host for URL generation.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns whether the application is configured to use HTTPS.
    #[must_use]
    pub fn secure(&self) -> bool {
        self.secure
    }

    /// Returns the listener's local socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    pub(crate) fn set_host(&mut self, host: &str) {
        host.clone_into(&mut self.host);
    }
}

impl Default for AppConfig {
    /// Defaults to plain HTTP with host `localhost:8080` and local address `127.0.0.1:8080`.
    fn default() -> Self {
        Self::from_parts(
            false,
            "localhost:8080".to_owned(),
            "127.0.0.1:8080".parse().unwrap(),
        )
    }
}

/// Enables parts of app configuration to be declared separately from the app itself. Helpful for
/// modularizing large applications.
///
/// Merge a `ServiceConfig` into an app using [`App::configure`](crate::App::configure). Scope and
/// resources services have similar methods.
///
/// ```
/// use actix_web::{web, App, HttpResponse};
///
/// // this function could be located in different module
/// fn config(cfg: &mut web::ServiceConfig) {
///     cfg.service(web::resource("/test")
///         .route(web::get().to(|| HttpResponse::Ok()))
///         .route(web::head().to(|| HttpResponse::MethodNotAllowed()))
///     );
/// }
///
/// // merge `/test` routes from config function to App
/// App::new().configure(config);
/// ```
pub struct ServiceConfig {
    pub(crate) services: Vec<Box<dyn AppServiceFactory>>,
    pub(crate) external: Vec<ResourceDef>,
    pub(crate) app_data: Extensions,
    pub(crate) default: Option<Rc<BoxedHttpServiceFactory>>,
}

impl ServiceConfig {
    pub(crate) fn new() -> Self {
        Self {
            services: Vec::new(),
            external: Vec::new(),
            app_data: Extensions::new(),
            default: None,
        }
    }

    /// Add shared app data item.
    ///
    /// Counterpart to [`App::data()`](crate::App::data).
    #[deprecated(since = "4.0.0", note = "Use `.app_data(Data::new(val))` instead.")]
    pub fn data<U: 'static>(&mut self, data: U) -> &mut Self {
        self.app_data(Data::new(data));
        self
    }

    /// Add arbitrary app data item.
    ///
    /// Counterpart to [`App::app_data()`](crate::App::app_data).
    pub fn app_data<U: 'static>(&mut self, ext: U) -> &mut Self {
        self.app_data.insert(ext);
        self
    }

    /// Default service to be used if no matching resource could be found.
    ///
    /// Counterpart to [`App::default_service()`](crate::App::default_service).
    pub fn default_service<F, U>(&mut self, f: F) -> &mut Self
    where
        F: IntoServiceFactory<U, ServiceRequest>,
        U: ServiceFactory<ServiceRequest, Config = (), Response = ServiceResponse, Error = Error>
            + 'static,
        U::InitError: std::fmt::Debug,
    {
        let svc = f
            .into_factory()
            .map_init_err(|err| log::error!("Can not construct default service: {:?}", err));

        self.default = Some(Rc::new(boxed::factory(svc)));

        self
    }

    /// Run external configuration as part of the application building process
    ///
    /// Counterpart to [`App::configure()`](crate::App::configure) that allows for easy nesting.
    pub fn configure<F>(&mut self, f: F) -> &mut Self
    where
        F: FnOnce(&mut ServiceConfig),
    {
        f(self);
        self
    }

    /// Configure route for a specific path.
    ///
    /// Counterpart to [`App::route()`](crate::App::route).
    pub fn route(&mut self, path: &str, mut route: Route) -> &mut Self {
        self.service(
            Resource::new(path)
                .add_guards(route.take_guards())
                .route(route),
        )
    }

    /// Register HTTP service factory.
    ///
    /// Counterpart to [`App::service()`](crate::App::service).
    pub fn service<F>(&mut self, factory: F) -> &mut Self
    where
        F: HttpServiceFactory + 'static,
    {
        self.services
            .push(Box::new(ServiceFactoryWrapper::new(factory)));
        self
    }

    /// Register an external resource.
    ///
    /// External resources are useful for URL generation purposes only and are never considered for
    /// matching at request time. Calls to [`HttpRequest::url_for()`](crate::HttpRequest::url_for)
    /// will work as expected.
    ///
    /// Counterpart to [`App::external_resource()`](crate::App::external_resource).
    pub fn external_resource<N, U>(&mut self, name: N, url: U) -> &mut Self
    where
        N: AsRef<str>,
        U: AsRef<str>,
    {
        let mut rdef = ResourceDef::new(url.as_ref());
        rdef.set_name(name.as_ref());
        self.external.push(rdef);
        self
    }
}

#[cfg(test)]
mod tests {
    use actix_service::Service;
    use bytes::Bytes;

    use super::*;
    use crate::{
        http::{Method, StatusCode},
        test::{assert_body_eq, call_service, init_service, read_body, TestRequest},
        web, App, HttpRequest, HttpResponse,
    };

    // allow deprecated `ServiceConfig::data`
    #[allow(deprecated)]
    #[tokio::test(flavor = "local")]
    async fn test_data() {
        let cfg = |cfg: &mut ServiceConfig| {
            cfg.data(10usize);
            cfg.app_data(15u8);
        };

        let srv = init_service(App::new().configure(cfg).service(web::resource("/").to(
            |_: web::Data<usize>, req: HttpRequest| {
                assert_eq!(*req.app_data::<u8>().unwrap(), 15u8);
                HttpResponse::Ok()
            },
        )))
        .await;
        let req = TestRequest::default().to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_external_resource() {
        let srv = init_service(
            App::new()
                .configure(|cfg| {
                    cfg.external_resource("youtube", "https://youtube.com/watch/{video_id}");
                })
                .route(
                    "/test",
                    web::get().to(|req: HttpRequest| {
                        HttpResponse::Ok()
                            .body(req.url_for("youtube", ["12345"]).unwrap().to_string())
                    }),
                ),
        )
        .await;
        let req = TestRequest::with_uri("/test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body(resp).await;
        assert_eq!(body, Bytes::from_static(b"https://youtube.com/watch/12345"));
    }

    #[tokio::test(flavor = "local")]
    async fn registers_default_service() {
        let srv = init_service(
            App::new()
                .configure(|cfg| {
                    cfg.default_service(
                        web::get().to(|| HttpResponse::NotFound().body("four oh four")),
                    );
                })
                .service(web::scope("/scoped").configure(|cfg| {
                    cfg.default_service(
                        web::get().to(|| HttpResponse::NotFound().body("scoped four oh four")),
                    );
                })),
        )
        .await;

        // app registers default service
        let req = TestRequest::with_uri("/path/i/did/not-configure").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = read_body(resp).await;
        assert_eq!(body, Bytes::from_static(b"four oh four"));

        // scope registers default service
        let req = TestRequest::with_uri("/scoped/path/i/did/not-configure").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = read_body(resp).await;
        assert_eq!(body, Bytes::from_static(b"scoped four oh four"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_service() {
        let srv = init_service(App::new().configure(|cfg| {
            cfg.service(web::resource("/test").route(web::get().to(HttpResponse::Created)))
                .route("/index.html", web::get().to(HttpResponse::Ok));
        }))
        .await;

        let req = TestRequest::with_uri("/test")
            .method(Method::GET)
            .to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let req = TestRequest::with_uri("/index.html")
            .method(Method::GET)
            .to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn nested_service_configure() {
        fn cfg_root(cfg: &mut ServiceConfig) {
            cfg.configure(cfg_sub);
        }

        fn cfg_sub(cfg: &mut ServiceConfig) {
            cfg.route("/", web::get().to(|| async { "hello world" }));
        }

        let srv = init_service(App::new().configure(cfg_root)).await;

        let req = TestRequest::with_uri("/").to_request();
        let res = call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_body_eq!(res, b"hello world");
    }
}
