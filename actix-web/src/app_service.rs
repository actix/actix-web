use std::{cell::RefCell, mem, rc::Rc};

use actix_http::Request;
use actix_router::{Path, ResourceDef, Router, Url};
use actix_service::{boxed, fn_service, Service, ServiceFactory};
use futures_core::future::LocalBoxFuture;
use futures_util::future::join_all;

use crate::{
    body::BoxBody,
    config::{AppConfig, AppService},
    data::FnDataFactory,
    dev::Extensions,
    guard::{Guard, RegisteredMethods},
    http::header,
    request::{HttpRequest, HttpRequestPool},
    rmap::ResourceMap,
    service::{
        AppServiceFactory, BoxedHttpService, BoxedHttpServiceFactory, ServiceRequest,
        ServiceResponse,
    },
    Error, HttpMessage as _, HttpResponse,
};

/// Service factory to convert [`Request`] to a [`ServiceRequest<S>`].
///
/// It also executes data factories.
pub struct AppInit<T, B>
where
    T: ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<B>,
        Error = Error,
        InitError = (),
    >,
{
    pub(crate) endpoint: T,
    pub(crate) extensions: RefCell<Option<Extensions>>,
    pub(crate) async_data_factories: Rc<[FnDataFactory]>,
    pub(crate) services: Rc<RefCell<Vec<Box<dyn AppServiceFactory>>>>,
    pub(crate) default: Option<Rc<BoxedHttpServiceFactory>>,
    pub(crate) factory_ref: Rc<RefCell<Option<AppRoutingFactory>>>,
    pub(crate) external: RefCell<Vec<ResourceDef>>,
    #[cfg(feature = "experimental-introspection")]
    pub(crate) introspector: Rc<RefCell<crate::introspection::IntrospectionCollector>>,
}

pub(crate) async fn default_handler(req: ServiceRequest) -> Result<ServiceResponse, Error> {
    let allowed = req.extensions().get::<RegisteredMethods>().cloned();

    let response = match allowed {
        Some(methods) => HttpResponse::MethodNotAllowed()
            .insert_header(header::Allow(methods.0))
            .finish(),
        None => HttpResponse::NotFound().finish(),
    };

    Ok(req.into_response(response))
}

impl<T, B> ServiceFactory<Request> for AppInit<T, B>
where
    T: ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<B>,
        Error = Error,
        InitError = (),
    >,
    T::Future: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = T::Error;
    type Config = AppConfig;
    type Service = AppInitService<T::Service, B>;
    type InitError = T::InitError;
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, config: AppConfig) -> Self::Future {
        // Use the built-in routing fallback if no user-defined default service exists.
        let default = self
            .default
            .clone()
            .unwrap_or_else(|| Rc::new(boxed::factory(fn_service(default_handler))));

        // create App config to pass to child services
        let mut config = AppService::new(config, Rc::clone(&default));
        #[cfg(feature = "experimental-introspection")]
        {
            config.introspector = Rc::clone(&self.introspector);
        }

        // register services
        mem::take(&mut *self.services.borrow_mut())
            .into_iter()
            .for_each(|mut srv| srv.register(&mut config));

        let mut rmap = ResourceMap::new(ResourceDef::prefix(""));

        #[cfg(feature = "experimental-introspection")]
        let (config, services, _) = config.into_services();
        #[cfg(not(feature = "experimental-introspection"))]
        let (config, services) = config.into_services();

        // complete pipeline creation.
        *self.factory_ref.borrow_mut() = Some(AppRoutingFactory {
            default,
            services: services
                .into_iter()
                .map(|(mut rdef, srv, guards, nested)| {
                    rmap.add(&mut rdef, nested);
                    (rdef, srv, RefCell::new(guards))
                })
                .collect::<Vec<_>>()
                .into_boxed_slice()
                .into(),
        });

        // external resources
        for mut rdef in mem::take(&mut *self.external.borrow_mut()) {
            #[cfg(feature = "experimental-introspection")]
            {
                self.introspector.borrow_mut().register_external(&rdef, "/");
            }
            rmap.add(&mut rdef, None);
        }

        // complete ResourceMap tree creation
        let rmap = Rc::new(rmap);
        ResourceMap::finish(&rmap);

        // construct all async data factory futures
        let factory_futs = join_all(self.async_data_factories.iter().map(|f| f()));

        // construct app service and middleware service factory future.
        let endpoint_fut = self.endpoint.new_service(());
        #[cfg(feature = "experimental-introspection")]
        let introspector = Rc::clone(&self.introspector);

        // take extensions or create new one as app data container.
        let mut app_data = self.extensions.borrow_mut().take().unwrap_or_default();

        Box::pin(async move {
            // async data factories
            let async_data_factories = factory_futs
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| ())?;

            // app service and middleware
            let service = endpoint_fut.await?;

            // populate app data container from (async) data factories.
            for factory in &async_data_factories {
                factory.create(&mut app_data);
            }

            #[cfg(feature = "experimental-introspection")]
            {
                let tree = introspector.borrow_mut().finalize();
                app_data.insert(crate::web::Data::new(tree));
            }

            Ok(AppInitService {
                service,
                app_data: Rc::new(app_data),
                app_state: AppInitServiceState::new(rmap, config),
            })
        })
    }
}

