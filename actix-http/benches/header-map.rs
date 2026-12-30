//! Run `cargo bench -p actix-http --bench header-map` to benchmark the Actix header map.
//! Filter by operation with a name prefix, e.g. `-- actix_http_header_map_remove`.
//!
//! The base request has ten standard and two custom names. Typed lookups prepare the name before
//! timing. String lookups include header name conversion. Divan prepares a separate map for each
//! mutation, except for the explicit reuse and replacement benchmarks. The timed operation includes
//! dropping replaced or removed values.
//!
//! Numeric arguments count values present *before* the call. The append batch benchmarks instead
//! count the number of values to add. Repeated values use Set-Cookie or, for custom names, x-trace-id.

use std::hint::black_box;

use actix_http::header::{self, HeaderMap, HeaderName, HeaderValue};
use divan::Bencher;

// Each pair is a hit followed by a miss on the base request.
const NAMES: [&str; 4] = [
    "content-type",
    "authorization",
    "x-request-id",
    "x-trace-id",
];
const STRINGS: [&str; 6] = [
    "content-type",
    "authorization",
    "x-request-id",
    "x-trace-id",
    "Content-Type",
    "X-Request-Id",
];

// Two values fit inline in Actix. Include both sides of the first allocation.
const COUNTS: [usize; 6] = [0, 1, 2, 3, 4, 32];

#[derive(Clone, Copy, Debug)]
enum Shape {
    Empty,
    Response,
    Request,
    Custom,
    Large,
    Sparse,
}

const SHAPES: [Shape; 6] = [
    Shape::Empty,
    Shape::Response,
    Shape::Request,
    Shape::Custom,
    Shape::Large,
    Shape::Sparse,
];

// Match the size of the mixed request, but hash the bytes of every name.
const CUSTOM_NAMES: [&str; 12] = [
    "x-request-id",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "x-correlation-id",
    "x-tenant-id",
    "x-api-key",
    "x-client-version",
    "x-envoy-attempt-count",
    "traceparent",
    "tracestate",
];

const TRACE_ID: HeaderName = HeaderName::from_static("x-trace-id");

