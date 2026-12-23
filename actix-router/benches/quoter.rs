use std::{borrow::Cow, fmt::Write as _};

use actix_router::Quoter;
use divan::Bencher;

#[derive(Clone, Copy, Debug)]
enum Input {
    Quoted,
    Unquoted,
}

fn path(input: Input) -> String {
    match input {
        Input::Quoted => (0..=0x7f).fold(String::new(), |mut buf, c| {
            write!(&mut buf, "%{c:02X}").unwrap();
            buf
        }),
        Input::Unquoted => (0..=0x7f).map(char::from).collect(),
    }
}

#[divan::bench(sample_size = 32, args = [Input::Quoted, Input::Unquoted])]
fn actix_router_requote_path(b: Bencher<'_, '_>, input: Input) {
    let quoter = Quoter::new(b"", b"");
    let path = path(input);
    b.bench_local(|| quoter.requote(divan::black_box(path.as_bytes())));
}

#[divan::bench(sample_size = 32, args = [Input::Quoted, Input::Unquoted])]
fn actix_router_percent_decode_path(b: Bencher<'_, '_>, input: Input) {
    let path = path(input);
    b.bench_local(|| {
        let decoded = percent_encoding::percent_decode(divan::black_box(path.as_bytes()));
        Cow::<[u8]>::from(decoded)
    });
}

#[global_allocator]
static ALLOC: divan::AllocProfiler = divan::AllocProfiler::system();

fn main() {
    divan::main();
}
