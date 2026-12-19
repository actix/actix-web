//! Routing and runtime macros for Actix Web.
//!
//! # Actix Web Re-exports
//! Actix Web re-exports a version of this crate in it's entirety so you usually don't have to
//! specify a dependency on this crate explicitly. Sometimes, however, updates are made to this
//! crate before the actix-web dependency is updated. Therefore, code examples here will show
//! explicit imports. Check the latest [actix-web attributes docs] to see which macros
//! are re-exported.
//!
//! # Runtime Setup
//! Used for setting up the actix async runtime. See [macro@main] macro docs.
//!
//! ```
//! #[actix_web_codegen::main] // or `#[actix_web::main]` in Actix Web apps
//! async fn main() {
//!     async { println!("Hello world"); }.await
//! }
//! ```
//!
//! # Single Method Handler
//! There is a macro to set up a handler for each of the most common HTTP methods that also define
//! additional guards and route-specific middleware.
//!
//! See docs for: [GET], [POST], [PATCH], [PUT], [DELETE], [QUERY], [HEAD], [CONNECT], [OPTIONS],
//! [TRACE]
//!
//! ```
//! # use actix_web::HttpResponse;
//! # use actix_web_codegen::get;
//! #[get("/test")]
//! async fn get_handler() -> HttpResponse {
//!     HttpResponse::Ok().finish()
//! }
//! ```
//!
//! # Multiple Method Handlers
//! Similar to the single method handler macro but takes one or more arguments for the HTTP methods
//! it should respond to. See [macro@route] macro docs.
//!
//! ```
//! # use actix_web::HttpResponse;
//! # use actix_web_codegen::route;
//! #[route("/test", method = "GET", method = "HEAD")]
//! async fn get_and_head_handler() -> HttpResponse {
//!     HttpResponse::Ok().finish()
//! }
//! ```
//!
//! # Multiple Path Handlers
//! Acts as a wrapper for multiple single method handler macros. It takes no arguments and
//! delegates those to the macros for the individual methods. See [macro@routes] macro docs.
//!
//! ```
//! # use actix_web::HttpResponse;
//! # use actix_web_codegen::routes;
//! #[routes]
//! #[get("/test")]
//! #[get("/test2")]
//! #[delete("/test")]
//! async fn example() -> HttpResponse {
//!     HttpResponse::Ok().finish()
//! }
//! ```
//!
//! # Generic Handlers
//!
//! For a handler with type or const parameters, supply the arguments when you register
//! the service. Each type argument must be `'static`. Rust infers the lifetimes.
//!
//! ```
//! use std::fmt::Display;
//!
//! use actix_web::{web, App};
//! use actix_web_codegen::get;
//!
//! #[get("/")]
//! async fn index<T: Display>(value: web::Data<T>) -> String {
//!     value.get_ref().to_string()
//! }
//!
//! let app = App::new()
//!     .app_data(web::Data::new(42u32))
//!     .service(index::<u32>);
//! ```
//!
//! [actix-web attributes docs]: https://docs.rs/actix-web/latest/actix_web/#attributes
//! [CONNECT]: macro@macro@connect
//! [DELETE]: macro@delete
//! [GET]: macro@get
//! [HEAD]: macro@head
//! [OPTIONS]: macro@options
//! [PATCH]: macro@patch
//! [POST]: macro@post
//! [PUT]: macro@put
//! [QUERY]: macro@query
//! [TRACE]: macro@trace

#![recursion_limit = "512"]
#![doc(html_logo_url = "https://actix.rs/img/logo.png")]
#![doc(html_favicon_url = "https://actix.rs/favicon.ico")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use proc_macro::TokenStream;
use quote::quote;

mod logger;
mod route;
mod scope;

