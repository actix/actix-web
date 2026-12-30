use actix_codec::{Decoder, Encoder};
use actix_http::{
    body::BodySize,
    h1::{ClientCodec, Codec, Message},
    header::{HeaderValue, HOST},
    RequestHead, Response,
};
use bytes::{Bytes, BytesMut};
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

const CHUNK: Bytes = Bytes::from_static(&[b'x'; 64]);

fn chunked_response_codec() -> Codec {
    let mut codec = Codec::default();

    // Start one chunked response outside the timed loop. Each iteration continues the same body.
    let head = Message::Item((Response::ok().drop_body(), BodySize::Stream));
    codec.encode(head, &mut BytesMut::new()).unwrap();

    codec
}

#[divan::bench(sample_size = 4)]
fn actix_http_h1_encode_chunked_response_reused(b: Bencher<'_, '_>) {
    let mut codec = chunked_response_codec();
    let mut dst = BytesMut::with_capacity(8192);

    // All 64 chunks fit in the buffer, including their framing.
    b.bench_local(|| {
        dst.clear();

        for _ in 0..64 {
            codec.encode(Message::Chunk(Some(CHUNK)), &mut dst).unwrap();
        }

        divan::black_box(dst.as_ref());
    });
}

#[divan::bench(sample_size = 16)]
fn actix_http_h1_encode_chunked_response_fresh(b: Bencher<'_, '_>) {
    let mut codec = chunked_response_codec();

    // Include buffer allocation and growth for a single chunk.
    b.bench_local(|| {
        let mut dst = BytesMut::new();
        codec.encode(Message::Chunk(Some(CHUNK)), &mut dst).unwrap();
        divan::black_box(dst.as_ref());
    });
}

#[actix_rt::main]
async fn main() {
    divan::main();
}
