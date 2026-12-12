use actix_web::App;
use actix_web_codegen::logger;

fn main() {
    let _ = App::new()
        .wrap(logger!(r#"%a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T"#))
        .wrap(
            logger!(
                "%% %t %D %U %{redacted}r %{redacted:[hidden]}U %{r}a %{X-Test}o %{HOME}e %{REQ}xi %{RES}xo"
            )
            .exclude("/health")
            .custom_request_replace("REQ", |_req| "ok".to_owned())
            .custom_response_replace("RES", |_res| "ok".to_owned()),
        );
}
