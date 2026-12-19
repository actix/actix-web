#![deny(warnings)]

use actix_web::{web, App};
use actix_web_codegen::{get, route, routes};

#[get("/plain")]
async fn plain() -> &'static str {
    "ok"
}

// Applications can already implement traits on the generated service.
impl Default for plain {
    fn default() -> Self {
        Self
    }
}

#[get("/borrowed")]
async fn borrowed<'a>(value: web::Data<&'a str>) -> String {
    value.get_ref().to_string()
}

mod api {
    use super::*;

    #[routes]
    #[get("/one")]
    #[post("/two")]
    pub async fn show<'a, T, U: Into<T::Item>, const FLAG: bool>(_: web::Data<&'a T>) -> String
    where
        T: Iterator,
    {
        FLAG.to_string()
    }
}

#[route("/const", method = "GET")]
async fn flag<const B: bool>() -> String {
    B.to_string()
}

fn main() {
    let _ = App::new()
        .service(plain)
        .service(borrowed)
        .service(api::show::<std::ops::Range<u32>, u16, true>)
        .service(flag::<false>);
}
