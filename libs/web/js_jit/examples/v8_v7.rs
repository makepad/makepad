//! Run a local V8 Benchmark Suite v7 with the interpreter or the browser's
//! Relax backend. Provide the directory containing run.js and its nine scripts.
//! cargo run --release -p makepad-web-js-jit --example v8_v7 -- <directory> [--jit]
#![forbid(unsafe_code)]

use makepad_js::{JsContext, JsException, JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::{env, fs, path::Path, sync::Arc, time::Instant};

fn print(cx: &mut JsContext, _: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    for &arg in args {
        println!("{}", cx.to_string(arg)?);
    }
    Ok(JsValue::UNDEFINED)
}

fn eval(rt: &mut JsRuntime, code: &str, name: &str) -> Result<JsValue, String> {
    rt.eval(code, name).map_err(|e| match rt.last_budget_limit() {
        Some(limit) => format!("{name}: {limit:?}"),
        None => format!("{name}: {}", rt.describe_exception(&e)),
    })
}

fn run(rt: &mut JsRuntime, read: impl Fn(&str) -> Result<String, String>) -> Result<(), String> {
    let print = rt.register_native_fn("print", 1, print);
    rt.set_global("print", JsValue::from_obj(print));
    // The shell driver loads its scripts in order before running any tests.
    // Evaluate each as a global script. Leave timing and scoring to the suite.
    let driver = read("run.js")?;
    let mut body = String::new();
    for line in driver.lines() {
        if let Some(name) = line.trim().strip_prefix("load('").and_then(|s| s.strip_suffix("');")) {
            if Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name) || !name.ends_with(".js") {
                return Err(format!("invalid benchmark name {name:?}"));
            }
            eval(rt, &read(name)?, name)?;
        } else {
            body.push_str(line);
        }
        body.push('\n');
    }
    let valid = "BenchmarkSuite.version === '7' && BenchmarkSuite.suites.length === 8";
    if eval(rt, valid, "version")?.as_bool() != Some(true) {
        return Err("expected all eight V8 v7 benchmarks".into());
    }
    eval(rt, &body, "run.js")?;
    let complete = "success && BenchmarkSuite.scores.length === 8 && BenchmarkSuite.scores.every(function(n){return isFinite(n) && n > 0})";
    if eval(rt, complete, "results")?.as_bool() != Some(true) {
        return Err("incomplete or invalid V8 v7 results".into());
    }
    Ok(())
}

fn main() -> Result<(), String> {
    let mut args = env::args_os().skip(1);
    let Some(root) = args.next() else { return Err("expected a V8 v7 directory and optional --jit".into()) };
    let jit = match args.next() {
        None => None,
        Some(arg) if arg == "--jit" && args.next().is_none() => Some(Arc::new(RelaxJsJit::new())),
        _ => return Err("expected only --jit after the suite directory".into()),
    };
    let mut budget = makepad_js::bench::bench_budget();
    // The whole suite runs as one timed script. Use the same heap budget in
    // both modes without imposing one microbenchmark's instruction count.
    budget.ops_remaining = u64::MAX;
    let mut rt = JsRuntime::with_budget(budget);
    if let Some(backend) = &jit {
        rt.set_jit_backend(Some(backend.clone()));
    }
    let started = Instant::now();
    let result = run(&mut rt, |file| {
        let path = Path::new(&root).join(file);
        fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
    });
    let heap = rt.heap_stats();
    eprintln!("wall {:?}, {} collections, {} heap bytes at exit", started.elapsed(), heap.gc_runs, heap.allocated_bytes);
    if let Some(backend) = jit {
        let stats = backend.stats();
        eprintln!("{stats:?}");
        if result.is_ok() && stats.jit_calls == 0 {
            return Err("no native JavaScript calls in --jit mode".into());
        }
    }
    result
}

#[test]
fn requires_a_complete_run_in_the_same_realm() {
    let check = |scores: &str| run(&mut JsRuntime::new(), |file| match file {
        "run.js" => Ok(format!("load('setup.js');\nvar success = true; BenchmarkSuite.scores = [{scores}];")),
        "setup.js" => Ok("var BenchmarkSuite = {version:'7', suites:new Array(8)};".into()),
        _ => unreachable!(),
    });
    check("1,2,3,4,5,6,7,8").unwrap();
    assert!(check("1,2,3,4,5,6,7").is_err());
    assert!(check("1,2,3,4,5,6,7,NaN").is_err());
}

#[test]
fn rejects_load_outside_the_suite() {
    let error = run(&mut JsRuntime::new(), |file| {
        assert_eq!(file, "run.js");
        Ok("load('../other.js');".into())
    }).unwrap_err();
    assert!(error.contains("invalid benchmark name"));
}
