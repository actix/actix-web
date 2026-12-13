use actix_web_codegen::logger;

fn main() {
    let _ = logger!("%{x}a");
    let _ = logger!("%{User-Agent");
    let _ = logger!("%{}i");
    let _ = logger!("%{Bad Key}i");
    let _ = logger!("%{User-Agent}");
    let _ = logger!("%{User-Agent}z");
    let _ = logger!("%{User-Agent}x");
    let _ = logger!("%{User-Agent}xz");
    let _ = logger!("%{other}r");
    let _ = logger!("%{other}U");
}
