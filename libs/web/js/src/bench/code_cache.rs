//! `jsbench --code-cache`: a cold parse and compile of generated bundles
//! against the code cache's in-memory hit and its binary decode plus
//! hydration. Every sample compiles in a fresh runtime, and each form runs
//! the bundle once to check that it computes the same result.

use super::{bench_budget, parse::Shape, value_to_i64};
use crate::code_cache::{sip13_128, CachedScript, CodeCache, ScriptKey};
use crate::value::{FuncId, JsValue, StrId};
use crate::{CodeCacheChoice, JsRuntime};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

const SAMPLES: usize = 5;

/// One module of a bundler-style bundle (`@` is its number): a class with
/// private fields, a generator, an async function, a regular expression, a
/// BigInt, templates, defaults and rest parameters, and exception handling.
const MODULE: &str = r#"__m[@] = function (module, exports, __req) {
  "use strict";
  var RE@ = /^(?:item|row)-(\d+)(?:\.(\w+))?$/i, LABEL@ = "module-@", BIG@ = @n;
  class Store@ extends Base {
    #items = [];
    constructor(name) { super(name); this.version = @; }
    add(x) { this.#items.push(x); return this; }
    get size() { return this.#items.length; }
    static of(...xs) { const s = new Store@(LABEL@); for (const x of xs) s.add(x); return s; }
  }
  function* range@(n) { for (let k = 0; k < n; k++) yield k + @ % 5; }
  async function load@(key, { retries = 2, timeout = 100 } = {}) {
    const r = await Promise.resolve(key);
    return `${LABEL@}:${r}:${retries}:${timeout}`;
  }
  var helpers@ = {
    parse(s) { const m = RE@.exec(s); return m ? { id: +m[1], kind: m[2] || "none" } : null; },
    sum: (a, b = 1, ...rest) => a + b + rest.reduce((x, y) => x + y, 0),
    format(v) { switch (typeof v) { case "number": return v.toFixed(2); case "string": return JSON.stringify(v); default: return String(v); } },
    tryParse(json) { try { return JSON.parse(json); } catch (e) { return { error: e.message }; } finally { this.calls = (this.calls || 0) + 1; } },
  };
  exports.load = load@;
  exports.run = function (seed) {
    var store = Store@.of(seed, seed + 1, seed + 2), total = 0;
    for (var v of range@(4)) total += v;
    var parsed = helpers@.parse("item-" + seed + ".x");
    return total + store.size + (parsed ? parsed.id : 0) + helpers@.sum(1, 2, 3) + Number(BIG@ % 7n);
  };
  exports.meta = { name: LABEL@, deps: [@ - 1, @ + 1], flags: { lazy: true, size: @ * 3 } };
};
"#;

/// About `bytes` of modules in a wrapper that requires every 97th of them.
fn modules(bytes: usize) -> String {
    let mut src = String::with_capacity(bytes + 2 * MODULE.len());
    src.push_str(concat!(
        "var __bundle = (function (global) {\n",
        "  var __m = [], __cache = [];\n",
        "  function __req(id) { var c = __cache[id]; if (c) return c.exports; var module = { exports: {} };",
        " __cache[id] = module; __m[id](module, module.exports, __req); return module.exports; }\n",
        "  class Base { constructor(name) { this.name = name; } toString() { return \"[\" + this.name + \"]\"; } }\n",
    ));
    let end = "  var sum = 0;\n  for (var i = 0; i < __m.length; i += 97) sum += __req(i).run(i);\n  return sum;\n})(this);\n__bundle";
    let mut i = 0;
    while src.len() + end.len() < bytes {
        src.push_str(&MODULE.replace('@', &i.to_string()));
        i += 1;
    }
    src.push_str(end);
    src
}

fn runtime(cache: CodeCacheChoice) -> (JsRuntime, StrId) {
    let mut rt = JsRuntime::with_budget(bench_budget());
    rt.set_code_cache(cache);
    let name = rt.vm.heap.alloc_string(Rc::from("bundle.js"));
    (rt, name)
}

fn ms_since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1e3
}

