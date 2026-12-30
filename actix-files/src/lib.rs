//! Static file serving for Actix Web.
//!
//! Provides a non-blocking service for serving static files from disk.
//!
//! # Examples
//! ```
//! use actix_web::App;
//! use actix_files::Files;
//!
//! let app = App::new()
//!     .service(Files::new("/static", ".").prefer_utf8(true));
//! ```

#![warn(missing_docs, missing_debug_implementations)]
#![doc(html_logo_url = "https://actix.rs/img/logo.png")]
#![doc(html_favicon_url = "https://actix.rs/favicon.ico")]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::path::Path;

use actix_service::boxed::{BoxService, BoxServiceFactory};
use actix_web::{
    dev::{RequestHead, ServiceRequest, ServiceResponse},
    error::Error,
    http::header::DispositionType,
};
use mime_guess::from_ext;

mod chunked;
mod directory;
mod encoding;
mod error;
mod files;
#[cfg(test)]
mod fixtures;
mod hidden_files;
mod named;
mod path_buf;
mod range;
mod service;

pub use self::{
    chunked::ChunkedReadFile,
    directory::Directory,
    error::UriSegmentError,
    files::{Files, FilesDirs},
    hidden_files::HiddenFilesPolicy,
    named::NamedFile,
    path_buf::PathBufWrap,
    range::HttpRange,
    service::FilesService,
};
use self::{
    directory::{directory_listing, DirectoryRenderer},
    error::FilesError,
};

type HttpService = BoxService<ServiceRequest, ServiceResponse, Error>;
type HttpNewService = BoxServiceFactory<(), ServiceRequest, ServiceResponse, Error, ()>;

/// Return the MIME type associated with a filename extension (case-insensitive).
/// If `ext` is empty or no associated type for the extension was found, returns
/// the type `application/octet-stream`.
#[inline]
pub fn file_extension_to_mime(ext: &str) -> mime::Mime {
    from_ext(ext).first_or_octet_stream()
}

