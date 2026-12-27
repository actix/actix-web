use actix_web::{web, App, HttpResponse};
use awc::Client;
use divan::Bencher;
use futures_util::future::join_all;

const STR: &str = "Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World \
                   Hello World Hello World Hello World Hello World Hello World";

#[divan::bench(sample_size = 4)]
fn actix_web_server_16_concurrent_gets(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let srv = rt.block_on(async {
        actix_test::start(|| {
            App::new().service(
                web::resource("/").route(web::to(|| async { HttpResponse::Ok().body(STR) })),
            )
        })
    });

    let url = srv.url("/");
    b.with_inputs(|| rt.block_on(async { Client::new().get(&url).freeze().unwrap() }))
        .bench_local_values(|request| {
            rt.block_on(async {
                let responses = join_all((0..16).map(|_| request.send())).await;
                for response in responses {
                    assert!(response.unwrap().status().is_success());
                }
            })
        });

    rt.block_on(srv.stop());
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
