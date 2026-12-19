use actix_web::{web, App, Responder};

use actix_multipart::form::{tempfile::TempFile, text::Text, MultipartCollect, MultipartForm};

#[derive(MultipartForm)]
struct Form {
    #[multipart(limit = "2 KiB")]
    description: Text<String>,

    #[cfg_attr(target_pointer_width = "32", multipart(limit = "4294967295"))]
    #[cfg_attr(target_pointer_width = "64", multipart(limit = "4 GiB"))]
    files: Vec<TempFile>,
}

async fn handler(_form: MultipartForm<Form>) -> impl Responder {
    "Hello World!"
}

#[actix_web::main]
async fn main() {
    #[cfg(target_pointer_width = "32")]
    assert_eq!(Form::limit("files"), Some(usize::MAX));

    #[cfg(target_pointer_width = "64")]
    assert_eq!(Form::limit("files"), Some(4_294_967_296));

    App::new().default_service(web::to(handler));
}