/// The [`Service`] that is passed to `actix-http`'s server builder.
///
/// Wraps a service receiving a [`ServiceRequest`] into one receiving a [`Request`].
pub struct AppInitService<T, B>
where
    T: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    service: T,
    app_data: Rc<Extensions>,
    app_state: Rc<AppInitServiceState>,
}

/// A collection of state for [`AppInitService`] that is shared across [`HttpRequest`]s.
pub(crate) struct AppInitServiceState {
    rmap: Rc<ResourceMap>,
    config: AppConfig,
    pool: HttpRequestPool,
}

impl AppInitServiceState {
    /// Constructs state collection from resource map and app config.
    pub(crate) fn new(rmap: Rc<ResourceMap>, config: AppConfig) -> Rc<Self> {
        Rc::new(AppInitServiceState {
            rmap,
            config,
            pool: HttpRequestPool::default(),
        })
    }

    /// Constructs state for requests that do not have a service lifecycle to reuse the pool.
    pub(crate) fn new_without_pool(rmap: Rc<ResourceMap>, config: AppConfig) -> Rc<Self> {
        let state = Self::new(rmap, config);
        state.pool().disable();
        state
    }

    /// Returns a reference to the application's resource map.
    #[inline]
    pub(crate) fn rmap(&self) -> &ResourceMap {
        &self.rmap
    }

    /// Returns a reference to the application's configuration.
    #[inline]
    pub(crate) fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Returns a reference to the application's request pool.
    #[inline]
    pub(crate) fn pool(&self) -> &HttpRequestPool {
        &self.pool
    }
}

impl<T, B> Service<Request> for AppInitService<T, B>
where
    T: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    type Response = ServiceResponse<B>;
    type Error = T::Error;
    type Future = T::Future;

    actix_service::forward_ready!(service);

    fn call(&self, mut req: Request) -> Self::Future {
        let req_data = req.take_req_data();
        let conn_data = req.take_conn_data();
        let (head, payload) = req.into_parts();

        let req = match self.app_state.pool().pop() {
            Some(mut req) => {
                let inner = Rc::get_mut(&mut req.inner).unwrap();
                inner.path.get_mut().update(&head.uri);
                inner.path.reset();
                inner.resource_path.clear();
                inner.resource_path_matched = false;
                inner.head = head;
                inner.conn_data = conn_data;
                inner.extensions.get_mut().extend(req_data);
                req
            }

            None => HttpRequest::new(
                Path::new(Url::new(head.uri.clone())),
                head,
                Rc::clone(&self.app_state),
                Rc::clone(&self.app_data),
                conn_data,
                RefCell::new(req_data),
            ),
        };

        self.service.call(ServiceRequest::new(req, payload))
    }
}

impl<T, B> Drop for AppInitService<T, B>
where
    T: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
{
    fn drop(&mut self) {
        self.app_state.pool().disable();
    }
}

pub struct AppRoutingFactory {
    #[allow(clippy::type_complexity)]
    services: Rc<
        [(
            ResourceDef,
            BoxedHttpServiceFactory,
            RefCell<Option<Vec<Box<dyn Guard>>>>,
        )],
    >,
    default: Rc<BoxedHttpServiceFactory>,
}