fn fill(map: &mut HeaderMap) {
    map.append(header::HOST, HeaderValue::from_static("example.org"));
    map.append(header::USER_AGENT, HeaderValue::from_static("client/1.0"));
    map.append(header::ACCEPT, HeaderValue::from_static("*/*"));
    map.append(header::ACCEPT_LANGUAGE, HeaderValue::from_static("en-GB"));
    map.append(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, br"),
    );
    map.append(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    map.append(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    map.append(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    map.append(header::CONTENT_LENGTH, HeaderValue::from_static("42"));
    map.append(header::COOKIE, HeaderValue::from_static("id=123"));
    map.append(
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("abc123"),
    );
    map.append(
        HeaderName::from_static("x-forwarded-for"),
        HeaderValue::from_static("192.0.2.1"),
    );
}

fn request_headers() -> HeaderMap {
    // Match the initial capacity of RequestHead.
    let mut map = HeaderMap::with_capacity(16);
    fill(&mut map);
    map
}

fn fill_custom(map: &mut HeaderMap, names: &[HeaderName]) {
    for name in names {
        map.append(name.clone(), HeaderValue::from_static("value"));
    }
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_build_custom_reserved(b: Bencher<'_, '_>) {
    let names = CUSTOM_NAMES.map(HeaderName::from_static);

    b.bench(|| {
        let mut map = HeaderMap::with_capacity(16);
        fill_custom(&mut map, &names);
        black_box(map);
    });
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_clear_and_append_custom_headers(b: Bencher<'_, '_>) {
    let names = CUSTOM_NAMES.map(HeaderName::from_static);
    let mut map = HeaderMap::with_capacity(16);
    fill_custom(&mut map, &names);

    b.bench_local(|| {
        map.clear();
        fill_custom(&mut map, &names);
        black_box(&map);
    });
}

#[divan::bench(sample_size = 64)]
fn actix_http_header_map_get_custom_batch(b: Bencher<'_, '_>) {
    let names = CUSTOM_NAMES.map(HeaderName::from_static);
    let mut map = HeaderMap::with_capacity(16);
    fill_custom(&mut map, &names);

    b.bench(|| {
        for name in &names {
            black_box(map.get(black_box(name)));
        }
    });
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_build_request() {
    let mut map = HeaderMap::new();
    fill(&mut map);
    black_box(map);
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_build_request_reserved() {
    black_box(request_headers());
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_clear_and_append_request_headers(b: Bencher<'_, '_>) {
    let mut map = request_headers();

    b.bench_local(|| {
        map.clear();
        fill(&mut map);
        black_box(&map);
    });
}

#[divan::bench(sample_size = 1024, args = NAMES)]
fn actix_http_header_map_get_header_name(b: Bencher<'_, '_>, name: &'static str) {
    let map = request_headers();
    let name = HeaderName::from_static(name);

    b.bench(|| map.get(black_box(&name)));
}

#[divan::bench(sample_size = 256, args = STRINGS)]
fn actix_http_header_map_get_str(b: Bencher<'_, '_>, name: &str) {
    let map = request_headers();

    b.bench(|| map.get(black_box(name)));
}

#[divan::bench(sample_size = 1024, args = NAMES)]
fn actix_http_header_map_contains_key_header_name(b: Bencher<'_, '_>, name: &'static str) {
    let map = request_headers();
    let name = HeaderName::from_static(name);

    b.bench(|| map.contains_key(black_box(&name)));
}

#[divan::bench(sample_size = 256, args = STRINGS)]
fn actix_http_header_map_contains_key_str(b: Bencher<'_, '_>, name: &str) {
    let map = request_headers();

    b.bench(|| map.contains_key(black_box(name)));
}

#[divan::bench(sample_size = 1024, args = COUNTS)]
fn actix_http_header_map_get_all_set_cookie(b: Bencher<'_, '_>, existing: usize) {
    let map = headers_with_cookies(existing);
    let name = header::SET_COOKIE;

    b.bench(|| {
        for value in map.get_all(black_box(&name)) {
            black_box(value);
        }
    });
}

#[divan::bench(sample_size = 1024, args = COUNTS)]
fn actix_http_header_map_get_all_custom_header(b: Bencher<'_, '_>, existing: usize) {
    let name = TRACE_ID;
    let map = headers_with_values(&name, existing);

    b.bench(|| {
        for value in map.get_all(black_box(&name)) {
            black_box(value);
        }
    });
}

#[divan::bench(sample_size = 256, args = STRINGS)]
fn actix_http_header_map_get_all_str(b: Bencher<'_, '_>, name: &str) {
    let map = request_headers();

    b.bench(|| {
        for value in map.get_all(black_box(name)) {
            black_box(value);
        }
    });
}

#[divan::bench(sample_size = 256, args = COUNTS)]
fn actix_http_header_map_insert_set_cookie(b: Bencher<'_, '_>, existing: usize) {
    b.with_inputs(|| headers_with_cookies(existing))
        .bench_local_refs(|map| {
            map.insert(header::SET_COOKIE, HeaderValue::from_static("id=456"));
            black_box(&*map);
        });
}

#[divan::bench(sample_size = 256)]
fn actix_http_header_map_insert_authorization(b: Bencher<'_, '_>) {
    b.with_inputs(request_headers).bench_local_refs(|map| {
        map.insert(header::AUTHORIZATION, HeaderValue::from_static("abc"));
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 256, args = [0, 1, 2])]
fn actix_http_header_map_insert_custom_header(b: Bencher<'_, '_>, existing: usize) {
    b.with_inputs(|| headers_with_values(&TRACE_ID, existing))
        .bench_local_refs(|map| {
            map.insert(TRACE_ID, HeaderValue::from_static("abc"));
            black_box(&*map);
        });
}

// Include counts on both sides of the inline capacity and later growth boundaries.
#[divan::bench(sample_size = 256, args = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 31, 32, 33, 34])]
fn actix_http_header_map_append_set_cookie(b: Bencher<'_, '_>, existing: usize) {
    b.with_inputs(|| headers_with_cookies(existing))
        .bench_local_refs(|map| {
            map.append(header::SET_COOKIE, HeaderValue::from_static("id=456"));
            black_box(&*map);
        });
}

#[divan::bench(sample_size = 256)]
fn actix_http_header_map_append_authorization(b: Bencher<'_, '_>) {
    b.with_inputs(request_headers).bench_local_refs(|map| {
        map.append(header::AUTHORIZATION, HeaderValue::from_static("abc"));
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 256, args = [0, 1, 2])]
fn actix_http_header_map_append_custom_header(b: Bencher<'_, '_>, existing: usize) {
    b.with_inputs(|| headers_with_values(&TRACE_ID, existing))
        .bench_local_refs(|map| {
            map.append(TRACE_ID, HeaderValue::from_static("abc"));
            black_box(&*map);
        });
}

// Measure the same batch on fresh maps and maps that previously held that many cookies.
#[divan::bench(sample_size = 128, args = [2, 3, 4])]
fn actix_http_header_map_append_set_cookie_batch_fresh(b: Bencher<'_, '_>, count: usize) {
    b.with_inputs(request_headers).bench_local_refs(|map| {
        append_cookies_to(map, count);
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 128, args = [2, 3, 4])]
fn actix_http_header_map_append_set_cookie_batch_reused(b: Bencher<'_, '_>, count: usize) {
    b.with_inputs(|| {
        let mut map = headers_with_cookies(count);
        map.clear();
        fill(&mut map);
        map
    })
    .bench_local_refs(|map| {
        append_cookies_to(map, count);
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 512, args = NAMES)]
fn actix_http_header_map_remove_header_name(b: Bencher<'_, '_>, name: &'static str) {
    let name = HeaderName::from_static(name);

    b.with_inputs(request_headers).bench_local_refs(|map| {
        map.remove(black_box(&name));
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 128, args = STRINGS)]
fn actix_http_header_map_remove_str(b: Bencher<'_, '_>, name: &str) {
    b.with_inputs(request_headers).bench_local_refs(|map| {
        map.remove(black_box(name));
        black_box(&*map);
    });
}

#[divan::bench(sample_size = 512, args = COUNTS)]
fn actix_http_header_map_remove_set_cookie(b: Bencher<'_, '_>, existing: usize) {
    b.with_inputs(|| headers_with_cookies(existing))
        .bench_local_refs(|map| {
            map.remove(header::SET_COOKIE);
            black_box(&*map);
        });
}

#[divan::bench(sample_size = 32768)]
fn actix_http_header_map_len_request(b: Bencher<'_, '_>) {
    let map = request_headers();

    b.bench(|| black_box(&map).len());
}

#[divan::bench(sample_size = 128, args = COUNTS)]
fn actix_http_header_map_iter_sum(b: Bencher<'_, '_>, cookies: usize) {
    let map = headers_with_cookies(cookies);

    b.bench(|| {
        black_box(&map)
            .iter()
            .map(|(name, value)| name.as_str().len() + value.as_bytes().len())
            .sum::<usize>()
    });
}

#[divan::bench(sample_size = 128, args = COUNTS)]
fn actix_http_header_map_iter_for_loop(b: Bencher<'_, '_>, cookies: usize) {
    let map = headers_with_cookies(cookies);

    b.bench(|| visit_headers(black_box(&map)));
}

fn fill_response(map: &mut HeaderMap) {
    map.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    map.insert(header::CONTENT_LENGTH, HeaderValue::from_static("42"));
    map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    map.insert(header::SERVER, HeaderValue::from_static("example"));
}

fn headers_with_values(name: &HeaderName, count: usize) -> HeaderMap {
    let mut map = request_headers();

    for _ in 0..count {
        map.append(name.clone(), HeaderValue::from_static("id=123"));
    }

    map
}

fn headers_with_cookies(count: usize) -> HeaderMap {
    headers_with_values(&header::SET_COOKIE, count)
}

fn append_cookies_to(map: &mut HeaderMap, count: usize) {
    for _ in 0..count {
        map.append(header::SET_COOKIE, HeaderValue::from_static("id=123"));
    }
}

fn shaped_headers(shape: Shape) -> HeaderMap {
    match shape {
        Shape::Empty => HeaderMap::new(),
        Shape::Response => {
            let mut map = HeaderMap::with_capacity(12);
            fill_response(&mut map);
            map
        }
        Shape::Request => request_headers(),
        Shape::Custom => {
            let mut map = HeaderMap::with_capacity(16);
            fill_custom(&mut map, &CUSTOM_NAMES.map(HeaderName::from_static));
            map
        }
        Shape::Large | Shape::Sparse => {
            // Same requested capacity, with either 96 or 12 distinct names.
            let mut map = HeaderMap::with_capacity(96);
            fill(&mut map);

            if matches!(shape, Shape::Large) {
                for i in map.len()..96 {
                    let name = HeaderName::from_bytes(format!("x-extra-{i}").as_bytes())
                        .expect("Valid generated header name");
                    map.append(name, HeaderValue::from_static("value"));
                }
            }

            map
        }
    }
}

#[divan::bench(sample_size = 2048, args = SHAPES)]
fn actix_http_header_map_iter_by_map_shape(b: Bencher<'_, '_>, shape: Shape) {
    let map = shaped_headers(shape);

    b.bench(|| visit_headers(black_box(&map)));
}

fn visit_headers(map: &HeaderMap) -> usize {
    let mut sum = 0;

    for (name, value) in map {
        sum += name.as_str().len() + value.as_bytes().len();
    }

    sum
}

#[divan::bench(sample_size = 32, args = [0, 4, 32])]
fn actix_http_header_map_into_iter(b: Bencher<'_, '_>, cookies: usize) {
    b.with_inputs(|| headers_with_cookies(cookies))
        .bench_local_values(|map| {
            for pair in map {
                black_box(pair);
            }
        });
}

#[divan::bench(sample_size = 32, args = [0, 4, 32])]
fn actix_http_header_map_drain(b: Bencher<'_, '_>, cookies: usize) {
    b.with_inputs(|| headers_with_cookies(cookies))
        .bench_local_refs(|map| {
            for pair in map.drain() {
                black_box(pair);
            }
        });
}

#[divan::bench(sample_size = 32)]
fn actix_http_header_map_clone_request(b: Bencher<'_, '_>) {
    let map = request_headers();

    b.bench(|| map.clone());
}

#[divan::bench(sample_size = 512)]
fn actix_http_header_map_replace_content_length(b: Bencher<'_, '_>) {
    let mut map = request_headers();

    b.bench_local(|| {
        map.insert(header::CONTENT_LENGTH, HeaderValue::from_static("43"));
        black_box(&map);
    });
}

// Use the same twelve distinct names as the custom append batch.
#[divan::bench(sample_size = 32)]
fn actix_http_header_map_clear_and_insert_custom_headers(b: Bencher<'_, '_>) {
    let names = CUSTOM_NAMES.map(HeaderName::from_static);
    let mut map = HeaderMap::with_capacity(16);
    fill_custom(&mut map, &names);

    b.bench_local(|| {
        map.clear();

        for name in &names {
            map.insert(name.clone(), HeaderValue::from_static("value"));
        }

        black_box(&map);
    });
}

#[divan::bench(sample_size = 64)]
fn actix_http_header_map_clear_and_insert_response_headers(b: Bencher<'_, '_>) {
    // Match the initial capacity of ResponseHead.
    let mut map = HeaderMap::with_capacity(12);

    b.bench_local(|| {
        map.clear();
        fill_response(&mut map);
        black_box(&map);
    });
}

#[divan::bench(sample_size = 128, args = [2, 3, 4])]
fn actix_http_header_map_clear_and_append_set_cookie_batch(b: Bencher<'_, '_>, count: usize) {
    let mut map = HeaderMap::with_capacity(12);

    b.bench_local(|| {
        map.clear();

        append_cookies_to(&mut map, count);
        black_box(&map);
    });
}

fn main() {
    divan::main();
}
