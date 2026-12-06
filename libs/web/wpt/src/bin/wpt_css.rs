#![forbid(unsafe_code)]

//! `wpt-css`: runs the built-in CSS conformance corpus or a WPT checkout
//! (`--wpt-root` or `MAKEPAD_WPT_ROOT`) and prints the scoreboard.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(makepad_web_wpt::cli_main(&args));
}