impl ServiceFactory<ServiceRequest> for AppRoutingFactory {
    type Response = ServiceResponse;
    type Error = Error;
    type Config = ();
    type Service = AppRouting;
    type InitError = ();
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, _: ()) -> Self::Future {
        // construct all services factory future with its resource def and guards.
        let factory_fut = join_all(self.services.iter().map(|(path, factory, guards)| {
            let path = path.clone();
            let guards = guards.borrow_mut().take().unwrap_or_default();
            let factory_fut = factory.new_service(());
            async move {
                factory_fut
                    .await
                    .map(move |service| (path, guards, service))
            }
        }));

        // construct default service factory future
        let default_fut = self.default.new_service(());

        Box::pin(async move {
            let default = default_fut.await?;

            // build router from the factory future result.
            let router = factory_fut
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?
                .drain(..)
                .fold(Router::build(), |mut router, (path, guards, service)| {
                    router.push(path, service, guards);
                    router
                })
                .finish();

            Ok(AppRouting { router, default })
        })
    }
}

/// The Actix Web router default entry point.
pub struct AppRouting {
    router: Router<BoxedHttpService, Vec<Box<dyn Guard>>>,
    default: BoxedHttpService,
}

impl Service<ServiceRequest> for AppRouting {
    type Response = ServiceResponse<BoxBody>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    actix_service::always_ready!();

    fn call(&self, mut req: ServiceRequest) -> Self::Future {
        let res = self.router.recognize_fn(&mut req, |req, guards| {
            let guard_ctx = req.guard_ctx();
            guards.iter().all(|guard| guard.check(&guard_ctx))
        });

        if let Some((srv, info)) = res {
            req.push_resource_id(info.0);

            let matched = req
                .resource_map()
                .is_resource_path_match(req.resource_id_path());

            req.mark_resource_path(matched);

            srv.call(req)
        } else {
            self.default.call(req)
        }
    }
}

/// Wrapper service for routing
pub struct AppEntry {
    factory: Rc<RefCell<Option<AppRoutingFactory>>>,
}

impl AppEntry {
    pub fn new(factory: Rc<RefCell<Option<AppRoutingFactory>>>) -> Self {
        AppEntry { factory }
    }
}

impl ServiceFactory<ServiceRequest> for AppEntry {
    type Response = ServiceResponse;
    type Error = Error;
    type Config = ();
    type Service = AppRouting;
    type InitError = ();
    type Future = LocalBoxFuture<'static, Result<Self::Service, Self::InitError>>;