type MimeOverride = dyn Fn(&mime::Name<'_>) -> DispositionType;

type PathFilter = dyn Fn(&Path, &RequestHead) -> bool;

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        fmt::Write as _,
        fs,
        io::Write as _,
        ops::Add,
        panic::{RefUnwindSafe, UnwindSafe},
        path::PathBuf,
        str,
        time::{Duration, SystemTime},
    };

    use actix_http::header::HttpDate;
    use actix_web::{
        body,
        dev::ServiceFactory,
        guard,
        http::{
            header::{self, ContentDisposition, DispositionParam},
            Method, StatusCode,
        },
        middleware::Compress,
        test::{self, TestRequest},
        web::{self, Bytes},
        App, HttpResponse, Responder,
    };
    use static_assertions::assert_impl_all;

    use super::*;
    #[cfg(unix)]
    use crate::fixtures::{fifo, symlink};
    use crate::{
        fixtures::{dir, file, temp_dir},
        named::File,
    };

    assert_impl_all!(Directory: Send, Sync, UnwindSafe, RefUnwindSafe, Unpin);

    #[tokio::test(flavor = "local")]
    async fn test_file_extension_to_mime() {
        let m = file_extension_to_mime("");
        assert_eq!(m, mime::APPLICATION_OCTET_STREAM);

        let m = file_extension_to_mime("jpg");
        assert_eq!(m, mime::IMAGE_JPEG);

        let m = file_extension_to_mime("invalid extension!!");
        assert_eq!(m, mime::APPLICATION_OCTET_STREAM);

        let m = file_extension_to_mime("");
        assert_eq!(m, mime::APPLICATION_OCTET_STREAM);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_none_match_get_and_head() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let etag = file.etag().unwrap().to_string();

        for method in [Method::GET, Method::HEAD] {
            for value in [etag.as_str(), "*"] {
                let req = TestRequest::default()
                    .method(method.clone())
                    .insert_header((header::IF_NONE_MATCH, value))
                    .to_http_request();
                let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);

                assert_eq!(
                    resp.status(),
                    StatusCode::NOT_MODIFIED,
                    "{method} with matching If-None-Match {value} should return 304"
                );
                assert!(
                    body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                    "{method} with matching If-None-Match {value} should have an empty body"
                );
            }
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_none_match_post() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let etag = file.etag().unwrap().to_string();

        for value in [etag.as_str(), "*"] {
            let req = TestRequest::post()
                .insert_header((header::IF_NONE_MATCH, value))
                .to_http_request();
            let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);

            assert_eq!(
                resp.status(),
                StatusCode::PRECONDITION_FAILED,
                "POST with matching If-None-Match {value} should return 412"
            );
            assert!(
                body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                "POST with matching If-None-Match {value} should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_modified_since_get_and_head() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = file.last_modified().unwrap();

        for method in [Method::GET, Method::HEAD] {
            let req = TestRequest::default()
                .method(method.clone())
                .insert_header((header::IF_MODIFIED_SINCE, since))
                .to_http_request();
            let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);

            assert_eq!(
                resp.status(),
                StatusCode::NOT_MODIFIED,
                "{method} with matching If-Modified-Since should return 304"
            );
            assert!(
                body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                "{method} with matching If-Modified-Since should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_modified_since_post() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = file.last_modified().unwrap();

        let req = TestRequest::post()
            .insert_header((header::IF_MODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.into_response(&req);

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "POST should ignore If-Modified-Since and return 200"
        );

        let bytes = body::to_bytes(resp.into_body()).await.unwrap();

        assert_eq!(
            bytes.as_ref(),
            fs::read("Cargo.toml").unwrap(),
            "POST should return the full file despite If-Modified-Since"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_modified_since_without_if_none_match() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = header::HttpDate::from(SystemTime::now().add(Duration::from_secs(60)));

        let req = TestRequest::default()
            .insert_header((header::IF_MODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_modified_since_without_if_none_match_same() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = file.last_modified().unwrap();

        let req = TestRequest::default()
            .insert_header((header::IF_MODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_modified_since_with_if_none_match() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = header::HttpDate::from(SystemTime::now().add(Duration::from_secs(60)));

        let req = TestRequest::default()
            .insert_header((header::IF_NONE_MATCH, "miss_etag"))
            .insert_header((header::IF_MODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_ne!(resp.status(), StatusCode::NOT_MODIFIED);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_match_overrides_if_unmodified_since() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let etag = file.etag().unwrap();
        let since = header::HttpDate::from(SystemTime::UNIX_EPOCH);

        let req = TestRequest::default()
            .insert_header((header::IF_MATCH, etag))
            .insert_header((header::IF_UNMODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_match_failure_with_if_unmodified_since() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = file.last_modified().unwrap();

        let req = TestRequest::default()
            .insert_header((header::IF_MATCH, "\"nonmatching-etag\""))
            .insert_header((header::IF_UNMODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[test]
    fn test_malformed_if_match_returns_412() {
        let since = NamedFile::open("Cargo.toml")
            .unwrap()
            .last_modified()
            .unwrap();

        let malformed_headers = [
            b"".as_slice(),
            b"invalid",
            b"*foo, foo",
            b"\xff",
            b"\"\xff\"",
            b"*, \"nonmatching\"",
        ];

        for raw in malformed_headers {
            let file = NamedFile::open("Cargo.toml").unwrap();
            let req = TestRequest::default()
                .insert_header((header::IF_MATCH, raw))
                .insert_header((header::IF_UNMODIFIED_SINCE, since))
                .to_http_request();
            let resp = file.respond_to(&req);
            assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED, "{raw:?}");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_unmodified_since() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = file.last_modified().unwrap();

        let req = TestRequest::default()
            .insert_header((header::IF_UNMODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_if_unmodified_since_failed() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let since = header::HttpDate::from(SystemTime::UNIX_EPOCH);

        let req = TestRequest::default()
            .insert_header((header::IF_UNMODIFIED_SINCE, since))
            .to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::PRECONDITION_FAILED);
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_text() {
        assert!(NamedFile::open("test--").is_err());
        let mut file = NamedFile::open("Cargo.toml").unwrap();
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/x-toml"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"Cargo.toml\""
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_content_disposition() {
        assert!(NamedFile::open("test--").is_err());
        let mut file = NamedFile::open("Cargo.toml").unwrap();
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"Cargo.toml\""
        );

        let file = NamedFile::open("Cargo.toml")
            .unwrap()
            .disable_content_disposition();
        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert!(resp.headers().get(header::CONTENT_DISPOSITION).is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_non_ascii_file_name() {
        let file = crate::named::File::open("Cargo.toml").unwrap();

        let mut file = NamedFile::from_file(file, "貨物.toml").unwrap();
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/x-toml"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"__.toml\"; filename*=UTF-8''%E8%B2%A8%E7%89%A9.toml"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_set_content_type() {
        let mut file = NamedFile::open("Cargo.toml")
            .unwrap()
            .set_content_type(mime::TEXT_XML);
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/xml"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"Cargo.toml\""
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_image() {
        let mut file = NamedFile::open("tests/test.png").unwrap();
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"test.png\""
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_javascript() {
        let file = NamedFile::open("tests/test.js").unwrap();

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript",
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"test.js\"",
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_image_attachment() {
        let cd = ContentDisposition {
            disposition: DispositionType::Attachment,
            parameters: vec![DispositionParam::Filename(String::from("test.png"))],
        };
        let mut file = NamedFile::open("tests/test.png")
            .unwrap()
            .set_content_disposition(cd);
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"test.png\""
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_binary() {
        let mut file = NamedFile::open("tests/test.binary").unwrap();
        {
            file.file();
            let _f: &File = &file;
        }
        {
            let _f: &mut File = &mut file;
        }

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/octet-stream"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "attachment; filename=\"test.binary\""
        );
    }

    #[allow(deprecated)]
    #[tokio::test(flavor = "local")]
    async fn status_code_customize_same_output() {
        let file1 = NamedFile::open("Cargo.toml")
            .unwrap()
            .set_status_code(StatusCode::NOT_FOUND);

        let file2 = NamedFile::open("Cargo.toml")
            .unwrap()
            .customize()
            .with_status(StatusCode::NOT_FOUND);

        let req = TestRequest::default().to_http_request();
        let res1 = file1.respond_to(&req);
        let res2 = file2.respond_to(&req);

        assert_eq!(res1.status(), StatusCode::NOT_FOUND);
        assert_eq!(res2.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_status_code_text() {
        let mut file = NamedFile::open("Cargo.toml").unwrap();

        {
            file.file();
            let _f: &File = &file;
        }

        {
            let _f: &mut File = &mut file;
        }

        let file = file.customize().with_status(StatusCode::NOT_FOUND);

        let req = TestRequest::default().to_http_request();
        let resp = file.respond_to(&req);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/x-toml"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"Cargo.toml\""
        );
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_mime_override() {
        fn all_attachment(_: &mime::Name<'_>) -> DispositionType {
            DispositionType::Attachment
        }

        let srv = test::init_service(
            App::new().service(
                Files::new("/", ".")
                    .mime_override(all_attachment)
                    .index_file("Cargo.toml"),
            ),
        )
        .await;

        let request = TestRequest::get().uri("/").to_request();
        let response = test::call_service(&srv, request).await;
        assert_eq!(response.status(), StatusCode::OK);

        let content_disposition = response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .expect("To have CONTENT_DISPOSITION");
        let content_disposition = content_disposition
            .to_str()
            .expect("Convert CONTENT_DISPOSITION to str");
        assert_eq!(content_disposition, "attachment; filename=\"Cargo.toml\"");
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_ranges_status_code() {
        let srv = test::init_service(
            App::new().service(Files::new("/test", ".").index_file("Cargo.toml")),
        )
        .await;

        // Valid range header
        let request = TestRequest::get()
            .uri("/t%65st/Cargo.toml")
            .insert_header((header::RANGE, "bytes=10-20"))
            .to_request();
        let response = test::call_service(&srv, request).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);

        // Invalid range header
        let request = TestRequest::get()
            .uri("/t%65st/Cargo.toml")
            .insert_header((header::RANGE, "bytes=1-0"))
            .to_request();
        let response = test::call_service(&srv, request).await;

        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_malformed_ranges_return_416() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"0123456789").unwrap();

        for range in [
            "bytes=+0-+1",
            "bytes=0 - 1",
            "bytes=0-1, 2 -3",
            "bytes=20-+30, 0-1",
            "bytes=20-10, 0-1",
        ] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(
                response.status(),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "Range {range:?} should return 416"
            );
            assert_eq!(
                response.headers().get(header::CONTENT_RANGE).unwrap(),
                "bytes */10",
                "Range {range:?} should return Content-Range: bytes */10"
            );
            assert!(
                body::to_bytes(response.into_body())
                    .await
                    .unwrap()
                    .is_empty(),
                "Range {range:?} should have an empty response body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_ignores_range_for_empty_file() {
        let file = tempfile::NamedTempFile::new().unwrap();

        for range in ["bytes=-1", "bytes=0-5,-1", "bytes=0-0", "bytes=-0"] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "Range {range:?} on 0-byte file should return 200"
            );
            assert!(
                !response.headers().contains_key(header::CONTENT_RANGE),
                "Range {range:?} on 0-byte file should omit Content-Range"
            );
            assert_eq!(
                body::MessageBody::size(response.body()),
                body::BodySize::Sized(0),
                "Range {range:?} on 0-byte file should report 0-byte body size"
            );
            assert!(
                body::to_bytes(response.into_body())
                    .await
                    .unwrap()
                    .is_empty(),
                "Range {range:?} on 0-byte file should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_range_allows_list_whitespace() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"0123456789").unwrap();

        for (range, content_range, expected_body) in [
            ("bytes=0-1", "bytes 0-1/10", "01"),
            ("bytes=-2", "bytes 8-9/10", "89"),
            ("bytes=8-", "bytes 8-9/10", "89"),
            ("bytes=0-1, 2-3", "bytes 0-1/10", "01"),
            ("bytes= 0-1 \t,\t 2-3 \t", "bytes 0-1/10", "01"),
            ("bytes= -2 \t,\t 0-1", "bytes 8-9/10", "89"),
            ("bytes= 8- \t,\t 0-1", "bytes 8-9/10", "89"),
            ("bytes=20-30, 0-1", "bytes 0-1/10", "01"),
            ("bytes=, 0-1 , , 2-3,", "bytes 0-1/10", "01"),
        ] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(
                response.status(),
                StatusCode::PARTIAL_CONTENT,
                "Range {range:?} should return 206"
            );
            assert_eq!(
                response.headers().get(header::CONTENT_RANGE).unwrap(),
                content_range,
                "Range {range:?} should return Content-Range: {content_range}"
            );
            assert_eq!(
                body::to_bytes(response.into_body()).await.unwrap(),
                expected_body,
                "Range {range:?} should return the requested bytes"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_if_none_match_before_range() {
        let req = TestRequest::get().to_http_request();
        let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);
        let etag = resp.headers().get(header::ETAG).unwrap().clone();

        for range in ["bytes=999999999-", "bytes=0-9"] {
            let req = TestRequest::get()
                .insert_header((header::IF_NONE_MATCH, etag.clone()))
                .insert_header((header::RANGE, range))
                .to_http_request();
            let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);

            assert_eq!(
                resp.status(),
                StatusCode::NOT_MODIFIED,
                "matching If-None-Match with {range} should return 304"
            );
            assert!(
                !resp.headers().contains_key(header::CONTENT_RANGE),
                "conditional response with {range} should omit Content-Range"
            );
            assert!(
                body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                "conditional response with {range} should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_if_match_before_range() {
        for range in ["bytes=999999999-", "bytes=0-9"] {
            let req = TestRequest::get()
                .insert_header((header::IF_MATCH, "\"stale\""))
                .insert_header((header::RANGE, range))
                .to_http_request();
            let resp = NamedFile::open("Cargo.toml").unwrap().into_response(&req);

            assert_eq!(
                resp.status(),
                StatusCode::PRECONDITION_FAILED,
                "nonmatching If-Match with {range} should return 412"
            );
            assert!(
                !resp.headers().contains_key(header::CONTENT_RANGE),
                "conditional response with {range} should omit Content-Range"
            );
            assert!(
                body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                "conditional response with {range} should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn byte_range_units_are_case_insensitive() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"0123456789").unwrap();

        for range in ["Bytes=2-4", "BYTES=2-4", "bYtEs=2-4", "bytes=2-4"] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(
                response.status(),
                StatusCode::PARTIAL_CONTENT,
                "range {range} should produce the expected status"
            );
            assert_eq!(
                response.headers().get(header::CONTENT_RANGE).unwrap(),
                "bytes 2-4/10"
            );
            assert_eq!(
                body::to_bytes(response.into_body()).await.unwrap(),
                b"234"[..]
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn unknown_range_units_are_ignored() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"0123456789").unwrap();

        for range in ["items=2-4", "BYTESX=2-4", "items=first", "items=100-200"] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(
                response.status(),
                StatusCode::OK,
                "range {range} should produce the expected status"
            );
            assert!(!response.headers().contains_key(header::CONTENT_RANGE));
            assert_eq!(
                body::to_bytes(response.into_body()).await.unwrap(),
                b"0123456789"[..]
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_if_range_etag() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let etag = file.etag().unwrap();

        let req = TestRequest::default()
            .insert_header((header::RANGE, "bytes=0-9"))
            .insert_header((header::IF_RANGE, etag.to_string()))
            .to_http_request();

        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);

        // A weak ETag cannot satisfy If-Range even when its opaque value matches.
        let weak_etag = format!("W/{etag}");

        for validator in [
            weak_etag.as_str(),
            "\"stale\"",
            "W/\"stale\"",
            "not a validator",
        ] {
            let file = NamedFile::open("Cargo.toml").unwrap();
            let content = fs::read("Cargo.toml").unwrap();

            let req = TestRequest::default()
                .insert_header((header::RANGE, "bytes=0-9"))
                .insert_header((header::IF_RANGE, validator))
                .to_http_request();

            let resp = file.respond_to(&req);
            assert_eq!(resp.status(), StatusCode::OK, "If-Range: {validator}");
            assert!(!resp.headers().contains_key(header::CONTENT_RANGE));

            let body = body::to_bytes(resp.into_body()).await.unwrap();

            assert_eq!(
                body, content,
                "Response body and full file content should match",
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_if_range_date() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let content = fs::read("Cargo.toml").unwrap();
        let modified = file.last_modified().unwrap();

        let req = TestRequest::default()
            .insert_header((header::RANGE, "bytes=0-9"))
            .insert_header((header::IF_RANGE, modified))
            .to_http_request();

        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);

        let file = NamedFile::open("Cargo.toml").unwrap();
        let later = HttpDate::from(SystemTime::from(modified).add(Duration::from_secs(60)));
        let req = TestRequest::default()
            .insert_header((header::RANGE, "bytes=0-9"))
            .insert_header((header::IF_RANGE, later))
            .to_http_request();

        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key(header::CONTENT_RANGE));

        let body = body::to_bytes(resp.into_body()).await.unwrap();

        assert_eq!(
            body, content,
            "Response body and full file content should match",
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_empty_range_headers() {
        let srv = actix_test::start(|| App::new().service(Files::new("/", ".")));

        for range in ["", "bytes=", "bytes= , , "] {
            let response = srv
                .get("/tests/test.binary")
                .insert_header((header::RANGE, range))
                .send()
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
            let content_range = response.headers().get(header::CONTENT_RANGE).unwrap();
            assert_eq!(content_range.to_str().unwrap(), "bytes */100");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_large_numeral_and_excessive_ranges() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), b"0123456789").unwrap();

        for (range, content_range, expected_body) in [
            ("bytes=0-99999999999999999999", "bytes 0-9/10", "0123456789"),
            ("bytes=-99999999999999999999", "bytes 0-9/10", "0123456789"),
            ("bytes=99999999999999999999-,0-5", "bytes 0-5/10", "012345"),
        ] {
            let req = TestRequest::get()
                .insert_header((header::RANGE, range))
                .to_http_request();
            let response = NamedFile::open(file.path()).unwrap().into_response(&req);

            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(
                response.headers().get(header::CONTENT_RANGE).unwrap(),
                content_range,
                "{range}"
            );
            assert_eq!(
                body::to_bytes(response.into_body()).await.unwrap(),
                expected_body,
                "{range}"
            );
        }

        // > 200 ranges are ignored by ParseOptions::strict(), serving 200 OK.
        let many = format!("bytes={}", vec!["0-0"; 201].join(","));
        let req = TestRequest::get()
            .insert_header((header::RANGE, many))
            .to_http_request();
        let response = NamedFile::open(file.path()).unwrap().into_response(&req);
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(header::CONTENT_RANGE));
        assert_eq!(
            body::to_bytes(response.into_body()).await.unwrap(),
            b"0123456789".as_slice()
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_content_range_headers() {
        let srv = actix_test::start(|| App::new().service(Files::new("/", ".")));

        // Valid range header
        let response = srv
            .get("/tests/test.binary")
            .insert_header((header::RANGE, "bytes=10-20"))
            .send()
            .await
            .unwrap();
        let content_range = response.headers().get(header::CONTENT_RANGE).unwrap();
        assert_eq!(content_range.to_str().unwrap(), "bytes 10-20/100");

        // Invalid range header
        let response = srv
            .get("/tests/test.binary")
            .insert_header((header::RANGE, "bytes=10-5"))
            .send()
            .await
            .unwrap();
        let content_range = response.headers().get(header::CONTENT_RANGE).unwrap();
        assert_eq!(content_range.to_str().unwrap(), "bytes */100");
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_range_header_from_zero_to_end_returns_partial_content() {
        let srv = actix_test::start(|| App::new().service(Files::new("/", ".")));

        let response = srv
            .get("/tests/test.binary")
            .insert_header((header::RANGE, "bytes=0-"))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);

        let content_range = response.headers().get(header::CONTENT_RANGE).unwrap();
        assert_eq!(content_range.to_str().unwrap(), "bytes 0-99/100");

        let content_length = response.headers().get(header::CONTENT_LENGTH).unwrap();
        assert_eq!(content_length.to_str().unwrap(), "100");

        // Should be no transfer-encoding
        let transfer_encoding = response.headers().get(header::TRANSFER_ENCODING);
        assert!(transfer_encoding.is_none());
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_content_length_headers() {
        let srv = actix_test::start(|| App::new().service(Files::new("/", ".")));

        // Valid range header
        let response = srv
            .get("/tests/test.binary")
            .insert_header((header::RANGE, "bytes=10-20"))
            .send()
            .await
            .unwrap();
        let content_length = response.headers().get(header::CONTENT_LENGTH).unwrap();
        assert_eq!(content_length.to_str().unwrap(), "11");

        // Valid range header, starting from 0
        let response = srv
            .get("/tests/test.binary")
            .insert_header((header::RANGE, "bytes=0-20"))
            .send()
            .await
            .unwrap();
        let content_length = response.headers().get(header::CONTENT_LENGTH).unwrap();
        assert_eq!(content_length.to_str().unwrap(), "21");

        // Without range header
        let mut response = srv.get("/tests/test.binary").send().await.unwrap();
        let content_length = response.headers().get(header::CONTENT_LENGTH).unwrap();
        assert_eq!(content_length.to_str().unwrap(), "100");

        // Should be no transfer-encoding
        let transfer_encoding = response.headers().get(header::TRANSFER_ENCODING);
        assert!(transfer_encoding.is_none());

        // Check file contents
        let bytes = response.body().await.unwrap();
        let data = web::Bytes::from(fs::read("tests/test.binary").unwrap());
        assert_eq!(bytes, data);
    }

    #[tokio::test(flavor = "local")]
    async fn test_head_content_length_headers() {
        let srv = actix_test::start(|| App::new().service(Files::new("/", ".")));

        let response = srv.head("/tests/test.binary").send().await.unwrap();

        let content_length = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap();

        assert_eq!(content_length, "100");
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_with_spaces() {
        let srv =
            test::init_service(App::new().service(Files::new("/", ".").index_file("Cargo.toml")))
                .await;
        let request = TestRequest::get()
            .uri("/tests/test%20space.binary")
            .to_request();
        let response = test::call_service(&srv, request).await;
        assert_eq!(response.status(), StatusCode::OK);

        let bytes = test::read_body(response).await;
        let data = web::Bytes::from(fs::read("tests/test space.binary").unwrap());
        assert_eq!(bytes, data);
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test(flavor = "local")]
    async fn test_static_files_with_special_characters() {
        // Create the file we want to test against ad-hoc. We can't check it in as otherwise
        // Windows can't even checkout this repository.
        let filename = "test\n\x0B\x0C\rnewline.text";
        let dir = temp_dir([file(filename, "Look at my newlines")]);

        let srv = test::init_service(
            App::new().service(Files::new("/", dir.path()).index_file("Cargo.toml")),
        )
        .await;
        let request = TestRequest::get()
            .uri("/test%0A%0B%0C%0Dnewline.text")
            .to_request();
        let response = test::call_service(&srv, request).await;
        assert_eq!(response.status(), StatusCode::OK);

        let bytes = test::read_body(response).await;
        let data = web::Bytes::from(fs::read(dir.join(filename)).unwrap());
        assert_eq!(bytes, data);
    }

    #[tokio::test(flavor = "local")]
    async fn test_files_not_allowed() {
        let srv = test::init_service(App::new().service(Files::new("/", "."))).await;

        let req = TestRequest::default()
            .uri("/Cargo.toml")
            .method(Method::POST)
            .to_request();

        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let srv = test::init_service(App::new().service(Files::new("/", "."))).await;
        let req = TestRequest::default()
            .method(Method::PUT)
            .uri("/Cargo.toml")
            .to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    #[tokio::test(flavor = "local")]
    async fn test_files_guards() {
        let srv = test::init_service(
            App::new().service(Files::new("/", ".").method_guard(guard::Post())),
        )
        .await;

        let req = TestRequest::default()
            .uri("/Cargo.toml")
            .method(Method::POST)
            .to_request();

        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_content_encoding() {
        let srv = test::init_service(App::new().wrap(Compress::default()).service(
            web::resource("/").to(|| async {
                NamedFile::open("Cargo.toml")
                    .unwrap()
                    .set_content_encoding(header::ContentEncoding::Identity)
            }),
        ))
        .await;

        let request = TestRequest::get()
            .uri("/")
            .insert_header((header::ACCEPT_ENCODING, "gzip"))
            .to_request();
        let res = test::call_service(&srv, request).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers().contains_key(header::CONTENT_ENCODING));
        assert!(!test::read_body(res).await.is_empty());
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_content_encoding_gzip() {
        let srv = test::init_service(App::new().wrap(Compress::default()).service(
            web::resource("/").to(|| async {
                NamedFile::open("Cargo.toml")
                    .unwrap()
                    .set_content_encoding(header::ContentEncoding::Gzip)
            }),
        ))
        .await;

        let request = TestRequest::get()
            .uri("/")
            .insert_header((header::ACCEPT_ENCODING, "gzip"))
            .to_request();
        let res = test::call_service(&srv, request).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers()
                .get(header::CONTENT_ENCODING)
                .unwrap()
                .to_str()
                .unwrap(),
            "gzip"
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_allowed_method() {
        let req = TestRequest::default().method(Method::GET).to_http_request();
        let file = NamedFile::open("Cargo.toml").unwrap();
        let resp = file.respond_to(&req);
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files() {
        let srv =
            test::init_service(App::new().service(Files::new("/", ".").show_files_listing())).await;
        let req = TestRequest::with_uri("/missing").to_request();

        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let srv = test::init_service(App::new().service(Files::new("/", "."))).await;

        let req = TestRequest::default().to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let srv =
            test::init_service(App::new().service(Files::new("/", ".").show_files_listing())).await;
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );

        let bytes = test::read_body(resp).await;
        assert!(format!("{:?}", bytes).contains("/tests/test.png"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_to_slash_directory() {
        // should not redirect if no index and files listing is disabled
        let srv = test::init_service(
            App::new().service(Files::new("/", ".").redirect_to_slash_directory()),
        )
        .await;
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // should redirect if index present
        let srv = test::init_service(
            App::new().service(
                Files::new("/", ".")
                    .index_file("test.png")
                    .redirect_to_slash_directory(),
            ),
        )
        .await;
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);

        // should redirect if index present with permanent redirect
        let srv = test::init_service(
            App::new().service(
                Files::new("/", ".")
                    .index_file("test.png")
                    .redirect_to_slash_directory()
                    .with_permanent_redirect(),
            ),
        )
        .await;
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);

        let req = TestRequest::with_uri("//tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/tests/");

        // should redirect if files listing is enabled
        let srv = test::init_service(
            App::new().service(
                Files::new("/", ".")
                    .show_files_listing()
                    .redirect_to_slash_directory(),
            ),
        )
        .await;
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);

        // should not redirect if the path is wrong
        let req = TestRequest::with_uri("/not_existing").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_to_slash_directory_stays_same_origin() {
        let dir = temp_dir([
            dir("tests/nested"),
            #[cfg(unix)]
            dir(r"\tests"),
        ]);

        let srv = test::init_service(
            App::new().service(
                Files::new("/", dir.path())
                    .show_files_listing()
                    .redirect_to_slash_directory(),
            ),
        )
        .await;

        for (uri, expected) in [
            ("//tests", "/tests/"),
            ("//tests//nested", "/tests//nested/"),
            ("///tests?x=1", "/tests/?x=1"),
            #[cfg(unix)]
            (r"/\tests", "/%5Ctests/"),
        ] {
            let req = TestRequest::with_uri(uri).to_request();
            let resp = test::call_service(&srv, req).await;

            assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
            assert_eq!(resp.headers().get(header::LOCATION).unwrap(), expected);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_redirect_to_slash_directory_keeps_query() {
        let srv = test::init_service(
            App::new().service(
                Files::new("/", ".")
                    .show_files_listing()
                    .redirect_to_slash_directory(),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/tests?x=1&y=two").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            "/tests/?x=1&y=two"
        );

        // an empty query string is still a query string
        let req = TestRequest::with_uri("/tests?").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/tests/?");

        // no query, no `?`
        let req = TestRequest::with_uri("/tests").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/tests/");
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_bad_directory() {
        let service = Files::new("/", "./missing").new_service(()).await.unwrap();

        let req = TestRequest::with_uri("/").to_srv_request();
        let resp = test::call_service(&service, req).await;

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_bad_directory_does_not_serve_cwd_files() {
        let service = Files::new("/", "./missing").new_service(()).await.unwrap();

        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&service, req).await;

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    #[should_panic(
        expected = r#"Use "." only if you intend to serve the current working directory"#
    )]
    fn test_static_files_empty_root() {
        Files::new("/", "");
    }

    #[test]
    #[should_panic(expected = "Files::new received an empty path in `serve_from`")]
    fn test_static_files_empty_root_in_collection() {
        Files::new("/", [PathBuf::from("."), PathBuf::new()]);
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_path_miss_file_as_parent() {
        assert_static_files_path_miss("/Cargo.toml/child").await;
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_path_miss_name_too_long() {
        assert_static_files_path_miss(&format!("/{}", "a".repeat(4096))).await;
    }

    async fn assert_static_files_path_miss(uri: &str) {
        let service = Files::new("/", ".").new_service(()).await.unwrap();
        let req = TestRequest::with_uri(uri).to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let app = test::init_service(App::new().default_service(Files::new("/", "."))).await;
        let req = TestRequest::with_uri(uri).to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_accepts_borrowed_os_string_directory() {
        let dir = OsString::from(".");
        let service = Files::new("/", &dir).new_service(()).await.unwrap();

        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&service, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_empty_directories() {
        let service = Files::new("/", Vec::<PathBuf>::new())
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let service = Files::new("/", Vec::<PathBuf>::new())
            .default_handler(|req: ServiceRequest| async {
                Ok(req.into_response(HttpResponse::Ok().body("default content")))
            })
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            test::read_body(resp).await,
            Bytes::from_static(b"default content")
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories() {
        let first_dir = temp_dir([file("shared.txt", "first")]);
        let second_dir = temp_dir([
            file("shared.txt", "second"),
            file("fallback.txt", "fallback"),
        ]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/shared.txt").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"first"));

        let req = TestRequest::with_uri("/fallback.txt").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"fallback"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_file_as_parent_falls_back() {
        let first_dir = temp_dir([file("assets", "file")]);
        let second_dir = temp_dir([file("assets/fallback.txt", "fallback")]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/assets/fallback.txt").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"fallback"));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_long_symlink_target_falls_back() {
        let first_dir = temp_dir([symlink("asset", &"a".repeat(512))]);
        let second_dir = temp_dir([file("asset", "second")]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/asset").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, "second");
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_default_handler() {
        let first_dir = temp_dir([]);
        let second_dir = temp_dir([file("fallback.txt", "fallback")]);

        let service = Files::new("/", vec![first_dir.path(), second_dir.path()])
            .default_handler(|req: ServiceRequest| async {
                Ok(req.into_response(HttpResponse::Ok().body("default content")))
            })
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/fallback.txt").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"fallback"));

        let req = TestRequest::with_uri("/missing.txt").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            test::read_body(resp).await,
            Bytes::from_static(b"default content")
        );
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_index_file() {
        let first_dir = temp_dir([dir("nested")]);
        let second_dir = temp_dir([file("nested/index.html", "second index")]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .index_file("index.html")
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/nested/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            test::read_body(resp).await,
            Bytes::from_static(b"second index")
        );
    }

    #[tokio::test(flavor = "local")]
    async fn unselected_listing_does_not_block_other_roots() {
        let docs = dir("docs");
        // Permit index lookup but prevent listing this directory on Unix.
        #[cfg(unix)]
        let docs = docs.mode(0o111);

        let empty = temp_dir([docs]);
        let index = temp_dir([file("docs/index.html", "second index")]);
        let listing = temp_dir([file("docs/listed.txt", "first listing")]);

        for (roots, expected) in [
            ([empty.path(), index.path()], "second index"),
            ([listing.path(), empty.path()], "listed.txt"),
        ] {
            let svc = Files::new("/", roots)
                .index_file("index.html")
                .show_files_listing()
                .redirect_to_slash_directory()
                .new_service(())
                .await
                .unwrap();

            let req = TestRequest::with_uri("/docs/").to_srv_request();
            let resp = test::call_service(&svc, req).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let body = test::read_body(resp).await;
            assert!(str::from_utf8(&body).unwrap().contains(expected));
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_index_file_as_parent_falls_back() {
        let first_dir = temp_dir([file("nested/index.html", "file")]);
        let second_dir = temp_dir([file("nested/index.html/fallback.txt", "fallback")]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .index_file("index.html/fallback.txt")
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/nested/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, Bytes::from_static(b"fallback"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_index_file_error_falls_back_to_listing() {
        let dir = temp_dir([file("listed.txt", "listed")]);

        let service = Files::new("/", dir.path())
            .index_file("index.html\0")
            .show_files_listing()
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = test::read_body(resp).await;
        assert!(format!("{bytes:?}").contains("listed.txt"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_show_files_listing() {
        let first_dir = temp_dir([file("listed.txt", "listed")]);
        let second_dir = temp_dir([]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .show_files_listing()
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = test::read_body(resp).await;
        assert!(format!("{bytes:?}").contains("listed.txt"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_static_files_multiple_directories_redirect_precedence() {
        let first_dir = temp_dir([dir("item")]);
        let second_dir = temp_dir([file("item", "file")]);

        let service = Files::new("/", [first_dir.path(), second_dir.path()])
            .show_files_listing()
            .redirect_to_slash_directory()
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/item").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(resp.headers().get(header::LOCATION).unwrap(), "/item/");
    }

    #[tokio::test(flavor = "local")]
    async fn test_default_handler_file_missing() {
        let st = Files::new("/", ".")
            .default_handler(|req: ServiceRequest| async {
                Ok(req.into_response(HttpResponse::Ok().body("default content")))
            })
            .new_service(())
            .await
            .unwrap();

        let long_path = format!("/{}", "a".repeat(4096));
        for uri in ["/missing", "/Cargo.toml/child", &long_path] {
            let req = TestRequest::with_uri(uri).to_srv_request();
            let resp = test::call_service(&st, req).await;

            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = test::read_body(resp).await;
            assert_eq!(bytes, web::Bytes::from_static(b"default content"));
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_hidden_files_reject_cur_dir_segment() {
        let service = Files::new("/", Vec::<PathBuf>::new())
            .hidden_files_policy(HiddenFilesPolicy::AllowAll)
            .default_handler(Files::new("/", ".").hidden_files_policy(HiddenFilesPolicy::AllowAll))
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/./Cargo.toml").to_srv_request();
        let resp = test::call_service(&service, req).await;

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test(flavor = "local")]
    async fn test_serve_index_nested() {
        let service = Files::new(".", ".")
            .index_file("lib.rs")
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::default().uri("/src").to_srv_request();
        let resp = test::call_service(&service, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/x-rust"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"lib.rs\""
        );
    }

    #[tokio::test(flavor = "local")]
    async fn integration_serve_index() {
        let srv = test::init_service(
            App::new().service(Files::new("test", ".").index_file("Cargo.toml")),
        )
        .await;

        let req = TestRequest::get().uri("/test").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        let bytes = test::read_body(res).await;

        let data = Bytes::from(fs::read("Cargo.toml").unwrap());
        assert_eq!(bytes, data);

        let req = TestRequest::get().uri("/test/").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        let bytes = test::read_body(res).await;
        let data = Bytes::from(fs::read("Cargo.toml").unwrap());
        assert_eq!(bytes, data);

        // nonexistent index file
        let req = TestRequest::get().uri("/test/unknown").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let req = TestRequest::get().uri("/test/unknown/").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn index_file_directory_is_not_served_as_file() {
        let dir = temp_dir([file("subdir/hello.txt", "hello")]);

        let srv = test::init_service(
            App::new().service(Files::new("/", dir.path()).index_file("subdir")),
        )
        .await;
        let req = TestRequest::with_uri("/").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let srv = test::init_service(
            App::new().service(
                Files::new("/", dir.path())
                    .index_file("subdir")
                    .show_files_listing(),
            ),
        )
        .await;
        let req = TestRequest::with_uri("/").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = test::read_body(resp).await;
        assert!(str::from_utf8(&body).unwrap().contains("subdir/"));

        // Multi-root fallback continues to the next root when index_file is a directory.
        let fallback = temp_dir([file("subdir", "from root2")]);

        let srv = test::init_service(
            App::new().service(Files::new("/", [dir.path(), fallback.path()]).index_file("subdir")),
        )
        .await;
        let req = TestRequest::with_uri("/").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, "from root2");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn fifo_does_not_block_files_service() {
        let root1 = temp_dir([symlink("zero", "/dev/null"), fifo("my_pipe")]);

        let srv = test::init_service(
            App::new().service(Files::new("/", root1.path()).follow_symlinks(true)),
        )
        .await;
        let req = TestRequest::with_uri("/my_pipe").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Symlink to a non-regular special file returns 404 without hitting InvalidInput.
        let req = TestRequest::with_uri("/zero").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // FIFO configured as index_file also returns 404 (or falls back to listing when enabled).
        let srv = test::init_service(
            App::new().service(Files::new("/", root1.path()).index_file("my_pipe")),
        )
        .await;
        let req = TestRequest::with_uri("/").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // Multi-root lookup skips the FIFO in root1 and serves the regular file from root2.
        let root2 = temp_dir([file("my_pipe", "from root2")]);
        let srv =
            test::init_service(App::new().service(Files::new("/", [root1.path(), root2.path()])))
                .await;
        let req = TestRequest::with_uri("/my_pipe").to_request();
        let resp = test::call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, "from root2");
    }

    #[tokio::test(flavor = "local")]
    async fn integration_percent_encoded() {
        let srv = test::init_service(
            App::new().service(Files::new("test", ".").index_file("Cargo.toml")),
        )
        .await;

        let req = TestRequest::get().uri("/test/%43argo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        // `%2F` == `/`
        let req = TestRequest::get().uri("/test%2Ftest.binary").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let req = TestRequest::get().uri("/test/Cargo.toml%00").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_percent_encoding_2() {
        let filename = match cfg!(unix) {
            true => "ض:?#[]{}<>()@!$&'`|*+,;= %20\n.test",
            false => "ض#[]{}()@!$&'`+,;= %20.test",
        };
        let filename_encoded = filename
            .as_bytes()
            .iter()
            .fold(String::new(), |mut buf, c| {
                write!(&mut buf, "%{:02X}", c).unwrap();
                buf
            });
        let dir = temp_dir([file(filename, "")]);

        let srv = test::init_service(App::new().service(Files::new("/", dir.path()))).await;

        let req = TestRequest::get()
            .uri(&format!("/{}", filename_encoded))
            .to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "local")]
    async fn test_serve_named_file() {
        let factory = NamedFile::open("Cargo.toml").unwrap();
        let srv = test::init_service(App::new().service(factory)).await;

        let req = TestRequest::get().uri("/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        let bytes = test::read_body(res).await;
        let data = Bytes::from(fs::read("Cargo.toml").unwrap());
        assert_eq!(bytes, data);

        let req = TestRequest::get().uri("/test/unknown").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_serve_named_file_prefix() {
        let factory = NamedFile::open("Cargo.toml").unwrap();
        let srv =
            test::init_service(App::new().service(web::scope("/test").service(factory))).await;

        let req = TestRequest::get().uri("/test/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        let bytes = test::read_body(res).await;
        let data = Bytes::from(fs::read("Cargo.toml").unwrap());
        assert_eq!(bytes, data);

        let req = TestRequest::get().uri("/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_named_file_default_service() {
        let factory = NamedFile::open("Cargo.toml").unwrap();
        let srv = test::init_service(App::new().default_service(factory)).await;

        for route in ["/foobar", "/baz", "/"].iter() {
            let req = TestRequest::get().uri(route).to_request();
            let res = test::call_service(&srv, req).await;
            assert_eq!(res.status(), StatusCode::OK);

            let bytes = test::read_body(res).await;
            let data = Bytes::from(fs::read("Cargo.toml").unwrap());
            assert_eq!(bytes, data);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_default_handler_named_file() {
        let factory = NamedFile::open("Cargo.toml").unwrap();
        let st = Files::new("/", ".")
            .default_handler(factory)
            .new_service(())
            .await
            .unwrap();
        let req = TestRequest::with_uri("/missing").to_srv_request();
        let resp = test::call_service(&st, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = test::read_body(resp).await;
        let data = Bytes::from(fs::read("Cargo.toml").unwrap());
        assert_eq!(bytes, data);
    }

    #[allow(deprecated)]
    #[tokio::test(flavor = "local")]
    async fn test_named_file_service_preserves_state_methods_and_route() {
        let file = NamedFile::open("./Cargo.toml")
            .unwrap()
            .set_content_type(mime::TEXT_PLAIN)
            .disable_content_disposition()
            .set_content_encoding(header::ContentEncoding::Identity)
            .use_etag(false);

        let custom_status = NamedFile::open("Cargo.toml")
            .unwrap()
            .set_status_code(StatusCode::CREATED);

        let srv = test::init_service(
            App::new()
                .service(file)
                .service(web::scope("/api").service(NamedFile::open("Cargo.toml").unwrap()))
                .service(web::scope("/created").service(custom_status)),
        )
        .await;

        // Leading `./` is normalized so `/Cargo.toml` matches directly with preserved builder state.
        let req = TestRequest::get().uri("/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; charset=utf-8"
        );
        assert!(!res.headers().contains_key(header::CONTENT_DISPOSITION));
        assert!(!res.headers().contains_key(header::ETAG));
        assert_eq!(
            res.headers().get(header::CONTENT_ENCODING).unwrap(),
            "identity"
        );

        // Preserves custom status code on service.
        let req = TestRequest::get().uri("/created/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::CREATED);

        // Trailing extra segments do not match.
        let req = TestRequest::get().uri("/Cargo.toml/extra").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        // Scoped registration mounts under `/api/Cargo.toml`.
        let req = TestRequest::get().uri("/api/Cargo.toml").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);

        // Unsafe methods return 405 with Allow: GET, HEAD.
        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            let req = TestRequest::default()
                .method(method)
                .uri("/Cargo.toml")
                .to_request();
            let res = test::call_service(&srv, req).await;
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(res.headers().get(header::ALLOW).unwrap(), "GET, HEAD");
        }

        // Custom handle from NamedFile::from_file works as a service.
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"virtual content").unwrap();
        let custom = NamedFile::from_file(tmp.reopen().unwrap(), "virtual.txt")
            .unwrap()
            .set_content_type(mime::TEXT_PLAIN);
        let srv = test::init_service(App::new().service(custom)).await;
        let req = TestRequest::get().uri("/virtual.txt").to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(test::read_body(res).await, "virtual content");
    }

    #[tokio::test(flavor = "local")]
    async fn test_symlinks() {
        let srv = test::init_service(App::new().service(Files::new("test", "."))).await;

        let req = TestRequest::get()
            .uri("/test/tests/symlink-test.png")
            .to_request();
        let res = test::call_service(&srv, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(header::CONTENT_DISPOSITION).unwrap(),
            "inline; filename=\"symlink-test.png\""
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn symlink_to_hidden_target_outside_root() {
        let temp = tempfile::Builder::new()
            .prefix("actix-files-")
            .tempdir()
            .unwrap();
        let root = temp.path().join("www");
        let hidden = temp.path().join(".hidden");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&hidden).unwrap();
        let target = hidden.join("secret.txt");
        fs::write(&target, "secret").unwrap();
        std::os::unix::fs::symlink(&target, root.join("link.txt")).unwrap();

        for (files, expected) in [
            (Files::new("/", &root), StatusCode::NOT_FOUND),
            (
                Files::new("/", &root).hidden_files_policy(HiddenFilesPolicy::AllowAll),
                StatusCode::OK,
            ),
        ] {
            let app = test::init_service(App::new().service(files)).await;
            let req = TestRequest::with_uri("/link.txt").to_request();
            assert_eq!(test::call_service(&app, req).await.status(), expected);
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn disabled_symlinks() {
        let dir = temp_dir([
            file("real.txt", "first"),
            symlink("link.txt", "real.txt"),
            symlink("shared.txt", "real.txt"),
            symlink("compressed.txt.gz", "real.txt"),
            symlink("dir/index.html", "../real.txt"),
            symlink("alias", "."),
        ]);
        let fallback = temp_dir([file("shared.txt", "second")]);

        let files = Files::new("/", [dir.path(), fallback.path()])
            .follow_symlinks(false)
            .index_file("index.html")
            .try_compressed();
        let srv = test::init_service(App::new().service(files.clone())).await;

        for uri in ["/link.txt", "/dir/", "/alias/real.txt", "/compressed.txt"] {
            let req = TestRequest::with_uri(uri)
                .insert_header((header::ACCEPT_ENCODING, "gzip"))
                .to_request();
            let res = test::call_service(&srv, req).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        for (uri, body) in [("/real.txt", "first"), ("/shared.txt", "second")] {
            let req = TestRequest::with_uri(uri).to_request();
            assert_eq!(test::call_and_read_body(&srv, req).await, body);
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_index_with_show_files_listing() {
        let service = Files::new(".", ".")
            .index_file("lib.rs")
            .show_files_listing()
            .new_service(())
            .await
            .unwrap();

        // Serve the index if exists
        let req = TestRequest::default().uri("/src").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/x-rust"
        );

        // Show files listing, otherwise.
        let req = TestRequest::default().uri("/tests").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        let bytes = test::read_body(resp).await;
        assert!(format!("{:?}", bytes).contains("/tests/test.png"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_directory_listing_href_escaping() {
        let cases = [
            ("safe.txt", "/safe.txt"),
            #[cfg(unix)]
            (
                "x\"><img src=x onerror=alert(1)>.txt",
                "/x%22%3E%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E.txt",
            ),
            #[cfg(unix)]
            ("query?.txt", "/query%3F.txt"),
            ("`&# %+ .txt", "/%60%26%23%20%25%2B%20.txt"),
            ("AZaz09-._~.txt", "/AZaz09-._~.txt"),
        ];

        let dir = temp_dir(cases.map(|(name, _)| file(name, "file contents")));

        let service = Files::new("/", dir.path())
            .show_files_listing()
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = test::read_body(resp).await;
        let body = str::from_utf8(&body).unwrap();
        assert_eq!(body.matches("<a ").count(), cases.len());
        assert_eq!(body.matches("</a>").count(), cases.len());

        for anchor in body.split("<a href=\"").skip(1) {
            let href = anchor.split('"').next().unwrap();
            assert!(!href.contains('<'));
            assert!(
                href.ends_with(".txt"),
                "href does not contain the whole file name: {href}"
            );
        }

        for (name, href) in cases {
            let text = v_htmlescape::escape_fmt(name);
            assert!(body.contains(&format!("<a href=\"{href}\">{text}</a>")));
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_directory_listing_nested_href() {
        let dir = temp_dir([
            file("nested/file #1.txt", "file contents"),
            dir("nested/folder & more"),
        ]);

        let service = Files::new("/", dir.path())
            .show_files_listing()
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/nested/").to_srv_request();
        let resp = test::call_service(&service, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let body = test::read_body(resp).await;
        let body = str::from_utf8(&body).unwrap();
        assert!(body.contains("<a href=\"/nested/file%20%231.txt\">file #1.txt</a>"));
        assert!(body.contains("<a href=\"/nested/folder%20%26%20more\">folder &amp; more/</a>"));
    }

    #[tokio::test(flavor = "local")]
    async fn test_directory_listing_encoded_parent() {
        let dir = temp_dir([]);

        let service = test::init_service(
            App::new().service(Files::new("/", dir.path()).show_files_listing()),
        )
        .await;

        for (name, path, display) in [
            ("mydir", "/mydir/", "mydir"),
            ("my dir", "/my%20dir/", "my dir"),
            ("猫", "/%E7%8C%AB/", "猫"),
            ("100%", "/100%25/", "100%"),
            ("a&b", "/a%26b/", "a&amp;b"),
            ("%20", "/%2520/", "%20"),
        ] {
            dir.write(format!("{name}/file.txt"), "hello");

            let req = TestRequest::with_uri(path).to_request();
            let resp = test::call_service(&service, req).await;
            assert_eq!(resp.status(), StatusCode::OK);

            let body = test::read_body(resp).await;
            let body = str::from_utf8(&body).unwrap();
            assert!(
                body.contains(&format!("<title>Index of /{display}/</title>")),
                "{body}"
            );
            assert!(
                body.contains(&format!("<h1>Index of /{display}/</h1>")),
                "{body}"
            );

            let (_, anchor) = body.split_once("<a href=\"").unwrap();
            let (href, _) = anchor.split_once('"').unwrap();

            let req = TestRequest::with_uri(href).to_request();
            let resp = test::call_service(&service, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "GET {href}");
            assert_eq!(href, format!("{path}file.txt"));
            assert_eq!(test::read_body(resp).await, "hello");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_directory_listing_stays_same_origin() {
        let dir = temp_dir([
            file("file.txt", "root"),
            file("subdir/file.txt", "sub"),
            file("subdir/nested/file.txt", "nested"),
            #[cfg(unix)]
            file(r"\subdir/file.txt", "backslash"),
        ]);

        let srv = test::init_service(
            App::new().service(Files::new("/", dir.path()).show_files_listing()),
        )
        .await;

        let cases = [
            ("//", "/file.txt", "root"),
            ("//subdir/", "/subdir/file.txt", "sub"),
            ("///subdir//nested/", "/subdir//nested/file.txt", "nested"),
            #[cfg(unix)]
            (r"/\subdir/", "/%5Csubdir/file.txt", "backslash"),
            #[cfg(unix)]
            (r"//\subdir/", "/%5Csubdir/file.txt", "backslash"),
        ];

        for (uri, expected_href, expected_body) in cases {
            let req = TestRequest::with_uri(uri).to_request();
            let resp = test::call_service(&srv, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");

            let body = test::read_body(resp).await;
            let body = str::from_utf8(&body).unwrap();
            assert!(!body.contains("href=\"//"), "{body}");
            assert!(!body.contains("href=\"/\\"), "{body}");
            assert!(
                body.contains(&format!("<a href=\"{expected_href}\">")),
                "{uri}: {body}"
            );

            let req = TestRequest::with_uri(expected_href).to_request();
            let resp = test::call_service(&srv, req).await;
            assert_eq!(resp.status(), StatusCode::OK, "GET {expected_href}");
            assert_eq!(test::read_body(resp).await, expected_body);
        }
    }

    #[test]
    fn directory_public_api() {
        let dir = Directory {
            base: "root".into(),
            path: "root/sub".into(),
        };
        let dir = Directory {
            path: "root/other".into(),
            ..dir
        };
        let Directory { base, path } = dir;

        assert_eq!(base, Path::new("root"));
        assert_eq!(path, Path::new("root/other"));
    }

    /// Paths are relative to the serving root, for both requests and listing entries.
    fn listing_filter(path: &Path, head: &RequestHead) -> bool {
        let allow = head.headers.contains_key("x-allow");

        // Listing requests for the root and `sub` pass; the `denied` directory does not.
        path.as_os_str().is_empty()
            || path == Path::new("sub")
            // Dot-files are let through so the listing's own hidden-file rule is exercised.
            || path == Path::new(".hidden")
            || path == Path::new("sub/.hidden")
            || (allow && (path == Path::new("allowed.txt") || path == Path::new("sub/allowed.txt")))
    }

    #[actix_web::test]
    async fn default_listing_applies_path_filter() {
        let dir = temp_dir([
            file("allowed.txt", "contents"),
            file("blocked.txt", "contents"),
            file(".hidden", "contents"),
            file("sub/allowed.txt", "contents"),
            file("sub/blocked.txt", "contents"),
            file("sub/.hidden", "contents"),
            // Rejected by the filter. The listing does not recurse into this directory.
            dir("denied"),
        ]);

        for (filter_first, fallback) in [(false, false), (false, true), (true, false), (true, true)]
        {
            // Builder order must not matter.
            let files = if filter_first {
                Files::new("/static", dir.path())
                    .path_filter(listing_filter)
                    .show_files_listing()
            } else {
                Files::new("/static", dir.path())
                    .show_files_listing()
                    .path_filter(listing_filter)
            };
            // A missing index file falls back to the listing, which must still be filtered.
            let files = if fallback {
                files.index_file("missing.html")
            } else {
                files
            };
            let app = test::init_service(App::new().service(files)).await;

            for (uri, is_root) in [("/static/", true), ("/static/sub/", false)] {
                for allow in [false, true] {
                    let mut req = TestRequest::with_uri(uri);
                    if allow {
                        req = req.insert_header(("x-allow", "yes"));
                    }
                    let res = test::call_service(&app, req.to_request()).await;
                    assert_eq!(res.status(), StatusCode::OK);
                    let body = String::from_utf8(test::read_body(res).await.to_vec()).unwrap();

                    assert_eq!(
                        body.contains("allowed.txt"),
                        allow,
                        "{uri} allow={allow}: {body}"
                    );
                    assert!(!body.contains("blocked.txt"), "{uri}: {body}");
                    assert!(!body.contains(".hidden"), "{uri}: {body}");
                    if is_root {
                        assert!(body.contains("sub/"), "{body}");
                        assert!(!body.contains("denied"), "{body}");
                    }
                }
            }
        }
    }

    #[actix_web::test]
    async fn custom_renderer_keeps_two_argument_callback() {
        let dir = temp_dir([file("blocked.txt", "contents")]);

        let app = test::init_service(
            App::new().service(
                Files::new("/static", dir.path())
                    .show_files_listing()
                    // Custom renderers stay responsible for their own listing contents.
                    .path_filter(|path, _| path.as_os_str().is_empty())
                    .files_listing_renderer(|_dir, req| {
                        Ok(ServiceResponse::new(
                            req.clone(),
                            HttpResponse::Ok().body("custom"),
                        ))
                    }),
            ),
        )
        .await;

        let req = TestRequest::with_uri("/static/").to_request();
        let res = test::call_service(&app, req).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(test::read_body(res).await, "custom");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "local")]
    async fn listing_filter_receives_non_utf8_paths() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

        let dir = temp_dir([]);
        let allowed = OsStr::from_bytes(b"allowed-\xff");
        let blocked = OsStr::from_bytes(b"blocked-\xfe");

        dir.write(allowed, "");
        dir.write(blocked, "");

        let files = Files::new("/", dir.path())
            .path_filter(move |path, _| path.as_os_str().is_empty() || path == Path::new(allowed))
            .show_files_listing();

        let app = test::init_service(App::new().service(files)).await;
        let req = TestRequest::with_uri("/").to_request();
        let body = test::call_and_read_body(&app, req).await;
        let html = std::str::from_utf8(&body).unwrap();

        assert!(html.contains("allowed-"));
        assert!(!html.contains("blocked-"));
    }

    #[tokio::test(flavor = "local")]
    async fn index_file_applies_path_filter() {
        let dir = temp_dir([file("index.html", "home"), file("docs/index.html", "index")]);

        let files = Files::new("/", dir.path())
            .index_file("index.html")
            .path_filter(|path, _| path != Path::new("docs/index.html"));
        let app = test::init_service(App::new().service(files)).await;

        let res = test::call_service(&app, TestRequest::with_uri("/").to_request()).await;
        assert_eq!(test::read_body(res).await, "home");

        for uri in ["/docs/index.html", "/docs/"] {
            let res = test::call_service(&app, TestRequest::with_uri(uri).to_request()).await;
            let status = res.status();
            let body = test::read_body(res).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body:?}");
        }
    }

    #[tokio::test(flavor = "local")]
    async fn test_path_filter() {
        // prevent searching subdirectories
        let st = Files::new("/", ".")
            .path_filter(|path, _| path.components().count() == 1)
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&st, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let req = TestRequest::with_uri("/src/lib.rs").to_srv_request();
        let resp = test::call_service(&st, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn permission_denied_matches_missing_paths() {
        let dir = temp_dir([
            file("secret.txt", "top secret").mode(0o000),
            dir("locked").mode(0o000),
        ]);

        // Privileged processes may still be able to read these entries.
        if fs::File::open(dir.join("secret.txt")).is_ok()
            || fs::read_dir(dir.join("locked")).is_ok()
        {
            return;
        }

        let files = Files::new("/", dir.path()).show_files_listing();
        let standalone = files.clone().new_service(()).await.unwrap();
        let app =
            test::init_service(App::new().service(files).default_service(web::to(|| async {
                HttpResponse::Ok().body("spa fallback")
            })))
            .await;

        for uri in ["/missing", "/secret.txt", "/locked/", "/locked/child"] {
            let resp =
                test::call_service(&standalone, TestRequest::with_uri(uri).to_srv_request()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(test::read_body(resp).await.is_empty());

            let resp = test::call_service(&app, TestRequest::with_uri(uri).to_request()).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(test::read_body(resp).await, "spa fallback");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn unreadable_index_does_not_redirect_or_list() {
        let dir = temp_dir([file("docs/index.html", "secret").mode(0o000)]);

        if fs::File::open(dir.join("docs/index.html")).is_ok() {
            return;
        }

        let svc = Files::new("/", dir.path())
            .index_file("index.html")
            .show_files_listing()
            .redirect_to_slash_directory()
            .new_service(())
            .await
            .unwrap();

        for uri in ["/docs", "/docs/"] {
            let resp = test::call_service(&svc, TestRequest::with_uri(uri).to_srv_request()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(test::read_body(resp).await.is_empty());
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn unreadable_directory_does_not_redirect() {
        let dir = temp_dir([dir("locked").mode(0o000)]);

        if fs::read_dir(dir.join("locked")).is_ok() {
            return;
        }

        let files = || Files::new("/", dir.path()).redirect_to_slash_directory();
        for files in [
            files().show_files_listing(),
            files().index_file("index.html"),
            files().index_file("index.html").show_files_listing(),
        ] {
            let standalone = files.clone().new_service(()).await.unwrap();
            let app =
                test::init_service(App::new().service(files).default_service(web::to(|| async {
                    HttpResponse::Ok().body("spa fallback")
                })))
                .await;

            for method in [Method::GET, Method::HEAD] {
                let request = |uri| TestRequest::with_uri(uri).method(method.clone());

                for uri in ["/missing", "/locked"] {
                    let resp = test::call_service(&standalone, request(uri).to_srv_request()).await;
                    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{method} {uri}");
                    assert!(test::read_body(resp).await.is_empty());

                    let resp = test::call_service(&app, request(uri).to_request()).await;
                    assert_eq!(resp.status(), StatusCode::OK, "{method} {uri}");
                    assert_eq!(test::read_body(resp).await, "spa fallback");
                }
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "local")]
    async fn test_server_errors_do_not_collapse_or_leak_os_message() {
        let dir = temp_dir([symlink("a", "b"), symlink("b", "a")]);

        let app = test::init_service(
            App::new()
                .service(Files::new("/", dir.path()).follow_symlinks(true))
                .default_service(web::to(|| async {
                    HttpResponse::Ok().body("spa fallback")
                })),
        )
        .await;

        let resp = test::call_service(&app, TestRequest::with_uri("/a").to_request()).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(test::read_body(resp).await.is_empty());

        let svc = Files::new("/", dir.path())
            .follow_symlinks(true)
            .new_service(())
            .await
            .unwrap();
        let resp = test::call_service(&svc, TestRequest::with_uri("/a").to_srv_request()).await;
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(test::read_body(resp).await.is_empty());
    }

    #[tokio::test(flavor = "local")]
    async fn test_is_directory_calls_default_handler() {
        let dir = temp_dir([dir("subdir")]);

        let svc = Files::new("/", dir.path())
            .default_handler(|req: ServiceRequest| async {
                Ok(req.into_response(HttpResponse::Ok().body("default content")))
            })
            .new_service(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/subdir/").to_srv_request();
        let resp = test::call_service(&svc, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(test::read_body(resp).await, "default content");

        // Without a default handler, standalone Files still returns FilesError::IsDirectory (404).
        let svc = Files::new("/", dir.path()).new_service(()).await.unwrap();
        let req = TestRequest::with_uri("/subdir/").to_srv_request();
        let resp = test::call_service(&svc, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "local")]
    async fn test_default_handler_filter() {
        let st = Files::new("/", ".")
            .default_handler(|req: ServiceRequest| async {
                Ok(req.into_response(HttpResponse::Ok().body("default content")))
            })
            .path_filter(|path, _| path.extension() == Some("png".as_ref()))
            .new_service(())
            .await
            .unwrap();
        let req = TestRequest::with_uri("/Cargo.toml").to_srv_request();
        let resp = test::call_service(&st, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = test::read_body(resp).await;
        assert_eq!(bytes, web::Bytes::from_static(b"default content"));
    }

    #[tokio::test(flavor = "local")]
    async fn error_responses_omit_representation_metadata() {
        let len = fs::metadata("Cargo.toml").unwrap().len();
        let expected_unsatisfiable = format!("bytes */{len}");
        let file = NamedFile::open("Cargo.toml").unwrap();
        let expected_etag = file.etag().unwrap().to_string();
        let expected_last_modified = file.last_modified().unwrap().to_string();

        let cases = [
            (
                header::IF_MATCH,
                header::HeaderValue::from_static("\"stale\""),
                StatusCode::PRECONDITION_FAILED,
                None,
                true,
            ),
            (
                header::RANGE,
                header::HeaderValue::from_static("bytes=999999-"),
                StatusCode::RANGE_NOT_SATISFIABLE,
                Some(expected_unsatisfiable.as_str()),
                true,
            ),
            (
                header::RANGE,
                header::HeaderValue::from_bytes(b"bytes=0-\xff").unwrap(),
                StatusCode::BAD_REQUEST,
                None,
                false,
            ),
        ];

        let forbidden = [
            header::CONTENT_TYPE,
            header::CONTENT_DISPOSITION,
            header::CONTENT_ENCODING,
            header::ACCEPT_RANGES,
        ];

        for (req_header, req_value, expected_status, expected_content_range, expect_validators) in
            cases
        {
            let req = TestRequest::get()
                .insert_header((req_header, req_value))
                .to_http_request();
            let resp = NamedFile::open("Cargo.toml")
                .unwrap()
                .set_content_encoding(header::ContentEncoding::Gzip)
                .into_response(&req);

            assert_eq!(resp.status(), expected_status);
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_RANGE)
                    .map(|val| val.to_str().unwrap()),
                expected_content_range,
                "unexpected Content-Range on {expected_status}"
            );
            if expect_validators {
                assert_eq!(
                    resp.headers()
                        .get(header::ETAG)
                        .map(|val| val.to_str().unwrap()),
                    Some(expected_etag.as_str()),
                    "{expected_status} should include ETag"
                );
                assert_eq!(
                    resp.headers()
                        .get(header::LAST_MODIFIED)
                        .map(|val| val.to_str().unwrap()),
                    Some(expected_last_modified.as_str()),
                    "{expected_status} should include Last-Modified"
                );
            } else {
                assert!(
                    !resp.headers().contains_key(header::ETAG),
                    "{expected_status} should omit ETag"
                );
                assert!(
                    !resp.headers().contains_key(header::LAST_MODIFIED),
                    "{expected_status} should omit Last-Modified"
                );
            }
            for name in &forbidden {
                assert!(
                    !resp.headers().contains_key(name),
                    "{expected_status} should omit {name}"
                );
            }
            assert!(
                body::to_bytes(resp.into_body()).await.unwrap().is_empty(),
                "{expected_status} should have an empty body"
            );
        }
    }

    #[tokio::test(flavor = "local")]
    async fn not_modified_omits_representation_metadata() {
        let file = NamedFile::open("Cargo.toml").unwrap();
        let etag = file.etag().unwrap().to_string();
        let last_modified = file.last_modified().unwrap();

        let forbidden_base = [
            header::CONTENT_TYPE,
            header::CONTENT_DISPOSITION,
            header::CONTENT_ENCODING,
            header::ACCEPT_RANGES,
        ];

        // With ETag enabled: keep ETag, omit Last-Modified and body metadata.
        let req = TestRequest::get()
            .insert_header((header::IF_NONE_MATCH, etag))
            .to_http_request();
        let resp = NamedFile::open("Cargo.toml")
            .unwrap()
            .set_content_encoding(header::ContentEncoding::Gzip)
            .into_response(&req);

        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert!(resp.headers().contains_key(header::ETAG));
        assert!(!resp.headers().contains_key(header::LAST_MODIFIED));
        for name in &forbidden_base {
            assert!(!resp.headers().contains_key(name), "304 should omit {name}");
        }
        assert!(body::to_bytes(resp.into_body()).await.unwrap().is_empty());

        // With ETag disabled: fall back to Last-Modified, still omit body metadata.
        let req = TestRequest::get()
            .insert_header((header::IF_MODIFIED_SINCE, last_modified))
            .to_http_request();
        let resp = NamedFile::open("Cargo.toml")
            .unwrap()
            .use_etag(false)
            .set_content_encoding(header::ContentEncoding::Gzip)
            .into_response(&req);

        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert!(!resp.headers().contains_key(header::ETAG));
        assert!(resp.headers().contains_key(header::LAST_MODIFIED));
        for name in &forbidden_base {
            assert!(!resp.headers().contains_key(name), "304 should omit {name}");
        }
        assert!(body::to_bytes(resp.into_body()).await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "local")]
    async fn success_responses_keep_representation_metadata() {
        let required = [
            header::CONTENT_TYPE,
            header::CONTENT_DISPOSITION,
            header::CONTENT_ENCODING,
            header::ETAG,
            header::LAST_MODIFIED,
            header::ACCEPT_RANGES,
        ];

        for (range, expected_status) in [
            (None, StatusCode::OK),
            (Some("bytes=0-9"), StatusCode::PARTIAL_CONTENT),
        ] {
            let mut req = TestRequest::get();
            if let Some(range) = range {
                req = req.insert_header((header::RANGE, range));
            }
            let resp = NamedFile::open("Cargo.toml")
                .unwrap()
                .set_content_encoding(header::ContentEncoding::Gzip)
                .into_response(&req.to_http_request());

            assert_eq!(resp.status(), expected_status);
            for name in &required {
                assert!(
                    resp.headers().contains_key(name),
                    "{expected_status} should include {name}"
                );
            }
            if expected_status == StatusCode::PARTIAL_CONTENT {
                assert!(resp.headers().contains_key(header::CONTENT_RANGE));
            }
        }
    }
}
