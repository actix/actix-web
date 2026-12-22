use actix_files::Files;
use actix_web::{
    guard::{self, Host},
    http::{header, Method, StatusCode},
    test::{self, TestRequest},
    App,
};
use bytes::Bytes;

#[tokio::test(flavor = "local")]
async fn test_guard_filter() {
    let srv = test::init_service(
        App::new()
            .service(Files::new("/", "./tests/fixtures/guards/first").guard(Host("first.com")))
            .service(Files::new("/", "./tests/fixtures/guards/second").guard(Host("second.com"))),
    )
    .await;

    let req = TestRequest::with_uri("/index.txt")
        .append_header(("Host", "first.com"))
        .to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(test::read_body(res).await, Bytes::from("first"));

    let req = TestRequest::with_uri("/index.txt")
        .append_header(("Host", "second.com"))
        .to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(test::read_body(res).await, Bytes::from("second"));
}

#[tokio::test(flavor = "local")]
async fn default_method_not_allowed_includes_allow_header() {
    let srv = test::init_service(App::new().service(Files::new("/", "./tests"))).await;

    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        let req = TestRequest::default()
            .method(method)
            .uri("/test.js")
            .to_request();
        let res = test::call_service(&srv, req).await;

        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(res.headers().get(header::ALLOW).unwrap(), "GET, HEAD");
    }

    for method in [Method::GET, Method::HEAD] {
        let req = TestRequest::default()
            .method(method)
            .uri("/test.js")
            .to_request();
        let res = test::call_service(&srv, req).await;

        assert_eq!(res.status(), StatusCode::OK);
    }
}

#[tokio::test(flavor = "local")]
async fn custom_method_guard_does_not_fabricate_allow_header() {
    let srv = test::init_service(
        App::new().service(Files::new("/", "./tests").method_guard(guard::Post())),
    )
    .await;

    let req = TestRequest::get().uri("/test.js").to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(!res.headers().contains_key(header::ALLOW));

    let req = TestRequest::post().uri("/test.js").to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
}
