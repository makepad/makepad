#![forbid(unsafe_code)]

//! `cts-web`: runs the WebAudio (WPT), WebGL 1/2 (Khronos) or WebGPU CTS suite headless and prints
//! the summary, the per-directory table and the top failure clusters. No window is opened.

use makepad_web_wpt::cts_web_core::{CtsOptions, CtsRunConfig, GpuMode};
use makepad_web_wpt::{cts_webaudio, cts_webgl, cts_webgpu};
use std::time::Duration;

const USAGE: &str = "usage: cts-web --suite <webaudio|webgl1|webgl2|webgpu> --root <dir> [--query Q] [--filter TEXT] \
[--limit N] [--timeout-ms MS] [--idle-ms MS] [--threads N] [--gpu hal|headless|off] [--json FILE] [--top N] [--progress] \
[--version V] [--min-version V] [--max-version V] [--fast]

  --root      webaudio: a WPT checkout (with webaudio/); webgl1/webgl2: the WebGL CTS (or its sdk/tests);
              webgpu: the WebGPU CTS (with out/webgpu/listing.js)
  --query     webgpu: a CTS query (webgpu:api,operation,*); others: a path prefix (conformance/attribs/)
  --gpu       hal (default for webgl/webgpu): the real GPU, offscreen; headless: no GPU work; off: no WebGL/WebGPU
              (default for webaudio)";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(&args));
}

fn run(args: &[String]) -> i32 {
    let mut opts = CtsOptions::default();
    let mut config = CtsRunConfig::default();
    let (mut suite, mut root, mut json, mut gpu, mut threads, mut top) = (None, None, None, None, None, 10usize);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(());
        let num = |v: Result<String, ()>| v.and_then(|v| v.parse::<u64>().map_err(|_| ()));
        let ok: Result<(), ()> = match arg.as_str() {
            "--suite" => value().map(|v| suite = Some(v)),
            "--root" => value().map(|v| root = Some(v)),
            "--query" => value().map(|v| opts.query = Some(v)),
            "--filter" => value().map(|v| opts.filter = Some(v)),
            "--limit" => num(value()).map(|n| opts.limit = Some(n as usize)),
            "--timeout-ms" => num(value()).map(|n| config.timeout = Duration::from_millis(n.max(1))),
            "--idle-ms" => num(value()).map(|n| config.idle_grace = Duration::from_millis(n)),
            "--threads" => num(value()).map(|n| threads = Some((n as usize).max(1))),
            "--gpu" => value().and_then(|v| GpuMode::parse(&v).ok_or(())).map(|g| gpu = Some(g)),
            "--json" => value().map(|v| json = Some(v)),
            "--top" => num(value()).map(|n| top = n as usize),
            "--version" => value().map(|v| opts.version = Some(v)),
            "--min-version" => value().map(|v| opts.min_version = Some(v)),
            "--max-version" => value().map(|v| opts.max_version = Some(v)),
            "--fast" => { opts.fast = true; Ok(()) }
            "--progress" => { config.progress = true; Ok(()) }
            "--help" | "-h" => { println!("{USAGE}"); return 0; }
            _ => Err(()),
        };
        if ok.is_err() {
            eprintln!("cts-web: bad argument {arg}\n{USAGE}");
            return 2;
        }
    }
    let (Some(suite), Some(root)) = (suite, root) else {
        eprintln!("cts-web: --suite and --root are required\n{USAGE}");
        return 2;
    };
    opts.root = root.into();
    let gpu_suite = suite != "webaudio";
    config.gpu = gpu.unwrap_or(if gpu_suite { GpuMode::Hal } else { GpuMode::Off });
    // GPU suites share one device service; fewer pages at a time keep its queues short.
    config.threads = threads.unwrap_or(if gpu_suite { config.threads.min(2) } else { config.threads });
    let report = match suite.as_str() {
        "webaudio" => cts_webaudio::run(&opts, &config),
        "webgl1" | "webgl2" => cts_webgl::run(&suite, &opts, &config),
        "webgpu" => cts_webgpu::run(&opts, &config),
        other => Err(format!("unknown suite {other}")),
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cts-web: {e}");
            return 2;
        }
    };
    print!("{}", report.summary_text(top));
    if let Some(path) = json {
        if let Err(e) = std::fs::write(&path, report.to_json()) {
            eprintln!("cts-web: cannot write {path}: {e}");
            return 2;
        }
        println!("\nwrote {path}");
    }
    0
}
