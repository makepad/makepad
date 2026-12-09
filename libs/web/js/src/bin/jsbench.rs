//! `jsbench`: standalone pure-Rust JavaScript interpreter benchmark runner.

#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(makepad_js::bench::run_bench_cli(&args));
}
