use super::script::CachedStr;
use super::*;
use crate::{JsRuntime, ParseStats};
use std::rc::Rc;

/// Every kind of compiled state a script carries: closures and upvalues,
/// stubs called later (nested, with `arguments`, `this` and `super`),
/// classes with private names, generators, async functions, regular
/// expressions, BigInts, templates, destructuring, exception tables, eval
/// and `with`, strict islands, Unicode text and stack lines.
const FEATURES: &str = r##"var log = [];
function add(x) { log.push(String(x)); }
function counter(start) { var n = start; return { inc: function () { return ++n; }, get: () => n }; }
var c1 = counter(10); c1.inc(); c1.inc(); add("counter " + c1.get());
function outer(a, b) {
  function middle(k) {
    function inner() { return k + arguments.length + a; }
    return inner(1, 2, 3);
  }
  return middle(b) + arguments.length;
}
add("lazy " + outer(1, 2));
var objThis = { v: 7, m() { return (() => this.v * 2)(); } };
add("this " + objThis.m());
class Base {
  #secret = 41;
  constructor(x) { this.x = x; }
  get secret() { return this.#secret + 1; }
  static make(x) { return new this(x); }
  describe() { return "base" + this.x; }
}
class Derived extends Base {
  static count = 0;
  #tag;
  constructor(x) { super(x * 2); this.#tag = "d"; Derived.count++; }
  describe() { return super.describe() + this.#tag + (() => super.describe())(); }
  static { this.ready = true; }
  #priv() { return 5; }
  usePriv() { return this.#priv() + (#tag in this ? 1 : 0); }
}
var d = Derived.make(3);
add("class " + d.describe() + " " + d.secret + " " + Derived.count + " " + Derived.ready + " " + d.usePriv() + " " + (d instanceof Base));
function* gen(n) { for (let i = 0; i < n; i++) { const r = yield i * i; if (r) add("sent " + r); } return "done"; }
var g = gen(4), gs = [];
for (var it = g.next(); !it.done; it = g.next(it.value)) gs.push(it.value);
add("gen " + gs.join(",") + " " + [...gen(3)].join("|"));
async function later(v) { await null; return v * 3; }
(async () => {
  add("async " + await later(5));
  for await (const x of (async function* () { yield 1; yield 2; })()) add("for-await " + x);
})();
var re = /(?<word>[a-z]+)-(\d+)/gi, m = re.exec("xx Abc-123 yy");
add("re " + m.groups.word + " " + m[2] + " " + re.lastIndex + " " + "a1b22c333".replace(/\d+/g, s => s.length));
add("re2 " + /\u{1F600}/u.test("\u{1F600}") + " " + /^.$/su.test("\n") + " " + /a/y.sticky);
var big = 123456789012345678901234567890123456789n, small = -42n;
add("big " + big * small + " " + big % 1000n + " " + typeof small + " " + 2n ** 100n);
function tag(strings, ...vals) { return strings.raw.join("/") + "#" + vals.join(",") + "#" + strings[1]; }
var who = "w\u00f6rld";
add(`tmpl hello ${who} ${1 + 2}`);
add(tag`a${1}\n${2}c`);
add(tag`x${0}\unicode`);
var { p = 5, q: [r1, , r3 = 9] = [], ...rest } = { q: [1, 2], s: 3, t: 4 };
add("destructure " + p + r1 + r3 + JSON.stringify(rest));
function params({ a = 1, b } = {}, [c, ...ds] = [7, 8, 9], ...more) { return a + b + c + ds.length + more.length; }
add("params " + params({ b: 2 }, undefined, 1, 2));
function tcf(x) {
  try { if (x) throw new TypeError("bad " + x); return "ok"; }
  catch ({ message }) { return "caught " + message; }
  finally { add("finally " + x); }
}
add(tcf(0)); add(tcf(1));
outer2: for (var i = 0; i < 3; i++) {
  for (var j = 0; j < 3; j++) { if (j === 1) continue outer2; if (i === 2) break outer2; add("loop " + i + j); }
}
var ev = 10;
function evalIn(k) { var local = k; return eval("local * ev + " + k); }
add("eval " + evalIn(3) + " " + (0, eval)("typeof ev"));
var wo = { wx: 2, wy: 3 };
with (wo) { add("with " + wx * wy); }
function sloppyEvalVar() { eval("var created = 77"); return created; }
add("eval-var " + sloppyEvalVar());
function strictFn() { "use strict"; return this === undefined; }
function sloppyFn() { return typeof this; }
function mapped(a) { arguments[0] = 99; return a; }
add("modes " + strictFn() + " " + sloppyFn() + " " + mapped(1));
var \u00fcn\u00efc\u00f6d\u00e9 = "\u65e5\u672c\u8a9e", \u0061bc = "esc";
add("unicode " + \u00fcn\u00efc\u00f6d\u00e9 + abc + "\uD800".length + "\u{1F600}".codePointAt(0) + ({ "\uD800": 4 })["\uD800"]);
function shown(a, b) { return a + b; }
add("source " + shown.toString());
function thrower() {
  throw new Error("boom");
}
try { thrower(); } catch (e) { add("stack " + String(e.stack).split("\n").slice(0, 3).join(" | ")); }
var o = { a: { b: null } };
add("optional " + o?.a?.b?.c + " " + (o.a.b ?? "default") + " " + o.x?.());
var sym = Symbol("s"), so = { [sym]: 1, ["comp" + 1]: 2, get g() { return 3; } };
add("object " + so[sym] + so.comp1 + so.g);
switch (3) { case 1: add("no"); case 3: add("switch3"); case 4: add("fall4"); break; default: add("no"); }
for (var key in { k1: 1, k2: 2 }) add("for-in " + key);
{ function annexB() { return "annexB"; } }
add(annexB());
let topLet = 1; const topConst = 2;
add("lexical " + (topLet + topConst));
label: { add("block"); break label; }
function laterCall(n) { function deep(m) { return m * n + arguments.length; } return deep(n, 0) + arguments.length; }
log.length"##;

/// A cache of its own; the short follow-up scripts of `run` bypass it.
fn custom(budget: usize) -> Arc<CodeCache> {
    Arc::new(CodeCache::new(budget, 1024))
}

/// A runtime whose atom table and heap already hold unrelated entries, so
/// every id a hydrated script gets differs from the compiling runtime's.
fn shifted(cache: Option<&Arc<CodeCache>>, shift: usize, lazy: bool) -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.set_code_cache(CodeCacheChoice::Off);
    let junk = format!(
        "var junk = []; for (var i = 0; i < {shift}; i++) junk.push({{ ['k' + i]: 'v' + i, [Symbol('s' + i)]: BigInt(i) * 3n }});
         function junk{shift}(a, b) {{ return [a, b, /x{shift}/g]; }} junk{shift}(1, 2);"
    );
    rt.eval(&junk, "junk.js").unwrap();
    rt.set_lazy_functions(lazy);
    rt.set_code_cache(cache.map_or(CodeCacheChoice::Off, |c| CodeCacheChoice::Custom(c.clone())));
    rt
}

/// Runs `FEATURES` and its first calls after the fact: the log, lazy
/// function counts and the parse statistics of the load.
fn run(rt: &mut JsRuntime) -> (String, crate::lazy::LazyFuncStats, ParseStats) {
    let before = rt.parse_stats();
    let count = rt.eval(FEATURES, "features.js").unwrap_or_else(|e| panic!("{}", rt.describe_exception(&e)));
    let stats = rt.parse_stats().since(before);
    rt.run_microtasks(None).unwrap();
    let late = rt.eval("laterCall(6) + ':' + outer(4, 5) + ':' + new Derived(1).describe()", "late.js").unwrap();
    let late = rt.to_rust_string(late).unwrap();
    let log = rt.eval("log.join('\\n')", "log.js").unwrap();
    let log = rt.to_rust_string(log).unwrap();
    (format!("{log}\ncount {}\nlate {late}", rt.to_rust_string(count).unwrap()), rt.lazy_func_stats(), stats)
}

/// The script's compiled tree as a cache entry, from a compile in `rt`.
fn capture_in(rt: &mut JsRuntime, source: &str) -> CachedScript {
    let name = rt.vm.heap.alloc_string(Rc::from("features.js"));
    let func = rt.vm.compile_script(source, name).unwrap();
    let key = ScriptKey { digest: 0, len: source.len() as u64, lazy: rt.vm.heap.lazy_functions };
    CachedScript::capture(&rt.vm, func, source, name, key).expect("capturable script")
}

#[test]
fn hydrated_scripts_run_like_compiled_ones_in_other_runtimes() {
    for lazy in [true, false] {
        let (expected, expected_lazy, cold) = run(&mut shifted(None, 0, lazy));
        assert_eq!(cold.cache_hits, 0);
        for line in ["counter 12", "lazy 8", "class base6dbase6 42 1 true 6 true", "gen 0,1,4,9 0|1|4", "async 15",
            "for-await 2", "re Abc 123 10 a1b2c3", "re2 true true true", "big -5185185138518518513851851851385185185138 789 bigint 1267650600228229401496703205376",
            "tmpl hello w\u{f6}rld 3", "a/\\n/c#1,2#\n", "x/\\unicode#0#undefined", "destructure 519{\"s\":3,\"t\":4}",
            "params 14", "caught bad 1", "loop 00", "eval 33 number", "with 6", "eval-var 77", "modes true object 99",
            "source function shown(a, b) { return a + b; }", "stack Error: boom", "features.js:", "optional undefined default undefined",
            "object 123", "switch3\nfall4", "for-in k2", "annexB", "lexical 3", "block", "late 39:14:base2dbase2"] {
            assert!(expected.contains(line), "missing {line:?} in\n{expected}");
        }
        let cache = custom(CodeCache::DEFAULT_BUDGET_BYTES);
        let (first, first_lazy, miss) = run(&mut shifted(Some(&cache), 3, lazy));
        assert_eq!((first.as_str(), first_lazy, miss.cache_hits), (expected.as_str(), expected_lazy, 0));
        assert_eq!((cache.stats().misses, cache.stats().hits, cache.stats().entries), (1, 0, 1));

        let mut hit_rt = shifted(Some(&cache), 40, lazy);
        let (hit, hit_lazy, hit_stats) = run(&mut hit_rt);
        assert_eq!(hit, expected, "lazy={lazy}");
        assert_eq!(hit_lazy, expected_lazy, "stubs and first calls, lazy={lazy}");
        assert_eq!(hit_stats.cache_hits, 1);
        assert_eq!((hit_stats.funcs_compiled, hit_stats.stubs_made), (miss.funcs_compiled, miss.stubs_made));
        assert_eq!(cache.stats().hits, 1);

        // Through the binary form, into a third runtime with other ids again.
        let script = cache.get(&cache.key_for(FEATURES, lazy)).expect("cached script");
        let decoded = CachedScript::decode(&script.encode()).expect("decodes");
        assert_eq!(decoded, *script);
        let disk = custom(CodeCache::DEFAULT_BUDGET_BYTES);
        disk.insert(Arc::new(CachedScript { key: disk.key_for(FEATURES, lazy), ..decoded }));
        let (decoded_run, decoded_lazy, decoded_stats) = run(&mut shifted(Some(&disk), 77, lazy));
        assert_eq!((decoded_run, decoded_lazy, decoded_stats.cache_hits), (expected.clone(), expected_lazy, 1));
    }
}

#[test]
fn hydration_rebuilds_the_compiled_tree_field_for_field() {
    let cold = capture_in(&mut shifted(None, 0, true), FEATURES);
    assert!(cold.pres.len() > 10 && cold.funcs.len() > 20 && !cold.regexps.is_empty() && !cold.bigints.is_empty());
    assert!(cold.strings.contains(&CachedStr::Source));
    let cache = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    cache.insert(Arc::new(CachedScript { key: cache.key_for(FEATURES, true), ..cold.clone() }));
    let mut rt = shifted(Some(&cache), 25, true);
    let before = rt.parse_stats();
    let again = capture_in(&mut rt, FEATURES);
    // No lexing, parsing or bytecode emission.
    let load = rt.parse_stats().since(before);
    assert_eq!((load.cache_hits, load.parse_ns, load.compile_ns, load.peak_ast_nodes), (1, 0, 0, before.peak_ast_nodes));
    // Every table and every function, in the receiving runtime's ids,
    // copies back to the same entry.
    assert_eq!(again, cold);
}

#[test]
fn corrupt_truncated_and_foreign_bytes_decode_to_none() {
    let script = capture_in(&mut shifted(None, 0, true), FEATURES);
    let bytes = script.encode();
    assert_eq!(CachedScript::decode(&bytes).as_ref(), Some(&script));
    assert!(CachedScript::decode(&[]).is_none());
    for len in (0..bytes.len()).step_by(bytes.len() / 97 + 1).chain([bytes.len() - 1]) {
        assert!(CachedScript::decode(&bytes[..len]).is_none(), "truncated to {len}");
    }
    for at in (0..bytes.len()).step_by(bytes.len() / 211 + 1) {
        let mut flipped = bytes.clone();
        flipped[at] ^= 0x10;
        assert!(CachedScript::decode(&flipped).is_none(), "byte {at} flipped");
    }
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(CachedScript::decode(&longer).is_none());
    let mut version = bytes.clone();
    version[8..12].copy_from_slice(&(wire::FORMAT_VERSION + 1).to_le_bytes());
    assert!(CachedScript::decode(&version).is_none());
    let mut build = bytes.clone();
    build[12] ^= 1;
    assert!(CachedScript::decode(&build).is_none());

    // A well-formed file whose bytecode does not verify is refused too.
    let mut bad = script.clone();
    let func = bad.funcs.iter_mut().find(|f| !f.ops.is_empty()).unwrap();
    func.ops = Box::new([crate::reg_bytecode::RegOp(u32::MAX)]);
    assert!(CachedScript::decode(&bad.encode()).is_none());
    let mut bad = script.clone();
    let stub = bad.pres.last_mut().unwrap();
    stub.end = u32::MAX;
    assert!(CachedScript::decode(&bad.encode()).is_none());
}

#[test]
fn an_entry_that_does_not_hydrate_falls_back_to_compiling() {
    let (expected, _, _) = run(&mut shifted(None, 0, true));
    let mut bad = capture_in(&mut shifted(None, 0, true), FEATURES);
    let func = bad.funcs.last_mut().unwrap();
    func.name_str = u32::MAX;
    let cache = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    cache.insert(Arc::new(CachedScript { key: cache.key_for(FEATURES, true), ..bad }));
    let (got, _, stats) = run(&mut shifted(Some(&cache), 5, true));
    assert_eq!((got, stats.cache_hits), (expected, 0));
    let s = cache.stats();
    assert_eq!((s.rejected, s.misses, s.hits, s.entries), (1, 1, 0, 1));
    // The recompiled entry replaced the bad one.
    let (_, _, stats) = run(&mut shifted(Some(&cache), 6, true));
    assert_eq!(stats.cache_hits, 1);
}

#[test]
fn the_cache_directory_keeps_scripts_across_caches_and_survives_corruption() {
    let dir = std::env::temp_dir().join(format!("makepad-js-code-cache-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let writer = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    writer.set_dir(Some(dir.clone()));
    let (expected, _, _) = run(&mut shifted(Some(&writer), 1, true));
    assert_eq!(writer.stats().disk_writes, 1);

    let reader = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    reader.set_dir(Some(dir.clone()));
    let (got, _, stats) = run(&mut shifted(Some(&reader), 2, true));
    assert_eq!((got.as_str(), stats.cache_hits), (expected.as_str(), 1));
    assert_eq!((reader.stats().disk_hits, reader.stats().misses), (1, 0));

    let file = dir.join(reader.key_for(FEATURES, true).file_name());
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    let fresh = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    fresh.set_dir(Some(dir.clone()));
    let (got, _, stats) = run(&mut shifted(Some(&fresh), 3, true));
    assert_eq!((got.as_str(), stats.cache_hits), (expected.as_str(), 0));
    let s = fresh.stats();
    assert_eq!((s.rejected, s.misses, s.disk_writes), (1, 1, 1));
    assert_eq!(std::fs::read(&file).unwrap(), bytes, "the recompile wrote the entry again");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn eviction_keeps_the_most_recently_used_scripts_within_the_budget() {
    let sources: Vec<String> = (0..4).map(|i| format!("var v{i} = [{}].length; v{i}", "1,".repeat(200 + i))).collect();
    let one = {
        let mut rt = shifted(None, 0, true);
        capture_in(&mut rt, &sources[0]).heap_bytes()
    };
    let cache = Arc::new(CodeCache::new(one * 5 / 2, 0));
    let mut rt = shifted(Some(&cache), 0, true);
    for source in &sources[..2] {
        rt.eval(source, "evict.js").unwrap();
    }
    rt.eval(&sources[0], "evict.js").unwrap();
    rt.eval(&sources[2], "evict.js").unwrap();
    let s = cache.stats();
    assert_eq!((s.entries, s.evictions, s.hits), (2, 1, 1));
    assert!(s.bytes_cached as usize <= one * 5 / 2);
    assert!(cache.get(&cache.key_for(&sources[0], true)).is_some(), "recently used");
    assert!(cache.get(&cache.key_for(&sources[1], true)).is_none(), "least recently used");
}

#[test]
fn worker_preload_checks_profile_source_compile_mode_and_build() {
    let first = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    first.set_profile_key([1; 16]);
    let (expected, _, _) = run(&mut shifted(Some(&first), 2, true));
    let key = first.key_for(FEATURES, true);
    let bytes = first.encode_resident(&key).unwrap();
    first.clear();
    assert!(first.encode_resident(&key).is_none());
    let next = custom(CodeCache::DEFAULT_BUDGET_BYTES);
    next.set_profile_key([2; 16]);
    assert!(!next.preload(next.key_for(FEATURES, true), &bytes));
    next.set_profile_key([1; 16]);
    assert!(!next.preload(next.key_for(FEATURES, false), &bytes));
    assert!(!next.preload(next.key_for(&FEATURES.replacen("41", "42", 1), true), &bytes));
    let mut stale = bytes.clone();
    stale[12] ^= 1;
    assert!(!next.preload(key, &stale));
    assert_eq!(next.stats().entries, 0);
    assert!(next.preload(next.key_for(FEATURES, true), &bytes));
    let (loaded, _, stats) = run(&mut shifted(Some(&next), 3, true));
    assert_eq!((loaded, stats.cache_hits), (expected, 1));
    assert_eq!(next.stats().disk_hits, 1);
    run(&mut shifted(Some(&next), 4, true));
    assert_eq!((next.stats().hits, next.stats().disk_hits), (2, 1));
    next.set_profile_key([3; 16]);
    assert_eq!(next.stats().entries, 0);
}

#[test]
fn directory_bounds_only_apply_to_own_entries() {
    let dir = std::env::temp_dir().join(format!("makepad-js-trim-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = |digest| dir.join(ScriptKey { digest, len: 20, lazy: false }.file_name());
    std::fs::write(dir.join("unrelated.jsc"), b"keep").unwrap();
    for i in 0..3 {
        let mut file = std::fs::File::create(path(i)).unwrap();
        file.write_all(&[0; 16]).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(10 * i as u64 + 1)).unwrap();
    }
    trim(&dir, 100, 2).unwrap();
    assert!(!path(0).exists() && path(1).exists() && path(2).exists());
    trim(&dir, 17, 2).unwrap();
    assert!(!path(1).exists() && path(2).exists());
    assert_eq!(std::fs::read(dir.join("unrelated.jsc")).unwrap(), b"keep");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn short_scripts_and_other_lazy_settings_do_not_share_entries() {
    let cache = Arc::new(CodeCache::new(CodeCache::DEFAULT_BUDGET_BYTES, 64));
    let mut rt = shifted(Some(&cache), 0, true);
    rt.eval("1 + 1", "short.js").unwrap();
    assert_eq!(cache.stats(), CodeCacheStats::default());
    let source = format!("function f() {{ return {}; }} f()", "1 + ".repeat(40) + "1");
    assert_eq!(rt.eval(&source, "long.js").unwrap().as_number(), Some(41.0));
    let mut eager = shifted(Some(&cache), 0, false);
    assert_eq!(eager.eval(&source, "long.js").unwrap().as_number(), Some(41.0));
    assert_eq!(eager.parse_stats().cache_hits, 0);
    let s = cache.stats();
    assert_eq!((s.misses, s.hits, s.entries), (2, 0, 2));
}

#[test]
fn the_process_cache_serves_long_scripts_to_every_runtime() {
    let source = format!(
        "// the_process_cache_serves_long_scripts_to_every_runtime\n{}var total = 0; for (var i = 0; i < 600; i++) total += globalThis['f' + i](i); total",
        (0..600).map(|i| format!("function f{i}(a) {{ return a + {i}; }}\n")).collect::<String>(),
    );
    assert!(source.len() >= CodeCache::DEFAULT_MIN_SOURCE_LEN);
    let mut first = JsRuntime::new();
    let mut second = JsRuntime::new();
    let a = first.eval(&source, "long.js").unwrap().as_number();
    let b = second.eval(&source, "long.js").unwrap().as_number();
    assert_eq!((a, b), (Some(359_400.0), Some(359_400.0)));
    assert_eq!((first.parse_stats().cache_hits, second.parse_stats().cache_hits), (0, 1));
}

#[test]
fn keyed_digests_depend_on_key_and_every_byte() {
    let text = b"the quick brown fox jumps over the lazy dog".repeat(3);
    let base = sip13_128([1, 2], &text);
    assert_ne!(base, sip13_128([1, 3], &text));
    for at in 0..text.len() {
        let mut other = text.clone();
        other[at] ^= 1;
        assert_ne!(base, sip13_128([1, 2], &other));
    }
    assert_ne!(sip13_128([1, 2], &text[..7]), sip13_128([1, 2], &text[..8]));
}

#[test]
fn the_build_fingerprint_is_the_same_in_every_run_and_follows_the_format() {
    // A fresh computation stands for the next run of the same build.
    let identity = build_identity(wire::FORMAT_VERSION);
    assert_eq!(build_identity(wire::FORMAT_VERSION), identity);
    assert_eq!(build_fingerprint(), build_fingerprint());
    assert_eq!(build_fingerprint(), identity ^ code_epoch().wrapping_mul(0x9e37_79b9_7f4a_7c15));
    assert_ne!(build_identity(wire::FORMAT_VERSION + 1), identity);
    // and this crate's own tree, as a run under Relax stamps it
    let (mut first, mut again) = (String::new(), String::new());
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(source_stamp(&mut first, crate_dir) && source_stamp(&mut again, crate_dir));
    assert_eq!(first, again);
    assert!(first.contains("|src/code_cache.rs|") || first.contains("|src\\code_cache.rs|"));
}

#[test]
fn a_build_is_named_by_its_sources_else_its_executable_and_build_id_else_not_at_all() {
    let version = wire::FORMAT_VERSION;
    let gone = std::env::temp_dir().join(format!("makepad-js-no-sources-{}", std::process::id()));
    assert!(!gone.exists());
    let sources = Path::new(env!("CARGO_MANIFEST_DIR"));
    let exe = sources.join("Cargo.toml"); // any readable file
    let gone = Some(gone.as_path());
    // No sources and no executable, as on MakepadOS: the host's build id.
    let by_id = |id| identity_with(version, gone, gone, id);
    let one = by_id(Some("one")).unwrap();
    assert_eq!(by_id(Some("one")), Some(one), "the next run reads this one's files");
    assert_ne!(by_id(Some("two")), Some(one));
    assert_ne!(identity_with(version + 1, gone, gone, Some("one")), Some(one));
    // Nothing names the build: none is shared, and each run draws its own.
    assert_eq!([by_id(None), by_id(Some("")), identity_with(version, None, None, None)], [None; 3]);
    assert_ne!(random_key()[0], random_key()[0]);
    // An executable will do, and a build id tells two builds under one host apart.
    let by_exe = |id| identity_with(version, gone, Some(&exe), id).unwrap();
    assert_eq!(by_exe(None), by_exe(None));
    assert_ne!(by_exe(None), by_exe(Some("one")));
    // Readable sources say it all: an update that leaves them alone keeps the scripts.
    let by_sources = |id| identity_with(version, Some(sources), None, id).unwrap();
    assert_eq!(by_sources(None), by_sources(Some("one")));
    assert_ne!(by_sources(None), one);
}

#[test]
fn the_encoding_hash_follows_an_operand_constant() {
    let text = include_str!("../reg_bytecode.rs");
    assert_eq!(ENCODING[0], text_hash(text));
    let swapped = text.replacen("pub const TRUE: u8 = 2;", "pub const TRUE: u8 = 3;", 1);
    assert!(swapped != text && text_hash(&swapped) != ENCODING[0]);
}

#[test]
fn source_stamps_follow_edits_and_only_edits() {
    let dir = std::env::temp_dir().join(format!("makepad-js-stamp-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("src/nested")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), b"[package]").unwrap();
    std::fs::write(dir.join("src/lib.rs"), b"mod nested;").unwrap();
    std::fs::write(dir.join("src/nested/mod.rs"), b"// a").unwrap();
    let stamp = || {
        let mut text = String::new();
        source_stamp(&mut text, &dir).then_some(text)
    };
    let before = stamp().unwrap();
    assert_eq!(stamp().unwrap(), before);
    // Rewritten with the same bytes, then edited at the same length.
    std::fs::write(dir.join("src/nested/mod.rs"), b"// a").unwrap();
    assert_eq!(stamp().unwrap(), before);
    std::fs::write(dir.join("src/nested/mod.rs"), b"// b").unwrap();
    let edited = stamp().unwrap();
    assert_ne!(edited, before);
    std::fs::write(dir.join("src/nested/new.rs"), b"").unwrap();
    assert_ne!(stamp().unwrap(), edited);
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    assert_eq!(stamp(), None, "no sources: nothing names the code");
    std::fs::remove_dir_all(&dir).unwrap();
}
