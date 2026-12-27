use std::future::{ready, Future, Ready};

use actix_http::body::BoxBody;
use actix_web::{http::StatusCode, test::TestRequest, Error, HttpRequest, HttpResponse, Responder};
use divan::Bencher;
use futures_util::future::join_all;

// responder simulate the old responder trait.
trait FutureResponder {
    type Error;
    type Future: Future<Output = Result<HttpResponse, Self::Error>>;

    fn future_respond_to(self, req: &HttpRequest) -> Self::Future;
}

// a simple wrapper type around string
struct StringResponder(String);

impl FutureResponder for StringResponder {
    type Error = Error;
    type Future = Ready<Result<HttpResponse, Self::Error>>;

    fn future_respond_to(self, _: &HttpRequest) -> Self::Future {
        // this is default builder for string response in both new and old responder trait.
        ready(Ok(HttpResponse::build(StatusCode::OK)
            .content_type("text/plain; charset=utf-8")
            .body(self.0)))
    }
}

impl Responder for StringResponder {
    type Body = BoxBody;

    fn respond_to(self, _: &HttpRequest) -> HttpResponse<Self::Body> {
        HttpResponse::build(StatusCode::OK)
            .content_type("text/plain; charset=utf-8")
            .body(self.0)
    }
}

// Divan retains all responses until the sample ends. Use one batch per sample to limit peak memory.
const BATCH_SIZE: usize = 100_000;

#[divan::bench(sample_size = 1)]
fn actix_web_string_responder_future_batch(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let req = TestRequest::default().to_http_request();

    b.bench_local(|| {
        let futures = (0..BATCH_SIZE).map(|_| async {
            StringResponder(String::from("Hello World!!"))
                .future_respond_to(&req)
                .await
        });
        rt.block_on(join_all(futures))
    });
}

#[divan::bench(sample_size = 1)]
fn actix_web_string_responder_sync_batch(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let req = TestRequest::default().to_http_request();

    b.bench_local(|| {
        rt.block_on(async {
            (0..BATCH_SIZE)
                .map(|_| StringResponder(String::from("Hello World!!")).respond_to(&req))
                .collect::<Vec<_>>()
        })
    });
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
