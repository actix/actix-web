//! Actix Web is a powerful, pragmatic, and extremely fast web framework for Rust.
//!
//! # Examples
//! ```no_run
//! use actix_web::{get, web, App, HttpServer, Responder};
//!
//! #[get("/hello/{name}")]
//! async fn greet(name: web::Path<String>) -> impl Responder {
//!     format!("Hello {}!", name)
//! }
//!
//! #[actix_web::main] // or #[tokio::main]
//! async fn main() -> std::io::Result<()> {
//!     HttpServer::new(|| {
//!         App::new().service(greet)
//!     })
//!     .bind(("127.0.0.1", 8080))?
//!     .run()
//!     .await
//! }
//! ```
//!
//! # Documentation & Community Resources
//! In addition to this API documentation, several other resources are available:
//!
//! * [Website & User Guide](https://actix.rs/)
//! * [Examples Repository](https://github.com/actix/examples)
//! * [Community Chat on Discord](https://discord.gg/NWpN5mmg3x)
//!
//! To get started navigating the API docs, you may consider looking at the following pages first:
//!
//! * [`App`]: This struct represents an Actix Web application and is used to
//!   configure routes and other common application settings.
//!
//! * [`HttpServer`]: This struct represents an HTTP server instance and is
//!   used to instantiate and configure servers.
//!
//! * [`web`]: This module provides essential types for route registration as well as
//!   common utilities for request handlers.
//!
//! * [`HttpRequest`] and [`HttpResponse`]: These
//!   structs represent HTTP requests and responses and expose methods for creating, inspecting,
//!   and otherwise utilizing them.
//!
//! # Features
//! - Supports HTTP/1.x and HTTP/2
//! - Streaming and pipelining
//! - Powerful [request routing](https://actix.rs/docs/url-dispatch/) with optional macros
//! - Full [Tokio](https://tokio.rs) compatibility
//! - Keep-alive and slow requests handling
//! - Client/server [WebSockets](https://actix.rs/docs/websockets/) support
//! - Transparent content compression/decompression (br, gzip, deflate, zstd)
//! - Multipart streams
//! - Static assets
//! - SSL support using OpenSSL or Rustls
//! - FastCGI server support using `FcgiServer` (optional, enabled with the `fcgi` feature)
//! - Middlewares ([Logger, Session, CORS, etc](middleware))
//! - Integrates with the [`awc` HTTP client](https://docs.rs/awc/)
//! - Runs on stable Rust 1.89+
//!
//! # Crate Features
//! - `cookies` - cookie (v0.16) support (enabled by default)
//! - `cookies-0_18` - cookie (v0.18) support through `cookie_0_18` and methods ending in `_0_18`.
//!   Both cookie features can be enabled together.
//! - `fcgi` - FastCGI server support via `FcgiServer`
//! - `macros` - routing and runtime macros (enabled by default)
//! - `compress-brotli` - brotli content encoding compression support (enabled by default)
//! - `compress-gzip` - gzip and deflate content encoding compression support (enabled by default)
//! - `compress-zstd` - zstd content encoding compression support (enabled by default)
//! - `http2` - HTTP/2 support (enabled by default)
//! - `openssl` - HTTPS support via `openssl` crate
//! - `rustls` - HTTPS support via `rustls` 0.20 crate
//! - `rustls-0_21` - HTTPS support via `rustls` 0.21 crate
//! - `rustls-0_22` - HTTPS support via `rustls` 0.22 crate
//! - `rustls-0_23` - HTTPS support via `rustls` 0.23 crate
//! - `secure-cookies` - secure cookies support
//!
//! ## Experimental features
//! To enable faster release iterations, we mark some features as experimental.
//! These features are prefixed with `experimental` and a breaking change may happen at any release.
//! Please use them in a production environment at your own risk.
//!
//! - `experimental-introspection` - route and method reporting utilities for local diagnostics
//!   and tooling. See `examples/introspection.rs` and `examples/introspection_multi_servers.rs`.

#![doc(html_logo_url = "https://actix.rs/img/logo.png")]
#![doc(html_favicon_url = "https://actix.rs/favicon.ico")]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(all(test, feature = "macros"))]
extern crate self as actix_web;

pub use actix_http::{body, HttpMessage};
#[cfg(feature = "cookies")]
#[doc(inline)]
pub use cookie;
#[cfg(feature = "cookies-0_18")]
#[doc(inline)]
pub use cookie_0_18;
pub use mime;
mod app;
mod app_service;
mod config;
mod data;
pub mod dev;
pub mod error;
mod extract;
#[cfg(feature = "fcgi")]
mod fcgi;
#[cfg(feature = "fcgi")]
mod fcgi_server;
pub mod guard;
mod handler;
mod helpers;
pub mod http;
mod info;
pub mod middleware;
mod redirect;
mod request;
mod request_data;
mod resource;
mod response;
mod rmap;
mod route;
pub mod rt;
mod scope;
mod server;
mod service;
pub mod test;
mod thin_data;
pub(crate) mod types;
pub mod web;

#[cfg(feature = "experimental-introspection")]
pub mod introspection;

#[doc(inline)]
pub use crate::error::Result;
#[cfg(feature = "fcgi")]
#[cfg_attr(docsrs, doc(cfg(feature = "fcgi")))]
pub use crate::fcgi_server::FcgiServer;
pub use crate::{
    app::App,
    error::{Error, ResponseError},
    extract::FromRequest,
    handler::Handler,
    request::HttpRequest,
    resource::Resource,
    response::{CustomizeResponder, HttpResponse, HttpResponseBuilder, Responder},
    route::Route,
    scope::Scope,
    server::HttpServer,
    types::Either,
};

macro_rules! codegen_reexport {
    ($name:ident) => {
        #[cfg(feature = "macros")]
        pub use actix_web_codegen::$name;
    };
}

codegen_reexport!(connect);
codegen_reexport!(delete);
codegen_reexport!(get);
codegen_reexport!(head);
codegen_reexport!(main);
codegen_reexport!(options);
codegen_reexport!(patch);
codegen_reexport!(post);
codegen_reexport!(put);
codegen_reexport!(query);
codegen_reexport!(route);
codegen_reexport!(routes);
codegen_reexport!(scope);
codegen_reexport!(test);
codegen_reexport!(trace);

pub(crate) type BoxError = Box<dyn std::error::Error>;
