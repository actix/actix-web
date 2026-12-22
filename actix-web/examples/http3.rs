//! Serves HTTP/1.1, HTTP/2, and HTTP/3 on the same port using a self-signed certificate.
//!
//! Browsers do not use HTTP/3 with certificates that they do not trust. To test HTTP/3 with this
//! example, use a curl build that supports it:
//!
//! ```sh
//! curl --insecure --http3-only https://localhost:8443/
//! ```

extern crate tls_rustls as rustls;

use actix_web::{middleware, web, App, HttpRequest, HttpServer};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

mod common;

async fn index(req: HttpRequest) -> String {
    format!("Hello over {:?}!\n", req.version())
}

#[tokio::main(flavor = "local")]
async fn main() -> std::io::Result<()> {
    common::init_standard_logger();

    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();

    tracing::info!("starting server at https://localhost:8443");

    HttpServer::new(|| {
        App::new()
            .wrap(middleware::Logger::default().log_target("http_log"))
            .default_service(web::to(index))
    })
    .bind_rustls_0_23_with_http3("localhost:8443", config)?
    .run()
    .await
}
