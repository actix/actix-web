use actix_codec::{Decoder, Encoder};
use actix_http::{
    body::BodySize,
    h1::{ClientCodec, Codec, Message},
    header::{HeaderValue, HOST},
    RequestHead, Response,
};
use bytes::BytesMut;
use divan::{AllocProfiler, Bencher};

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

#[divan::bench(sample_size = 16)]
fn actix_http_h1_decode_request_head(b: Bencher<'_, '_>) {
    let mut codec = Codec::default();

    b.with_inputs(|| BytesMut::from(&b"GET / HTTP/1.1\r\nHost: example.org\r\n\r\n"[..]))
        .bench_local_refs(|src| codec.decode(src).unwrap().unwrap());
}

#[divan::bench(sample_size = 16)]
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

#[divan::bench(sample_size = 16)]
fn actix_http_h1_decode_response_head(b: Bencher<'_, '_>) {
    let mut codec = ClientCodec::default();

    b.with_inputs(|| BytesMut::from(&b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"[..]))
        .bench_local_refs(|src| codec.decode(src).unwrap().unwrap());
}

#[divan::bench(sample_size = 128)]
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
