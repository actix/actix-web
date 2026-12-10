#![cfg(feature = "cookies")]

use actix_web::{cookie::Cookie, http::header::SET_COOKIE, test::TestRequest, HttpResponse};

#[test]
fn encoded_cookie_round_trip() {
    let cookie = Cookie::new("session", "hello; world")
        .set_path("/app")
        .set_partitioned(true);
    let mut res = HttpResponse::Ok().finish();
    res.add_cookie(&cookie).unwrap();

    let issued = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(issued.contains("; Partitioned"));
    assert!(issued.contains("; Path=/app"));

    let req = TestRequest::default().cookie(cookie).to_http_request();
    assert_eq!(
        req.headers().get("cookie").unwrap(),
        issued.split(';').next().unwrap()
    );
    assert_eq!(req.cookie("session").unwrap().value(), "hello; world");
}