/// Creates resource handler, allowing multiple HTTP method guards.
///
/// # Syntax
/// ```plain
/// #[route("path", method="HTTP_METHOD"[, attributes])]
/// ```
///
/// # Attributes
/// - `"path"`: Raw literal string with path for which to register handler.
/// - `name = "resource_name"`: Specifies resource name for the handler. If not set, the function
///   name of handler is used.
/// - `method = "HTTP_METHOD"`: Registers HTTP method to provide guard for. Upper-case string,
///   "GET", "POST" for example.
/// - `guard = "function_name"`: Registers function as guard using `actix_web::guard::fn_guard`.
/// - `guard_obj = expression`: Registers a guard object that implements `actix_web::guard::Guard`.
/// - `wrap = "Middleware"`: Registers a resource middleware.
/// - `app_data = expression` registers application data for this handler. Repeat this attribute
///   to register more values. The last value of each type takes precedence.
///
/// # Notes
/// Function name can be specified as any expression that is going to be accessible to the generate
/// code, e.g `my_guard` or `my_module::my_guard`.
///
/// # Examples
/// ```
/// # use actix_web::HttpResponse;
/// # use actix_web_codegen::route;
/// #[route("/test", method = "GET", method = "HEAD", method = "CUSTOM")]
/// async fn example() -> HttpResponse {
///     HttpResponse::Ok().finish()
/// }
/// ```
#[proc_macro_attribute]
pub fn route(args: TokenStream, input: TokenStream) -> TokenStream {
    route::with_method(None, args, input)
}

/// Creates resource handler, allowing multiple HTTP methods and paths.
///
/// # Syntax
/// ```plain
/// #[routes]
/// #[<method>("path", ...)]
/// #[<method>("path", ...)]
/// ...
/// ```
///
/// # Attributes
/// The `routes` macro itself has no parameters, but allows specifying the attribute macros for
/// the multiple paths and/or methods, e.g. [`GET`](macro@get) and [`POST`](macro@post).
///
/// These helper attributes take the same parameters as the [single method handlers](crate#single-method-handler).
///
/// # Examples
/// ```
/// # use actix_web::HttpResponse;
/// # use actix_web_codegen::routes;
/// #[routes]
/// #[get("/test")]
/// #[get("/test2")]
/// #[delete("/test")]
/// async fn example() -> HttpResponse {
///     HttpResponse::Ok().finish()
/// }
/// ```
#[proc_macro_attribute]
pub fn routes(_: TokenStream, input: TokenStream) -> TokenStream {
    route::with_methods(input)
}

macro_rules! method_macro {
    ($variant:ident, $method:ident) => {
        #[doc = concat!("Creates route handler with `actix_web::guard::", stringify!($variant), "`.")]
        ///
        /// # Syntax
        /// ```plain
        #[doc = concat!("#[", stringify!($method), r#"("path"[, attributes])]"#)]
        /// ```
        ///
        /// # Attributes
        /// - `"path"`: Raw literal string with path for which to register handler.
        /// - `name = "resource_name"`: Specifies resource name for the handler. If not set, the
        ///   function name of handler is used.
        /// - `guard = "function_name"`: Registers function as guard using `actix_web::guard::fn_guard`.
        /// - `guard_obj = expression`: Registers a guard object that implements `actix_web::guard::Guard`.
        /// - `wrap = "Middleware"`: Registers a resource middleware.
        /// - `app_data = expression` registers application data for this handler. Repeat this attribute
        ///   to register more values. The last value of each type takes precedence.
        ///
        /// # Notes
        /// Function name can be specified as any expression that is going to be accessible to the
        /// generate code, e.g `my_guard` or `my_module::my_guard`.
        ///
        /// # Examples
        /// ```
        /// # use actix_web::HttpResponse;
        #[doc = concat!("# use actix_web_codegen::", stringify!($method), ";")]
        #[doc = concat!("#[", stringify!($method), r#"("/")]"#)]
        /// async fn example() -> HttpResponse {
        ///     HttpResponse::Ok().finish()
        /// }
        /// ```
        #[proc_macro_attribute]
        pub fn $method(args: TokenStream, input: TokenStream) -> TokenStream {
            route::with_method(Some(route::MethodType::$variant), args, input)
        }
    };
}

method_macro!(Connect, connect);
method_macro!(Delete, delete);
method_macro!(Get, get);
method_macro!(Head, head);
method_macro!(Options, options);
method_macro!(Patch, patch);
method_macro!(Post, post);
method_macro!(Put, put);
method_macro!(Query, query);
method_macro!(Trace, trace);

