#[path = "../src/fixtures.rs"]
#[cfg_attr(
    unix,
    expect(dead_code, reason = "These tests do not use FIFO fixtures")
)]
mod fixtures;

use actix_files::{HttpRange, NamedFile, ParseRangeErr, UriSegmentError};
use actix_web::{
    body::{to_bytes, BodySize, MessageBody},
    http::{header, Method, StatusCode},
    test::TestRequest,
};

use self::fixtures::{file, temp_dir};

async fn assert_range_ignored(method: Method, range: &str) {
    let dir = temp_dir([file("file.txt", "0123456789")]);
    let path = dir.join("file.txt");

    let req = TestRequest::default()
        .method(method)
        .insert_header((header::RANGE, range))
        .to_http_request();
    let res = NamedFile::open(path).unwrap().into_response(&req);

    assert_eq!(res.status(), StatusCode::OK);
    assert!(!res.headers().contains_key(header::CONTENT_RANGE));

    // The HTTP layer uses this size for Content-Length and omits the body for HEAD.
    assert_eq!(res.body().size(), BodySize::Sized(10));
    assert_eq!(to_bytes(res.into_body()).await.unwrap(), &b"0123456789"[..]);
}

#[tokio::test(flavor = "local")]
async fn head_ignores_valid_range() {
    assert_range_ignored(Method::HEAD, "bytes=2-4").await;
}

#[tokio::test(flavor = "local")]
async fn head_ignores_unsatisfiable_range() {
    assert_range_ignored(Method::HEAD, "bytes=100-200").await;
}

#[tokio::test(flavor = "local")]
async fn post_ignores_valid_range() {
    assert_range_ignored(Method::POST, "bytes=2-4").await;
}

#[tokio::test(flavor = "local")]
async fn post_ignores_unsatisfiable_range() {
    assert_range_ignored(Method::POST, "bytes=100-200").await;
}

#[test]
fn uri_segment_error_implements_std_error() {
    fn assert_std_error<T: std::error::Error>() {}
    assert_std_error::<UriSegmentError>();
}

#[test]
fn parse_range_err_is_nameable() {
    let res: Result<Vec<HttpRange>, ParseRangeErr> = HttpRange::parse("bytes=1-0", 10);
    assert!(res.is_err());
}