fn median(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

/// Runs compiled script code as `JsRuntime::eval` does.
fn run_script(rt: &mut JsRuntime, func: FuncId) -> Result<i64, String> {
    let vm = &mut rt.vm;
    let closure = vm.alloc_script_closure(func);
    let this = JsValue::from_obj(vm.global_this());
    let value = rt.call_function(closure, this, &[], None).map_err(|e| rt.describe_exception(&e))?;
    value_to_i64(value)
}

fn compile(rt: &mut JsRuntime, source: &str, name: StrId) -> Result<(f64, FuncId), String> {
    let start = Instant::now();
    let func = rt.vm.compile_script(source, name).map_err(|e| format!("{} (line {})", e.message, e.line))?;
    Ok((ms_since(start), func))
}

fn measure(shape: &str, source: &str) -> Result<(), String> {
    let key = ScriptKey { digest: sip13_128([0, 0], source.as_bytes()), len: source.len() as u64, lazy: true };
    let mut cold = Vec::new();
    let mut captured = None;
    let mut expected = 0;
    for i in 0..SAMPLES {
        let (mut rt, name) = runtime(CodeCacheChoice::Off);
        let (ms, func) = compile(&mut rt, source, name)?;
        cold.push(ms);
        if i == 0 {
            let start = Instant::now();
            let script = CachedScript::capture(&rt.vm, func, source, name, key).ok_or("the bundle does not capture")?;
            captured = Some((script, ms_since(start)));
            expected = run_script(&mut rt, func)?;
        }
    }
    let (script, capture_ms) = captured.expect("first sample");
    let start = Instant::now();
    let bytes = script.encode();
    let encode_ms = ms_since(start);
    let start = Instant::now();
    std::hint::black_box(sip13_128([1, 2], std::hint::black_box(source.as_bytes())));
    let hash_ms = ms_since(start);

    let cache = Arc::new(CodeCache::new(usize::MAX, 0));
    let (mut rt, name) = runtime(CodeCacheChoice::Custom(cache.clone()));
    compile(&mut rt, source, name)?;
    drop(rt);
    let mut hit = Vec::new();
    for i in 0..SAMPLES {
        let (mut rt, name) = runtime(CodeCacheChoice::Custom(cache.clone()));
        let (ms, func) = compile(&mut rt, source, name)?;
        if rt.parse_stats().cache_hits != 1 {
            return Err("a cached compile missed".into());
        }
        hit.push(ms);
        if i == 0 && run_script(&mut rt, func)? != expected {
            return Err("a cache hit computes another result".into());
        }
    }
    let stats = cache.stats();

    let mut decode = Vec::new();
    let mut disk = Vec::new();
    for i in 0..SAMPLES {
        let (mut rt, name) = runtime(CodeCacheChoice::Off);
        let start = Instant::now();
        let decoded = CachedScript::decode(&bytes).ok_or("the encoded bundle does not decode")?;
        let decoded_ms = ms_since(start);
        let func = decoded.hydrate(&mut rt.vm, source, name).ok_or("the decoded bundle does not hydrate")?;
        disk.push(ms_since(start));
        decode.push(decoded_ms);
        if i == 0 && run_script(&mut rt, func)? != expected {
            return Err("a decoded script computes another result".into());
        }
    }
    let (funcs, stubs) = script.function_counts();
    let (cold, hit, decode, disk) = (median(cold), median(hit), median(decode), median(disk));
    println!(
        concat!(
            "{{\"shape\":\"{}\",\"bytes\":{},\"funcs\":{},\"stubs\":{},\"result\":{},",
            "\"cold_ms\":{:.2},\"hit_ms\":{:.2},\"hit_hydrate_ms\":{:.2},\"decode_ms\":{:.2},\"decode_hydrate_ms\":{:.2},",
            "\"hash_ms\":{:.2},\"capture_ms\":{:.2},\"encode_ms\":{:.2},\"encoded_bytes\":{},\"cache_bytes\":{},",
            "\"hit_speedup\":{:.1},\"disk_speedup\":{:.1}}}"
        ),
        shape, source.len(), funcs, stubs, expected,
        cold, hit, stats.hydrate_ns as f64 / 1e6 / stats.hits.max(1) as f64, decode, disk,
        hash_ms, capture_ms, encode_ms, bytes.len(), script.heap_bytes(),
        cold / hit, cold / disk,
    );
    Ok(())
}

pub(super) fn run() -> Result<(), String> {
    for mb in [1, 4, 8] {
        measure("modules", &modules(mb * 1_000_000))?;
    }
    for mb in [4, 8] {
        let (source, _) = Shape::Wrapper.source(mb * 1_000_000);
        measure(Shape::Wrapper.name(), &source)?;
    }
    Ok(())
}