/// Prepends a path prefix to all handlers using routing macros inside the attached module.
///
/// # Syntax
///
/// ```
/// # use actix_web_codegen::scope;
/// #[scope("/prefix")]
/// mod api {
///     // ...
/// }
/// ```
///
/// # Arguments
///
/// - `"/prefix"` - Raw literal string to be prefixed onto contained handlers' paths.
///
/// # Example
///
/// ```
/// # use actix_web_codegen::{scope, get};
/// # use actix_web::Responder;
/// #[scope("/api")]
/// mod api {
///     # use super::*;
///     #[get("/hello")]
///     pub async fn hello() -> impl Responder {
///         // this has path /api/hello
///         "Hello, world!"
///     }
/// }
/// # fn main() {}
/// ```
#[proc_macro_attribute]
pub fn scope(args: TokenStream, input: TokenStream) -> TokenStream {
    scope::with_scope(args, input)
}

/// Creates a `Logger` middleware after validating the log format string at compile time.
///
/// Unlike `Logger::new`, this macro rejects unknown or malformed format specifiers during
/// compilation.
///
/// # Format
///
/// | Variable | Description |
/// | -------- | ----------- |
/// | `%%` | The percent sign |
/// | `%a` | Peer IP address (or IP address of reverse proxy if used) |
/// | `%t` | Time when the request started processing (in RFC 3339 format) |
/// | `%r` | First line of request (Example: `GET /test HTTP/1.1`) |
/// | `%{redacted}r` | First line of request with query parameter values replaced by `***` |
/// | `%{redacted:TEXT}r` | First line of request with query parameter values replaced by `TEXT` |
/// | `%s` | Response status code |
/// | `%b` | Size of response in bytes, including HTTP headers |
/// | `%T` | Time taken to serve the request, in seconds to 6 decimal places |
/// | `%D` | Time taken to serve the request, in milliseconds |
/// | `%U` | Request URL |
/// | `%{redacted}U` | Request URL with query parameter values replaced by `***` |
/// | `%{redacted:TEXT}U` | Request URL with query parameter values replaced by `TEXT` |
/// | `%{r}a` | "Real IP" remote address |
/// | `%{FOO}i` | `request.headers["FOO"]` |
/// | `%{FOO}o` | `response.headers["FOO"]` |
/// | `%{FOO}e` | `env_var["FOO"]` |
/// | `%{FOO}xi` | Custom request replacement labelled `"FOO"` |
/// | `%{FOO}xo` | Custom response replacement labelled `"FOO"` |
///
/// # Examples
///
/// ```
/// use actix_web::App;
/// use actix_web_codegen::logger;
///
/// let app = App::new()
///     .wrap(logger!("%a \"%r\" %s %{User-Agent}i %T"));
/// ```
#[proc_macro]
pub fn logger(input: TokenStream) -> TokenStream {
    logger::expand_logger(input)
}

/// Marks async main function as the Actix Web system entry-point.
///
/// Note that Actix Web also works under `#[tokio::main]` since version 4.0. However, this macro is
/// still necessary for actor support (since actors use a `System`). Read more in the
/// [`actix_web::rt`](https://docs.rs/actix-web/4/actix_web/rt) module docs.
///
/// # Examples
/// ```
/// #[actix_web::main]
/// async fn main() {
///     async { println!("Hello world"); }.await
/// }
/// ```
#[proc_macro_attribute]
pub fn main(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut output: TokenStream = (quote! {
        #[::actix_web::rt::main(system = "::actix_web::rt::System")]
    })
    .into();

    output.extend(item);
    output
}

/// Marks async test functions to use the Actix Web system entry-point.
///
/// # Examples
/// ```
/// #[tokio::test(flavor = "local")]
/// async fn test() {
///     assert_eq!(async { "Hello world" }.await, "Hello world");
/// }
/// ```
#[proc_macro_attribute]
pub fn test(_: TokenStream, item: TokenStream) -> TokenStream {
    let mut output: TokenStream = (quote! {
        #[::actix_web::rt::test(system = "::actix_web::rt::System")]
    })
    .into();

    output.extend(item);
    output
}

/// Converts the error to a token stream and appends it to the original input.
///
/// Returning the original input in addition to the error is good for IDEs which can gracefully
/// recover and show more precise errors within the macro body.
///
/// See <https://github.com/rust-analyzer/rust-analyzer/issues/10468> for more info.
fn input_and_compile_error(mut item: TokenStream, err: syn::Error) -> TokenStream {
    let compile_err = TokenStream::from(err.to_compile_error());
    item.extend(compile_err);
    item
}
