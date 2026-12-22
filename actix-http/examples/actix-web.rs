use std::net::TcpListener;

use actix_http::HttpService;
use actix_server::Server;
use actix_service::map_config;
use actix_web::{dev::AppConfig, get, App, Responder};

#[get("/")]
async fn index() -> impl Responder {
    "Hello, world. From Actix Web!"
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:8080")?;
    let local_addr = listener.local_addr()?;

    Server::build()
        .listen("hello-world", listener, move || {
            let app = App::new().service(index);

            HttpService::build()
                .local_addr(local_addr)
                .h1(map_config(app, move |_| AppConfig::new(local_addr)))
                .tcp()
        })?
        .run()
        .await
}
