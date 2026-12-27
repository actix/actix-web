use std::convert::Infallible;

use actix_http::{encoding::Encoder, ContentEncoding, Request, Response, StatusCode};
use actix_service::{fn_service, Service as _};
use divan::Bencher;

static BODY: &[u8] = include_bytes!("../Cargo.toml");

#[divan::bench(
    sample_size = 8,
    args = [ContentEncoding::Identity, ContentEncoding::Gzip, ContentEncoding::Brotli, ContentEncoding::Zstd],
)]
fn actix_http_build_encoded_response(b: Bencher<'_, '_>, encoding: ContentEncoding) {
    let rt = actix_rt::Runtime::new().unwrap();
    let service = fn_service(move |_: Request| async move {
        let mut response = Response::with_body(StatusCode::OK, ());
        let body = Encoder::response(encoding, response.head_mut(), BODY);
        Ok::<_, Infallible>(response.set_body(body))
    });

    b.bench_local(|| rt.block_on(service.call(Request::new())).unwrap());
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
