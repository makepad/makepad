//! The pages' JavaScript (web/*.js) under its tests (web/*.test.mjs), each file a page in our
//! own CEF (libs/web_test); Linux.

fn main() -> std::process::ExitCode {
    makepad_web_test::main(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), &["web"])
}