    fn new_service(&self, _: ()) -> Self::Future {
        self.factory.borrow_mut().as_mut().unwrap().new_service(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use actix_service::Service;

    use crate::{
        test::{init_service, TestRequest},
        web, App, HttpResponse,
    };

    struct DropData(Arc<AtomicBool>);

    impl Drop for DropData {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    // allow deprecated App::data
    #[allow(deprecated)]
    #[tokio::test(flavor = "local")]
    async fn test_drop_data() {
        let data = Arc::new(AtomicBool::new(false));

        {
            let app = init_service(
                App::new()
                    .data(DropData(data.clone()))
                    .service(web::resource("/test").to(HttpResponse::Ok)),
            )
            .await;
            let req = TestRequest::with_uri("/test").to_request();
            let _ = app.call(req).await.unwrap();
        }
        assert!(data.load(Ordering::Relaxed));
    }

    #[tokio::test(flavor = "local")]
    async fn pooled_request_reuses_extensions_in_place_without_leaking_previous_entries() {
        use std::{cell::RefCell, rc::Rc};

        use actix_http::Extensions;

        use crate::{HttpMessage as _, HttpRequest};

        struct Observed {
            inner_ptr: usize,
            ext_ptr: usize,
            prev_val: Option<u32>,
        }

        let observed = Rc::new(RefCell::new(Vec::<Observed>::new()));
        let observed_handler = Rc::clone(&observed);

        let app = init_service(App::new().service(web::resource("/test").to(
            move |req: HttpRequest| {
                let inner_ptr = Rc::as_ptr(&req.inner) as usize;
                let (ext_ptr, prev_val) = {
                    let ext = req.extensions();
                    (
                        &*ext as *const Extensions as usize,
                        ext.get::<u32>().copied(),
                    )
                };
                observed_handler.borrow_mut().push(Observed {
                    inner_ptr,
                    ext_ptr,
                    prev_val,
                });
                req.extensions_mut().insert(42u32);
                HttpResponse::Ok().finish()
            },
        )))
        .await;

        let res1 = app
            .call(TestRequest::with_uri("/test").to_request())
            .await
            .unwrap();
        drop(res1);

        let res2 = app
            .call(TestRequest::with_uri("/test").to_request())
            .await
            .unwrap();
        drop(res2);

        let observed = observed.borrow();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].prev_val, None);
        assert_eq!(observed[1].prev_val, None);
        assert_eq!(observed[0].inner_ptr, observed[1].inner_ptr);
        assert_eq!(observed[0].ext_ptr, observed[1].ext_ptr);
    }

    #[tokio::test(flavor = "local")]
    async fn pooled_request_preserves_incoming_req_data_and_isolates_prior_extensions() {
        use std::{cell::RefCell, rc::Rc};

        use crate::{HttpMessage as _, HttpRequest};

        struct Observed {
            inner_ptr: usize,
            prev_u32: Option<u32>,
            incoming_str: Option<String>,
        }

        let observed = Rc::new(RefCell::new(Vec::<Observed>::new()));
        let observed_handler = Rc::clone(&observed);

        let app = init_service(App::new().service(web::resource("/test").to(
            move |req: HttpRequest| {
                let inner_ptr = Rc::as_ptr(&req.inner) as usize;
                let (prev_u32, incoming_str) = {
                    let ext = req.extensions();
                    (ext.get::<u32>().copied(), ext.get::<String>().cloned())
                };
                observed_handler.borrow_mut().push(Observed {
                    inner_ptr,
                    prev_u32,
                    incoming_str,
                });
                req.extensions_mut().insert(111u32);
                HttpResponse::Ok().finish()
            },
        )))
        .await;

        let res1 = app
            .call(TestRequest::with_uri("/test").to_request())
            .await
            .unwrap();
        drop(res1);

        let req2 = TestRequest::with_uri("/test").to_request();
        req2.extensions_mut().insert("from-http".to_owned());
        let res2 = app.call(req2).await.unwrap();
        drop(res2);

        let observed = observed.borrow();
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].inner_ptr, observed[1].inner_ptr);
        assert_eq!(observed[1].prev_u32, None);
        assert_eq!(observed[1].incoming_str.as_deref(), Some("from-http"));
    }

    #[tokio::test(flavor = "local")]
    async fn held_request_clone_is_not_reused_or_modified_while_alive() {
        use std::{cell::RefCell, rc::Rc};

        use crate::{HttpMessage as _, HttpRequest};

        struct Observed {
            inner_ptr: usize,
            incoming: Option<u32>,
        }

        let held = Rc::new(RefCell::new(None::<HttpRequest>));
        let held_handler = Rc::clone(&held);
        let ptrs = Rc::new(RefCell::new(Vec::<Observed>::new()));
        let ptrs_handler = Rc::clone(&ptrs);

        let app = init_service(App::new().service(web::resource("/test").to(
            move |req: HttpRequest| {
                let incoming = req.extensions().get::<u32>().copied();
                ptrs_handler.borrow_mut().push(Observed {
                    inner_ptr: Rc::as_ptr(&req.inner) as usize,
                    incoming,
                });
                if held_handler.borrow().is_none() {
                    req.extensions_mut().insert(777u32);
                    *held_handler.borrow_mut() = Some(req);
                }
                HttpResponse::Ok().finish()
            },
        )))
        .await;

        let res1 = app
            .call(TestRequest::with_uri("/test").to_request())
            .await
            .unwrap();
        drop(res1);

        let req2 = TestRequest::with_uri("/test").to_request();
        req2.extensions_mut().insert(888u32);
        let res2 = app.call(req2).await.unwrap();
        drop(res2);

        let held_req = held.borrow();
        let held_req = held_req.as_ref().unwrap();
        assert_eq!(held_req.extensions().get::<u32>(), Some(&777u32));

        let ptrs = ptrs.borrow();
        assert_eq!(ptrs.len(), 2);
        assert_ne!(ptrs[0].inner_ptr, ptrs[1].inner_ptr);
        assert_eq!(ptrs[1].incoming, Some(888u32));
    }

    #[tokio::test(flavor = "local")]
    async fn forgotten_mut_extensions_borrow_skips_pool_and_does_not_panic_next_request() {
        use crate::{test::call_service, HttpMessage as _};

        let app = init_service(App::new().service(web::resource("/").to(HttpResponse::Ok))).await;

        let first = call_service(&app, TestRequest::get().to_request()).await;
        first.request().extensions_mut().insert(123u32);
        std::mem::forget(first.request().extensions_mut());
        drop(first);

        let second = call_service(&app, TestRequest::get().to_request()).await;
        assert!(second.request().extensions().get::<u32>().is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn forgotten_shared_extensions_borrow_skips_pool_and_does_not_panic_next_writer() {
        use crate::{test::call_service, HttpMessage as _};

        let app = init_service(App::new().service(web::resource("/").to(HttpResponse::Ok))).await;

        let first = call_service(&app, TestRequest::get().to_request()).await;
        std::mem::forget(first.request().extensions());
        drop(first);

        let second = call_service(&app, TestRequest::get().to_request()).await;
        second.request().extensions_mut().insert(123u32);
        assert_eq!(second.request().extensions().get::<u32>(), Some(&123));
    }

    #[tokio::test(flavor = "local")]
    async fn pooled_request_drops_extensions_entries_on_response_drop() {
        use crate::{test::call_service, HttpMessage as _, HttpRequest};

        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_handler = Arc::clone(&dropped);

        let app = init_service(App::new().service(web::resource("/").to(
            move |req: HttpRequest| {
                req.extensions_mut()
                    .insert(DropData(Arc::clone(&dropped_handler)));
                HttpResponse::Ok().finish()
            },
        )))
        .await;

        let res1 = call_service(&app, TestRequest::get().to_request()).await;
        assert!(!dropped.load(Ordering::Relaxed));
        drop(res1);
        assert!(dropped.load(Ordering::Relaxed));
    }

    #[cfg(feature = "macros")]
    mod macro_routing {
        use crate::{
            get,
            http::{header, Method, StatusCode},
            post,
            test::{call_service, init_service, TestRequest},
            web, App, HttpResponse,
        };

        #[get("/items")]
        async fn get_items() -> HttpResponse {
            HttpResponse::Ok().finish()
        }

        #[post("/items")]
        async fn post_items() -> HttpResponse {
            HttpResponse::Created().finish()
        }

        #[tokio::test(flavor = "local")]
        async fn macro_routes_allow_methods_in_any_order() {
            for reverse_registration in [false, true] {
                for scoped in [false, true] {
                    let app = App::new().configure(|cfg| {
                        let mut services = web::scope(if scoped { "/api" } else { "" });

                        services = if reverse_registration {
                            services.service(post_items).service(get_items)
                        } else {
                            services.service(get_items).service(post_items)
                        };

                        if scoped {
                            cfg.service(services);
                        } else if reverse_registration {
                            cfg.service(post_items).service(get_items);
                        } else {
                            cfg.service(get_items).service(post_items);
                        }
                    });
                    let app = init_service(app).await;
                    let path = if scoped { "/api/items" } else { "/items" };

                    for methods in [
                        [Method::DELETE, Method::GET, Method::POST],
                        [Method::DELETE, Method::POST, Method::GET],
                        [Method::POST, Method::GET, Method::DELETE],
                        [Method::POST, Method::DELETE, Method::GET],
                        [Method::GET, Method::DELETE, Method::POST],
                        [Method::GET, Method::POST, Method::DELETE],
                    ] {
                        for method in methods {
                            let expected = match method {
                                Method::GET => StatusCode::OK,
                                Method::POST => StatusCode::CREATED,
                                _ => StatusCode::METHOD_NOT_ALLOWED,
                            };
                            let req = TestRequest::with_uri(path).method(method).to_request();
                            let res = call_service(&app, req).await;

                            assert_eq!(res.status(), expected);

                            if expected == StatusCode::METHOD_NOT_ALLOWED {
                                let mut allowed: Vec<_> = res
                                    .headers()
                                    .get(header::ALLOW)
                                    .unwrap()
                                    .to_str()
                                    .unwrap()
                                    .split(", ")
                                    .collect();
                                allowed.sort_unstable();

                                assert_eq!(allowed, ["GET", "POST"]);
                            }
                        }
                    }

                    let res =
                        call_service(&app, TestRequest::with_uri("/missing").to_request()).await;
                    assert_eq!(res.status(), StatusCode::NOT_FOUND);
                    assert!(!res.headers().contains_key(header::ALLOW));
                }
            }
        }

        #[tokio::test(flavor = "local")]
        async fn macro_routes_preserve_custom_default() {
            let app = init_service(
                App::new()
                    .service(get_items)
                    .service(post_items)
                    .default_service(web::to(HttpResponse::BadRequest)),
            )
            .await;

            let req = TestRequest::delete().uri("/items").to_request();
            let res = call_service(&app, req).await;

            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        }
    }
}
