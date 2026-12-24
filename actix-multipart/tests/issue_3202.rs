//! Reproduction of https://github.com/actix/actix-web/issues/3202.

use std::time::Duration;

use actix_multipart::{
    form::{tempfile::TempFile, FieldReader, Limits},
    Multipart,
};
use actix_web::{
    dev, error::ErrorBadRequest, test::TestRequest, web, App, FromRequest, HttpResponse,
};
use futures_util::StreamExt as _;
use test_case::test_case;
use tokio::time::timeout;

async fn upload(req: dev::ServiceRequest) -> actix_web::Result<dev::ServiceResponse> {
    let (req, mut payload) = req.into_parts();

    let mut multipart = Multipart::from_request(&req, &mut payload).await?;
    let field = multipart
        .next()
        .await
        .ok_or_else(|| ErrorBadRequest("no file"))??;

    let mut limits = Limits::new(1000, 1000);
    let file = TempFile::read_field(&req, field, &mut limits).await?;

    Ok(dev::ServiceResponse::new(
        req,
        HttpResponse::Ok().body(file.size.to_string()),
    ))
}

fn body(tail: &str) -> String {
    format!("--xxx\r\nContent-Disposition: form-data; name=\"my_uploaded_file\"; filename=\"test.txt\"\r\n\r\n{tail}")
}

#[test_case("Hello World\r\n", false; "missing boundary")]
#[test_case("Hello World", false; "missing boundary without trailing CRLF")]
#[test_case("--xxx--\r\n", false; "malformed empty file")]
#[test_case("\r\n--x", false; "partial boundary")]
#[test_case("\r\n--xxx--\r\n", true; "valid empty file")]
#[tokio::test(flavor = "local")]
async fn local_upload(tail: &str, valid: bool) {
    let req = TestRequest::post()
        .insert_header(("content-type", "multipart/form-data; boundary=xxx"))
        .set_payload(body(tail))
        .to_srv_request();

    let result = timeout(Duration::from_secs(1), upload(req))
        .await
        .expect("TempFile::read_field did not finish within one second");
    assert_eq!(
        result.is_ok(),
        valid,
        "unexpected upload result: {result:?}"
    );
}

#[test_case("Hello World\r\n", 400; "missing boundary")]
#[test_case("--xxx--\r\n", 400; "malformed empty file")]
#[test_case("\r\n--xxx--\r\n", 200; "valid empty file")]
#[tokio::test(flavor = "local")]
async fn live_upload(tail: &str, expected_status: u16) {
    let server = actix_test::start(|| App::new().service(web::service("/").finish(upload)));
    let response = server
        .post("/")
        .insert_header(("content-type", "multipart/form-data; boundary=xxx"))
        .timeout(Duration::from_secs(1))
        .send_body(body(tail))
        .await
        .expect("Live upload did not return a response");

    assert_eq!(response.status().as_u16(), expected_status);
}

#[tokio::test(flavor = "local")]
async fn raw_field_with_trailing_crlf_returns_error() {
    let (req, mut payload) = TestRequest::post()
        .insert_header(("content-type", "multipart/form-data; boundary=xxx"))
        .set_payload(body("\r\n"))
        .to_http_parts();

    let mut multipart = Multipart::from_request(&req, &mut payload).await.unwrap();
    let mut field = multipart.next().await.unwrap().unwrap();

    let result = timeout(Duration::from_secs(1), field.next())
        .await
        .expect("Raw Field stream did not finish at EOF");
    assert!(matches!(
        result,
        Some(Err(actix_multipart::MultipartError::Incomplete))
    ));
}
