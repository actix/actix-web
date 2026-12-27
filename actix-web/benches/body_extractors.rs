//! Body extractors fed with a payload that arrives as a single chunk or as several chunks.

use actix_web::{
    dev,
    http::header,
    test::TestRequest,
    web::{Bytes, Form, Json},
    FromRequest as _, HttpRequest,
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

#[divan::bench(sample_size = 8)]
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

#[divan::bench(sample_size = 8)]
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

#[divan::bench(sample_size = 8)]
fn actix_web_bytes_extractor_single_chunk(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();

    b.bench_local(|| {
        let (req, mut pl) = TestRequest::default().set_payload(JSON).to_http_parts();
        black_box(rt.block_on(Bytes::from_request(&req, &mut pl)).unwrap())
    });
}

/// Body sizes for the multi-chunk benches (below the 32 KiB default `Form` limit), each split into
/// [`CHUNK_SIZE`]-byte chunks.
const MULTI_CHUNK_SIZES: [usize; 3] = [1024, 6 * 1024, 24 * 1024];
const CHUNK_SIZE: usize = 512;

fn json_body(size: usize) -> Bytes {
    let pad = size - r#"{"username":"ferris","password":""}"#.len();
    format!(
        r#"{{"username":"ferris","password":"{}"}}"#,
        "x".repeat(pad)
    )
    .into()
}

fn form_body(size: usize) -> Bytes {
    let pad = size - "username=ferris&password=".len();
    format!("username=ferris&password={}", "x".repeat(pad)).into()
}

/// Builds a request whose payload is already fully received, split into `CHUNK_SIZE` chunks.
fn multi_chunk_request(req: TestRequest, body: &Bytes) -> (HttpRequest, dev::Payload) {
    let (req, _) = req
        .insert_header((header::CONTENT_LENGTH, body.len()))
        .to_http_parts();
    let (mut tx, pl) = actix_http::h1::Payload::create(false);
    for start in (0..body.len()).step_by(CHUNK_SIZE) {
        tx.feed_data(body.slice(start..body.len().min(start + CHUNK_SIZE)));
    }
    tx.feed_eof();
    (req, pl.into())
}

#[divan::bench(sample_size = 8, args = MULTI_CHUNK_SIZES)]
fn actix_web_json_extractor_multi_chunk(b: Bencher<'_, '_>, size: usize) {
    let rt = actix_rt::System::new();
    let body = json_body(size);

    b.bench_local(|| {
        let req = TestRequest::default().insert_header(header::ContentType::json());
        let (req, mut pl) = multi_chunk_request(req, &body);
        rt.block_on(Json::<Login>::from_request(&req, &mut pl))
            .map(black_box)
            .unwrap()
    });
}

#[divan::bench(sample_size = 8, args = MULTI_CHUNK_SIZES)]
fn actix_web_form_extractor_multi_chunk(b: Bencher<'_, '_>, size: usize) {
    let rt = actix_rt::System::new();
    let body = form_body(size);

    b.bench_local(|| {
        let req = TestRequest::default().insert_header(header::ContentType::form_url_encoded());
        let (req, mut pl) = multi_chunk_request(req, &body);
        rt.block_on(Form::<Login>::from_request(&req, &mut pl))
            .map(black_box)
            .unwrap()
    });
}

#[divan::bench(sample_size = 8, args = MULTI_CHUNK_SIZES)]
fn actix_web_bytes_extractor_multi_chunk(b: Bencher<'_, '_>, size: usize) {
    let rt = actix_rt::System::new();
    let body = json_body(size);

    b.bench_local(|| {
        let (req, mut pl) = multi_chunk_request(TestRequest::default(), &body);
        black_box(rt.block_on(Bytes::from_request(&req, &mut pl)).unwrap())
    });
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
