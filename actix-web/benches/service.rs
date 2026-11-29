use actix_service::Service;
use actix_web::{
    dev::{ServiceRequest, ServiceResponse},
    test::{init_service, ok_service, TestRequest},
    web, App, Error, HttpResponse,
};
use divan::Bencher;

#[divan::bench]
fn async_service_direct(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let service = ok_service();

    b.with_inputs(|| TestRequest::default().to_srv_request())
        .bench_local_values(|req| rt.block_on(service.call(req)).unwrap());
}

async fn index(req: ServiceRequest) -> Result<ServiceResponse, Error> {
    Ok(req.into_response(HttpResponse::Ok().finish()))
}

#[divan::bench]
fn async_web_service_direct(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let service = rt.block_on(init_service(
        App::new().service(web::service("/").finish(index)),
    ));

    b.with_inputs(|| TestRequest::get().uri("/").to_request())
        .bench_local_values(|req| rt.block_on(service.call(req)).unwrap());
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
