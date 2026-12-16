use actix_web::{middleware, rt, web, App, HttpRequest, HttpServer};

mod common;

async fn index(req: HttpRequest) -> &'static str {
    println!("REQ: {:?}", req);
    "Hello world!\r\n"
}

fn main() -> std::io::Result<()> {
    common::init_standard_logger();

    rt::System::new().block_on(
        HttpServer::new(|| {
            App::new()
                .wrap(middleware::Logger::default())
                .service(web::resource("/").route(web::get().to(index)))
        })
        .bind(("127.0.0.1", 8080))?
        .workers(1)
        .run(),
    )
}
