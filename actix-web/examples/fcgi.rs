//! FastCGI example.
//!
//! Run with `cargo run --features fcgi --example fcgi` and point nginx at `127.0.0.1:9000` with
//! `fastcgi_pass`, or let Apache's `mod_fcgid` spawn this binary directly. In the latter case
//! Apache provides the listening socket on file descriptor 0, so the process manager mode must be
//! used instead of binding a port.

use actix_web::{web, App, FcgiServer, HttpResponse};

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let app = || {
        App::new().service(
            web::resource("/hello").to(|| async { HttpResponse::Ok().body("hello from FastCGI") }),
        )
    };

    #[cfg(unix)]
    if std::env::var_os("ACTIX_FCGI_PROCESS_MANAGER").is_some()
        || std::env::var_os("FCGI_WEB_SERVER_ADDRS").is_some()
    {
        // Apache mod_fcgid / mod_fastcgi spawn the application with the listening socket on fd 0.
        // `listen_stdio()` takes over that socket instead of binding one.
        return FcgiServer::new(app).workers(4).listen_stdio()?.run().await;
    }

    // Standalone mode: the web server connects to this TCP address (FastCgiExternalServer,
    // `fastcgi_pass`, etc.).
    FcgiServer::new(app).bind(("127.0.0.1", 9000))?.run().await
}
