use actix_codec::{Decoder, Encoder};
use actix_http::{
    body::BodySize,
    h1::{ClientCodec, Codec, Message},
    header::{HeaderValue, HOST},
    RequestHead, Response, ServiceConfigBuilder,
};
use bytes::BytesMut;
use divan::{AllocProfiler, Bencher};

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

#[divan::bench]
fn actix_http_h1_decode_request_head(b: Bencher<'_, '_>) {
    let mut codec = Codec::default();

    b.with_inputs(|| BytesMut::from(&b"GET / HTTP/1.1\r\nHost: example.org\r\n\r\n"[..]))
        .bench_local_refs(|src| codec.decode(src).unwrap().unwrap());
}

fn decode_headers(b: Bencher<'_, '_>, mut codec: Codec, fields: usize) {
    let mut request = String::from("GET / HTTP/1.1\r\nHost: example.org\r\n");
    for i in 1..fields {
        request.push_str(&format!("X-Field-{i}: example-value\r\n"));
    }
    request.push_str("\r\n");

    b.with_inputs(|| BytesMut::from(request.as_bytes()))
        .bench_local_refs(|src| codec.decode(src).unwrap().unwrap());
}

#[divan::bench(args = [8, 32, 96])]
fn decode_headers_default(b: Bencher<'_, '_>, fields: usize) {
    decode_headers(b, Codec::default(), fields);
}

#[divan::bench(args = [8, 32])]
fn decode_headers_limit_32(b: Bencher<'_, '_>, fields: usize) {
    let config = ServiceConfigBuilder::new().h1_max_headers(32).build();
    decode_headers(b, Codec::new(config), fields);
}

#[divan::bench(args = [8, 32, 96, 128])]
fn decode_headers_limit_128(b: Bencher<'_, '_>, fields: usize) {
    let config = ServiceConfigBuilder::new().h1_max_headers(128).build();
    decode_headers(b, Codec::new(config), fields);
}

#[divan::bench]
fn actix_http_h1_encode_request_head(b: Bencher<'_, '_>) {
    let mut codec = ClientCodec::default();
    let mut dst = BytesMut::with_capacity(256);

    b.with_inputs(|| {
        let mut head = RequestHead::default();
        head.headers
            .insert(HOST, HeaderValue::from_static("example.org"));
        Message::Item((head.into(), BodySize::None))
    })
    .bench_local_values(|msg| {
        dst.clear();
        codec.encode(msg, &mut dst).unwrap();
        divan::black_box(dst.as_ref());
    });
}

#[divan::bench]
fn actix_http_h1_decode_response_head(b: Bencher<'_, '_>) {
    let mut codec = ClientCodec::default();

    b.with_inputs(|| BytesMut::from(&b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"[..]))
        .bench_local_refs(|src| codec.decode(src).unwrap().unwrap());
}

#[divan::bench]
fn actix_http_h1_encode_response_head(b: Bencher<'_, '_>) {
    let mut codec = Codec::default();
    let mut dst = BytesMut::with_capacity(256);

    b.with_inputs(|| Message::Item((Response::ok().drop_body(), BodySize::Sized(0))))
        .bench_local_values(|msg| {
            dst.clear();
            codec.encode(msg, &mut dst).unwrap();
            divan::black_box(dst.as_ref());
        });
}

#[actix_rt::main]
async fn main() {
    divan::main();
}
