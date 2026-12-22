use std::time::SystemTime;

use actix_http::header::HttpDate;
use divan::{black_box, AllocProfiler, Bencher};

#[global_allocator]
static ALLOC: AllocProfiler = AllocProfiler::system();

#[divan::bench(sample_size = 64)]
fn actix_http_format_date_header(b: Bencher<'_, '_>) {
    let now = SystemTime::now();

    b.bench(|| {
        black_box(HttpDate::from(black_box(now)).to_string());
    })
}

fn main() {
    divan::main();
}
