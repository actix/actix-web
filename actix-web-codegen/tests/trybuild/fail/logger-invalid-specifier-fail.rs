use actix_web_codegen::logger;

fn main() {
    let _ = logger!("%z");
    let _ = logger!("%P");
    let _ = logger!("%a %");
}
