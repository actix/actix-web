#[path = "../src/fixtures.rs"]
#[cfg_attr(
    unix,
    expect(dead_code, reason = "These tests do not use FIFO fixtures")
)]
mod fixtures;

use actix_files::{Files, NamedFile};
use actix_web::{
    http::{
        header::{self, HeaderValue},
        StatusCode,
    },
    test::{self, TestRequest},
    web, App,
};

use self::fixtures::{file, temp_dir};

#[tokio::test(flavor = "local")]
async fn test_utf8_file_contents() {
    // use default ISO-8859-1 encoding
    let srv = test::init_service(App::new().service(Files::new("/", "./tests"))).await;

    let req = TestRequest::with_uri("/utf8.txt").to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("text/plain; charset=utf-8")),
    );

    // disable UTF-8 attribute
    let srv =
        test::init_service(App::new().service(Files::new("/", "./tests").prefer_utf8(false))).await;

    let req = TestRequest::with_uri("/utf8.txt").to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("text/plain")),
    );
}

#[tokio::test(flavor = "local")]
async fn test_compression_encodings() {
    use actix_web::body::{BodySize, MessageBody};

    let utf8_txt_len = std::fs::metadata("./tests/utf8.txt").unwrap().len();
    let utf8_txt_br_len = std::fs::metadata("./tests/utf8.txt.br").unwrap().len();
    let utf8_txt_gz_len = std::fs::metadata("./tests/utf8.txt.gz").unwrap().len();

    let srv =
        test::init_service(App::new().service(Files::new("/", "./tests").try_compressed())).await;

    macro_rules! assert_served_encoding {
        ($srv:expr, $accept:literal => $encoding:expr, $size:expr) => {{
            let req = TestRequest::with_uri("/utf8.txt")
                .insert_header((header::ACCEPT_ENCODING, $accept))
                .to_request();
            let res = test::call_service(&$srv, req).await;

            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                res.headers().get(header::CONTENT_TYPE),
                Some(&HeaderValue::from_static("text/plain; charset=utf-8")),
            );

            let expected = $encoding.map(HeaderValue::from_static);
            assert_eq!(
                res.headers().get(header::CONTENT_ENCODING),
                expected.as_ref()
            );

            if expected.is_some() {
                assert_eq!(
                    res.headers().get(header::VARY),
                    Some(&HeaderValue::from_static("accept-encoding")),
                );
            }

            assert_eq!(res.into_body().size(), BodySize::Sized($size));
        }};
    }

    assert_served_encoding!(srv, "gzip" => Some("gzip"), utf8_txt_gz_len);
    assert_served_encoding!(srv, "gzip;q=0.6,br;q=0.8,*" => Some("br"), utf8_txt_br_len);

    // Fall back to the original file if the requested encoding is missing or refused.
    assert_served_encoding!(srv, "zstd" => None, utf8_txt_len);
    assert_served_encoding!(srv, "zstd;q=1, gzip;q=0" => None, utf8_txt_len);

    // Can still request a compressed file directly
    let req = TestRequest::with_uri("/utf8.txt.gz").to_request();
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/gzip")),
    );
    assert_eq!(res.headers().get(header::CONTENT_ENCODING), None,);

    // Don't try compressed files
    let srv = test::init_service(App::new().service(Files::new("/", "./tests"))).await;

    assert_served_encoding!(srv, "gzip" => None, utf8_txt_len);
}

#[tokio::test(flavor = "local")]
async fn test_compression_encodings_multiple_directories() {
    use actix_web::body::MessageBody;

    let first_dir = temp_dir([]);
    let second_dir = temp_dir([file("fallback.txt.gz", "compressed")]);

    let compressed_path = second_dir.join("fallback.txt.gz");
    let compressed_len = std::fs::metadata(compressed_path).unwrap().len();

    let srv = test::init_service(
        App::new().service(Files::new("/", [first_dir.path(), second_dir.path()]).try_compressed()),
    )
    .await;

    let mut req = TestRequest::with_uri("/fallback.txt").to_request();
    req.headers_mut().insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("gzip"),
    );
    let res = test::call_service(&srv, req).await;

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static("text/plain; charset=utf-8")),
    );
    assert_eq!(
        res.headers().get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip")),
    );
    assert_eq!(
        res.into_body().size(),
        actix_web::body::BodySize::Sized(compressed_len),
    );
}

