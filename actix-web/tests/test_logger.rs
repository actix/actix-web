use std::sync::Mutex;

use actix_web::{
    error, http::StatusCode, middleware::Logger, test, web, App, HttpRequest, HttpResponse,
};
use log::{Level, LevelFilter, Log, Metadata, Record};

struct ErrorLogs(Mutex<Vec<Level>>);

impl Log for ErrorLogs {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target() == "actix_web::middleware::logger"
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata())
            && record.args().to_string().starts_with("Error in response: ")
        {
            self.0.lock().unwrap().push(record.level());
        }
    }

    fn flush(&self) {}
}

#[tokio::test(flavor = "local")]
async fn custom_error_resp_level() {
    // Keep the process-wide logger in a separate test binary.
    static LOGS: ErrorLogs = ErrorLogs(Mutex::new(Vec::new()));

    log::set_logger(&LOGS).unwrap();
    log::set_max_level(LevelFilter::Trace);

    let logger = Logger::default().custom_error_resp_level(|status| match status {
        StatusCode::BAD_REQUEST => Level::Warn,
        StatusCode::INTERNAL_SERVER_ERROR => Level::Error,
        _ => panic!("unexpected response error: {status}"),
    });

    let handler = |req: HttpRequest| async move {
        match req.path() {
            "/bad-request" => Err(error::ErrorBadRequest("invalid input")),
            "/server-error" => Err(error::ErrorInternalServerError("boom")),
            _ => Ok(HttpResponse::Ok().finish()),
        }
    };

    let app = test::init_service(App::new().wrap(logger).default_service(web::to(handler))).await;

    for path in ["/", "/bad-request", "/server-error"] {
        test::call_service(&app, test::TestRequest::get().uri(path).to_request()).await;
    }

    assert_eq!(*LOGS.0.lock().unwrap(), [Level::Warn, Level::Error]);
}
