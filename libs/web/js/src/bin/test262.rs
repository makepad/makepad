//! `test262`: runs the built-in Test262-format corpus, or an official Test262
//! checkout (`--root <dir>` or `MAKEPAD_TEST262_ROOT`), and prints or writes
//! its scoreboard. See `makepad_js::conformance::cli_main` for the flags.

#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(makepad_js::conformance::cli_main(&args));
}
