//! Body extractors fed with a payload that arrives as a single chunk.

use actix_web::{
    http::header,
    test::TestRequest,
    web::{Bytes, Form, Json},
    FromRequest as _,
};
use divan::{black_box, Bencher};
use serde::Deserialize;

#[derive(Deserialize)]
#[allow(dead_code)]
struct Login {
    username: String,
    password: String,
}

const JSON: &str = r#"{"username":"ferris","password":"hunter2"}"#;
const FORM: &str = "username=ferris&password=hunter2";

#[divan::bench]
fn actix_web_json_extractor_single_chunk(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();

    b.bench_local(|| {
        let (req, mut pl) = TestRequest::default()
            .insert_header(header::ContentType::json())
            .set_payload(JSON)
            .to_http_parts();
        rt.block_on(Json::<Login>::from_request(&req, &mut pl))
            .map(black_box)
            .unwrap()
    });
}

#[divan::bench]
fn actix_web_form_extractor_single_chunk(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();

    b.bench_local(|| {
        let (req, mut pl) = TestRequest::default()
            .insert_header(header::ContentType::form_url_encoded())
            .set_payload(FORM)
            .to_http_parts();
        rt.block_on(Form::<Login>::from_request(&req, &mut pl))
            .map(black_box)
            .unwrap()
    });
}

#[divan::bench]
fn actix_web_bytes_extractor_single_chunk(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();

    b.bench_local(|| {
        let (req, mut pl) = TestRequest::default().set_payload(JSON).to_http_parts();
        black_box(rt.block_on(Bytes::from_request(&req, &mut pl)).unwrap())
    });
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
