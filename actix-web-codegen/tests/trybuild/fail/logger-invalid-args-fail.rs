use actix_web_codegen::logger;

const FMT: &str = "%a %s";

fn main() {
    let _ = logger!();
    let _ = logger!(FMT);
    let _ = logger!(123);
}