#[tokio::test(flavor = "local")]
async fn partial_range_response_encoding() {
    let srv = test::init_service(App::new().default_service(web::to(|| async {
        NamedFile::open("./tests/test.binary").unwrap()
    })))
    .await;

    // range request without accept-encoding returns no content-encoding header
    let req = TestRequest::with_uri("/")
        .append_header((header::RANGE, "bytes=10-20"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert!(!res.headers().contains_key(header::CONTENT_ENCODING));

    // range request with accept-encoding still returns no content-encoding header
    let req = TestRequest::with_uri("/")
        .append_header((header::RANGE, "bytes=10-20"))
        .append_header((header::ACCEPT_ENCODING, "gzip"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert!(!res.headers().contains_key(header::CONTENT_ENCODING));
}

#[tokio::test(flavor = "local")]
async fn test_compression_vary_and_identity_negotiation() {
    let srv =
        test::init_service(App::new().service(Files::new("/", "./tests").try_compressed())).await;
    let vary_ae = HeaderValue::from_static("accept-encoding");

    // (uri, accept_encoding, expected_status, expected_content_encoding)
    let cases = [
        // Identity fallback must still emit Vary: accept-encoding.
        ("/utf8.txt", Some("zstd"), StatusCode::OK, None),
        (
            "/utf8.txt",
            Some("zstd;q=1, gzip;q=0"),
            StatusCode::OK,
            None,
        ),
        ("/utf8.txt", None, StatusCode::OK, None),
        // Excluded identity without a matching compressed file returns 406.
        (
            "/utf8.txt",
            Some("identity;q=0"),
            StatusCode::NOT_ACCEPTABLE,
            None,
        ),
        ("/utf8.txt", Some("*;q=0"), StatusCode::NOT_ACCEPTABLE, None),
        (
            "/utf8.txt",
            Some("zstd, *;q=0"),
            StatusCode::NOT_ACCEPTABLE,
            None,
        ),
        (
            "/utf8.txt",
            Some("zstd, identity;q=0"),
            StatusCode::NOT_ACCEPTABLE,
            None,
        ),
        // Acceptable compressed file or explicit non-zero identity still succeeds.
        (
            "/utf8.txt",
            Some("gzip, identity;q=0"),
            StatusCode::OK,
            Some("gzip"),
        ),
        (
            "/utf8.txt",
            Some("*;q=0, identity;q=0.5"),
            StatusCode::OK,
            None,
        ),
    ];

    for (uri, accept, status, encoding) in cases {
        let mut req = TestRequest::with_uri(uri);
        if let Some(accept) = accept {
            req = req.insert_header((header::ACCEPT_ENCODING, accept));
        }
        let res = test::call_service(&srv, req.to_request()).await;

        assert_eq!(res.status(), status, "accept-encoding={accept:?}");
        assert_eq!(
            res.headers().get(header::CONTENT_ENCODING),
            encoding.map(HeaderValue::from_static).as_ref(),
            "accept-encoding={accept:?}",
        );
        assert_eq!(
            res.headers().get(header::VARY),
            Some(&vary_ae),
            "accept-encoding={accept:?}",
        );
    }

    // Nonexistent file must stay 404, not 406.
    let req = TestRequest::with_uri("/does-not-exist.txt")
        .insert_header((header::ACCEPT_ENCODING, "identity;q=0"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Without try_compressed(), never emit Vary: accept-encoding or reject identity;q=0.
    let plain_srv = test::init_service(App::new().service(Files::new("/", "./tests"))).await;
    for accept in [None, Some("gzip"), Some("identity;q=0")] {
        let mut req = TestRequest::with_uri("/utf8.txt");
        if let Some(accept) = accept {
            req = req.insert_header((header::ACCEPT_ENCODING, accept));
        }
        let res = test::call_service(&plain_srv, req.to_request()).await;

        assert_eq!(res.status(), StatusCode::OK, "accept-encoding={accept:?}");
        assert_eq!(res.headers().get(header::CONTENT_ENCODING), None);
        assert_eq!(res.headers().get(header::VARY), None);
    }
}

#[tokio::test(flavor = "local")]
async fn test_compression_not_acceptable_multidir_and_index() {
    let dir1 = temp_dir([
        file("foo.txt", "plain"),
        file("index.html", "<h1>plain</h1>"),
    ]);
    let dir2 = temp_dir([file("foo.txt.gz", "compressed-from-dir2")]);
    let vary_ae = HeaderValue::from_static("accept-encoding");

    let srv = test::init_service(
        App::new().service(
            Files::new("/", [dir1.path(), dir2.path()])
                .index_file("index.html")
                .try_compressed(),
        ),
    )
    .await;

    // dir1 has only uncompressed foo.txt (rejected); fall through to dir2's foo.txt.gz.
    let req = TestRequest::with_uri("/foo.txt")
        .insert_header((header::ACCEPT_ENCODING, "gzip, identity;q=0"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip")),
    );
    assert_eq!(res.headers().get(header::VARY), Some(&vary_ae));
    assert_eq!(test::read_body(res).await, "compressed-from-dir2");

    // When no directory has an acceptable encoding for foo.txt, return 406.
    let req = TestRequest::with_uri("/foo.txt")
        .insert_header((header::ACCEPT_ENCODING, "zstd, identity;q=0"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(res.headers().get(header::CONTENT_ENCODING), None);
    assert_eq!(res.headers().get(header::VARY), Some(&vary_ae));

    // Directory index file with uncompressed version only and identity excluded returns 406.
    let req = TestRequest::with_uri("/")
        .insert_header((header::ACCEPT_ENCODING, "identity;q=0"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(res.headers().get(header::CONTENT_ENCODING), None);
    assert_eq!(res.headers().get(header::VARY), Some(&vary_ae));
}

#[tokio::test(flavor = "local")]
async fn slash_redirect_precedes_not_acceptable_for_index() {
    let dir = temp_dir([file("docs/index.html", "plain index")]);
    let srv = test::init_service(
        App::new().service(
            Files::new("/", dir.path())
                .index_file("index.html")
                .try_compressed()
                .redirect_to_slash_directory(),
        ),
    )
    .await;

    let request = |uri: &str| {
        TestRequest::with_uri(uri)
            .insert_header((header::ACCEPT_ENCODING, "identity;q=0"))
            .to_request()
    };

    let res = test::call_service(&srv, request("/docs")).await;
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);

    let location = res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(location, "/docs/");

    let res = test::call_service(&srv, request(location)).await;
    assert_eq!(res.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(res.headers().get(header::VARY).unwrap(), "accept-encoding");
}

#[tokio::test(flavor = "local")]
async fn compressed_non_success_responses_omit_content_encoding() {
    let br_len = std::fs::metadata("./tests/utf8.txt.br").unwrap().len();
    let expected_unsatisfiable = format!("bytes */{br_len}");

    let srv =
        test::init_service(App::new().service(Files::new("/", "./tests").try_compressed())).await;

    let req = TestRequest::with_uri("/utf8.txt")
        .insert_header((header::ACCEPT_ENCODING, "br"))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("br"))
    );
    assert_eq!(
        res.headers().get(header::VARY),
        Some(&HeaderValue::from_static("accept-encoding"))
    );
    let etag = res.headers().get(header::ETAG).unwrap().clone();

    // 304 keeps ETag and Vary, drops Content-Encoding and representation metadata.
    let req = TestRequest::with_uri("/utf8.txt")
        .insert_header((header::ACCEPT_ENCODING, "br"))
        .insert_header((header::IF_NONE_MATCH, etag))
        .to_request();
    let res = test::call_service(&srv, req).await;
    assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
    assert!(res.headers().contains_key(header::ETAG));
    assert_eq!(
        res.headers().get(header::VARY),
        Some(&HeaderValue::from_static("accept-encoding"))
    );
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_DISPOSITION,
        header::CONTENT_ENCODING,
        header::LAST_MODIFIED,
        header::ACCEPT_RANGES,
    ] {
        assert!(!res.headers().contains_key(&name), "304 should omit {name}");
    }
    assert!(test::read_body(res).await.is_empty());

    // 412 and 416 keep validators (ETag, Last-Modified) and drop body metadata; 400 drops all.
    let error_cases = [
        (
            header::IF_MATCH,
            HeaderValue::from_static("\"stale\""),
            StatusCode::PRECONDITION_FAILED,
            None,
            true,
        ),
        (
            header::RANGE,
            HeaderValue::from_static("bytes=999999-"),
            StatusCode::RANGE_NOT_SATISFIABLE,
            Some(expected_unsatisfiable.as_str()),
            true,
        ),
        (
            header::RANGE,
            HeaderValue::from_bytes(b"bytes=0-\xff").unwrap(),
            StatusCode::BAD_REQUEST,
            None,
            false,
        ),
    ];

    for (req_header, req_value, expected_status, expected_content_range, expect_validators) in
        error_cases
    {
        let req = TestRequest::with_uri("/utf8.txt")
            .insert_header((header::ACCEPT_ENCODING, "br"))
            .insert_header((req_header, req_value))
            .to_request();
        let res = test::call_service(&srv, req).await;

        assert_eq!(res.status(), expected_status);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_RANGE)
                .map(|val| val.to_str().unwrap()),
            expected_content_range
        );
        if expect_validators {
            assert!(
                res.headers().contains_key(header::ETAG),
                "{expected_status} should include ETag"
            );
            assert!(
                res.headers().contains_key(header::LAST_MODIFIED),
                "{expected_status} should include Last-Modified"
            );
        } else {
            assert!(
                !res.headers().contains_key(header::ETAG),
                "{expected_status} should omit ETag"
            );
            assert!(
                !res.headers().contains_key(header::LAST_MODIFIED),
                "{expected_status} should omit Last-Modified"
            );
        }
        for name in [
            header::CONTENT_TYPE,
            header::CONTENT_DISPOSITION,
            header::CONTENT_ENCODING,
            header::ACCEPT_RANGES,
        ] {
            assert!(
                !res.headers().contains_key(&name),
                "{expected_status} should omit {name}"
            );
        }
        assert!(test::read_body(res).await.is_empty());
    }
}
