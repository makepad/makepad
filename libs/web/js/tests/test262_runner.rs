//! The Test262-compatible conformance runner (frontmatter, modes, phases,
//! `$DONE`, `$262`, budgets, disk discovery, scoreboards), the Wave 1
//! engine fixes, and the built-in corpus scoreboard gate.

#![forbid(unsafe_code)]

use makepad_js::conformance::{
    builtin_corpus, category_for_path, cli_main, compare_reports, discover_test262_dir, parse_frontmatter, run_builtin_corpus,
    run_test262_cases, test262_root_from_env, Test262Case, Test262CaseResult, Test262Flag, Test262Outcome, Test262Report,
    Test262RunConfig,
};
use makepad_js::{EvalPhase, JsRuntime};
use std::collections::HashMap;
use std::sync::Arc;

fn case(id: &str, source: &str) -> Test262Case {
    Test262Case {
        id: id.to_string(),
        category: category_for_path(id),
        source: source.to_string(),
        meta: parse_frontmatter(source),
        disk_path: None,
        skip_reason: None,
    }
}

/// `(id, frontmatter, body)` cases run with `config`; outcome and detail per id.
fn run_with(cases: &[(&str, &str, &str)], fixtures: &[(&str, &str)], config: &Test262RunConfig) -> HashMap<String, (Test262Outcome, String)> {
    let cases: Vec<Test262Case> = cases.iter().map(|&(id, yaml, body)| case(id, &format!("/*---\n{yaml}\n---*/\n{body}\n"))).collect();
    let fixtures: HashMap<String, String> = fixtures.iter().map(|&(k, v)| (k.to_string(), v.to_string())).collect();
    let report = run_test262_cases(&cases, Arc::new(fixtures), config);
    assert_eq!(report.total, cases.len());
    report.results.into_iter().map(|r| (r.id, (r.outcome, r.detail))).collect()
}

fn run(cases: &[(&str, &str, &str)], fixtures: &[(&str, &str)]) -> HashMap<String, (Test262Outcome, String)> {
    run_with(cases, fixtures, &Test262RunConfig::default())
}

fn expect(results: &HashMap<String, (Test262Outcome, String)>, id: &str, outcome: Test262Outcome) {
    let (got, detail) = &results[id];
    assert_eq!(*got, outcome, "{id}: {detail}");
}

/// Runs `source` after the built-in `sta.js` and `assert.js` preludes in a
/// fresh realm, panicking with the exception's description on failure.
fn check(source: &str) {
    check_with(source, false);
}

/// `check` with a full collection at every allocation safepoint.
fn check_gc(source: &str) {
    check_with(source, true);
}

fn check_with(source: &str, stress_gc: bool) {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(stress_gc);
    for name in ["sta.js", "assert.js"] {
        let prelude = makepad_js::conformance::harness::builtin_harness(name).unwrap();
        rt.eval(prelude, name).unwrap();
    }
    if let Err(e) = rt.eval(source, "check.js") {
        panic!("{}\n--- in ---\n{source}", rt.describe_exception(&e));
    }
}

#[test]
fn frontmatter_parser_handles_all_test262_fields() {
    let m = parse_frontmatter(
        "// Copyright\n/*---\nesid: sec-x\nes6id: 1.2\ndescription: >\n  Folded\n  text\ninfo: |\n  flags: [raw]\nflags: [onlyStrict, 'async']\nincludes:\n  - compareArray.js\n  - \"propertyHelper.js\"\nfeatures: [Symbol, BigInt]\nnegative:\n  phase: resolution\n  type: SyntaxError\n---*/\ncode();",
    );
    assert_eq!(m.description, "Folded text");
    assert_eq!(m.esid.as_deref(), Some("sec-x"));
    assert_eq!(m.flags, vec![Test262Flag::OnlyStrict, Test262Flag::Async], "info block must not leak flags");
    assert_eq!(m.includes, vec!["compareArray.js", "propertyHelper.js"]);
    assert_eq!(m.features, vec!["Symbol", "BigInt"]);
    let neg = m.negative.expect("negative");
    assert_eq!((neg.phase, neg.error_type.as_str()), (EvalPhase::Resolution, "SyntaxError"));
    let m = parse_frontmatter("/*---\nes5id: 15.1\ndescription: \"quoted: colon\"\nflags:\n  - module\n  - raw\nnegative:\n  type: TypeError\n  phase: runtime\n---*/");
    assert_eq!(m.esid.as_deref(), Some("15.1"));
    assert_eq!(m.description, "quoted: colon");
    assert!(m.has_flag(Test262Flag::Module) && m.has_flag(Test262Flag::Raw));
    assert_eq!(m.negative.map(|n| n.phase), Some(EvalPhase::Runtime));
    let m = parse_frontmatter("/*---\nnegative:\n  phase: parse\n  type: SyntaxError\n---*/");
    assert_eq!(m.negative.map(|n| n.phase), Some(EvalPhase::Parse));
    assert_eq!(parse_frontmatter("var x = 1;"), Default::default());
    assert_eq!(category_for_path("test/built-ins/Math/round/S1.js"), "built-ins/Math");
    assert_eq!(category_for_path("language/a.js"), "language");
}

#[test]
fn runner_modes_default_strict_sloppy_raw() {
    let sloppy_only = "(function () { undeclaredGlobalZz = 1; })();\nassert.sameValue(undeclaredGlobalZz, 1);";
    let r = run(
        &[
            ("modes/default.js", "description: d", sloppy_only),
            ("modes/no-strict.js", "description: d\nflags: [noStrict]", sloppy_only),
            ("modes/only-strict-rejects.js", "description: d\nflags: [onlyStrict]", sloppy_only),
            ("modes/only-strict.js", "description: d\nflags: [onlyStrict]", "assert.sameValue((function () { return this; })(), undefined);"),
            ("modes/raw.js", "description: d\nflags: [raw]", "if (typeof assert !== 'undefined') throw 1;\nif ((function () { return this; })() === undefined) throw 2;"),
            ("modes/raw-needs-flag.js", "description: d", "if (typeof assert !== 'undefined') throw 1;"),
        ],
        &[],
    );
    expect(&r, "modes/default.js", Test262Outcome::Fail);
    assert!(r["modes/default.js"].1.starts_with("[strict]"), "the strict run fails: {}", r["modes/default.js"].1);
    expect(&r, "modes/no-strict.js", Test262Outcome::Pass);
    expect(&r, "modes/only-strict-rejects.js", Test262Outcome::Fail);
    expect(&r, "modes/only-strict.js", Test262Outcome::Pass);
    expect(&r, "modes/raw.js", Test262Outcome::Pass);
    expect(&r, "modes/raw-needs-flag.js", Test262Outcome::Fail);
}

#[test]
fn runner_negative_phases_are_strictly_distinguished() {
    let parse = "negative:\n  phase: parse\n  type: SyntaxError";
    let runtime_type = "negative:\n  phase: runtime\n  type: TypeError";
    let resolution = "flags: [module]\nnegative:\n  phase: resolution\n  type: SyntaxError";
    let r = run(
        &[
            ("neg/parse-ok.js", parse, "$DONOTEVALUATE();\nvar = ;"),
            ("neg/parse-but-runtime.js", parse, "eval('(');"),
            ("neg/runtime-ok.js", runtime_type, "throw new TypeError('x');"),
            ("neg/runtime-but-parse.js", runtime_type, "var = ;"),
            ("neg/runtime-wrong-type.js", runtime_type, "throw new RangeError('x');"),
            ("neg/runtime-completes.js", runtime_type, "1;"),
            ("neg/resolution-ok.js", resolution, "import { missing } from './dep_FIXTURE.js';"),
            ("neg/resolution-but-parse.js", resolution, "import { missing } from './dep_FIXTURE.js';\nvar = ;"),
        ],
        &[("neg/dep_FIXTURE.js", "export var present = 1;")],
    );
    expect(&r, "neg/parse-ok.js", Test262Outcome::Pass);
    expect(&r, "neg/parse-but-runtime.js", Test262Outcome::Fail);
    expect(&r, "neg/runtime-ok.js", Test262Outcome::Pass);
    expect(&r, "neg/runtime-but-parse.js", Test262Outcome::Fail);
    expect(&r, "neg/runtime-wrong-type.js", Test262Outcome::Fail);
    expect(&r, "neg/runtime-completes.js", Test262Outcome::Fail);
    expect(&r, "neg/resolution-ok.js", Test262Outcome::Pass);
    expect(&r, "neg/resolution-but-parse.js", Test262Outcome::Fail);
}

#[test]
fn runner_async_done_protocol_and_microtasks() {
    let a = "description: d\nflags: [async]";
    let r = run(
        &[
            ("async/ok.js", a, "Promise.resolve().then(function () { $DONE(); });"),
            ("async/error.js", a, "Promise.resolve().then(function () { $DONE(new Error('x')); });"),
            ("async/twice.js", a, "var d = $DONE; d(); Promise.resolve().then(function () { d(); });"),
            ("async/never.js", a, "Promise.resolve();"),
            ("async/tamper.js", a, "$DONE = function () {};\n$DONE();"),
            ("async/rejects-assert.js", a, "Promise.resolve(1).then(function (v) { assert.sameValue(v, 2); }).then($DONE, $DONE);"),
        ],
        &[],
    );
    expect(&r, "async/ok.js", Test262Outcome::Pass);
    expect(&r, "async/error.js", Test262Outcome::Fail);
    expect(&r, "async/twice.js", Test262Outcome::Fail);
    expect(&r, "async/never.js", Test262Outcome::Fail);
    expect(&r, "async/tamper.js", Test262Outcome::Fail);
    expect(&r, "async/rejects-assert.js", Test262Outcome::Fail);
    assert!(r["async/rejects-assert.js"].1.contains("Test262Error"), "{}", r["async/rejects-assert.js"].1);
}

#[test]
fn runner_module_fixture_graph_and_tla() {
    let m = "description: d\nflags: [module]";
    let r = run(
        &[
            ("mod/main.js", m, "import { value, bump } from './helper_FIXTURE.js';\nawait Promise.resolve();\nbump();\nassert.sameValue(value, 43);"),
            ("mod/sub/nested.js", m, "import { value } from '../helper_FIXTURE.js';\nassert.sameValue(value, 42);"),
            ("mod/missing.js", "description: d\nflags: [module]\nnegative:\n  phase: resolution\n  type: SyntaxError", "import { nope } from './helper_FIXTURE.js';"),
            ("mod/rejects.js", "description: d\nflags: [module]\nnegative:\n  phase: runtime\n  type: TypeError", "await null;\nnull.x;"),
        ],
        &[("mod/helper_FIXTURE.js", "import { base } from './base_FIXTURE.js';\nexport let value = await base;\nexport function bump() { value++; }"), ("mod/base_FIXTURE.js", "export var base = Promise.resolve(42);")],
    );
    expect(&r, "mod/main.js", Test262Outcome::Pass);
    expect(&r, "mod/sub/nested.js", Test262Outcome::Pass);
    expect(&r, "mod/missing.js", Test262Outcome::Pass);
    expect(&r, "mod/rejects.js", Test262Outcome::Pass);
    let r = run(&[("mod/escape.js", m, "import './../../outside.js';")], &[]);
    expect(&r, "mod/escape.js", Test262Outcome::Error);
}

#[test]
fn runner_host_262_helpers() {
    let r = run(
        &[(
            "host/262.js",
            "description: $262 helpers",
            "assert.sameValue($262.global, globalThis);\n$262.evalScript('let __t = 7;');\nassert.sameValue($262.evalScript('__t'), 7);\nassert.throws(SyntaxError, function () { $262.evalScript('var = ;'); });\n$262.gc();\nvar ab = new ArrayBuffer(8);\n$262.detachArrayBuffer(ab);\nassert.sameValue(ab.byteLength, 0);\nassert.throws(TypeError, function () { $262.detachArrayBuffer({}); });",
        )],
        &[],
    );
    expect(&r, "host/262.js", Test262Outcome::Pass);
    let mut rt = JsRuntime::new();
    let ab = rt.eval("globalThis.ab = new ArrayBuffer(4); ab", "t.js").unwrap().as_obj().unwrap();
    let plain = rt.eval("globalThis.o = {}; o", "t.js").unwrap().as_obj().unwrap();
    assert!(rt.detach_array_buffer(ab));
    assert!(!rt.detach_array_buffer(plain));
    assert_eq!(rt.eval("ab.byteLength", "t.js").unwrap().as_number(), Some(0.0));
    let e = rt.eval("null.x", "t.js").unwrap_err();
    assert_eq!(rt.exception_error_name(&e).as_deref(), Some("TypeError"));
    let (phase, e) = rt.eval_script_phased("var = ;", "t.js").unwrap_err();
    assert_eq!((phase, rt.exception_error_name(&e).as_deref()), (EvalPhase::Parse, Some("SyntaxError")));
    let (phase, _) = rt.eval_script_phased("throw 1", "t.js").unwrap_err();
    assert_eq!(phase, EvalPhase::Runtime);
}

#[test]
fn runner_budget_stops_infinite_loops_and_microtask_storms() {
    let config = Test262RunConfig { ops_budget: 20_000, ..Default::default() };
    let r = run_with(
        &[
            ("budget/loop.js", "description: d", "while (true) {}"),
            ("budget/loop-negative.js", "description: d\nnegative:\n  phase: runtime\n  type: Test262Error", "for (;;) {}"),
            ("budget/storm.js", "description: d", "function f() { queueMicrotask(f); }\nf();"),
            ("budget/promise-storm.js", "description: d\nflags: [async]", "function f() { Promise.resolve().then(f); }\nf();"),
        ],
        &[],
        &config,
    );
    for id in ["budget/loop.js", "budget/loop-negative.js", "budget/storm.js", "budget/promise-storm.js"] {
        expect(&r, id, Test262Outcome::Timeout);
    }
}

#[test]
fn wave1_sloppy_this_boxing_and_arguments_callee() {
    // JS-1: OrdinaryCallBindThis.
    check("assert.sameValue((function () { return typeof this; }).call(42), 'object');\nString.prototype.f = function () { return this; };\nassert.sameValue('hi'.f() instanceof String, true);\nassert.sameValue((function () { return this; }).call(null), globalThis);\nassert.sameValue((function () { 'use strict'; return typeof this; }).call(42), 'number');\nassert.sameValue((() => typeof this)(), 'object');");
    // JS-2: arguments.callee and %ThrowTypeError%.
    check("function f() { return arguments.callee; }\nassert.sameValue(f(), f);\nvar a = (function () { 'use strict'; return arguments; })();\nassert.throws(TypeError, function () { a.callee; });\nvar d = Object.getOwnPropertyDescriptor(a, 'callee');\nassert.sameValue(d.configurable, false);\nvar c = Object.getOwnPropertyDescriptor(Function.prototype, 'caller');\nvar g = Object.getOwnPropertyDescriptor(Function.prototype, 'arguments');\nassert.sameValue(d.get, c.get);\nassert.sameValue(c.get, g.set);\nassert.sameValue(Object.isFrozen(d.get), true);\nassert.throws(TypeError, function () { (function () { 'use strict'; }).caller; });");
}

#[test]
fn wave1_elem_eval_order_and_set_function_name() {
    // JS-3: RequireObjectCoercible(base) before ToPropertyKey(key).
    check("var k = { toString: function () { throw new Test262Error('key'); } };\nassert.throws(TypeError, function () { null[k]; });\nassert.throws(TypeError, function () { undefined[k] = 1; });\nassert.throws(TypeError, function () { delete null[k]; });\ntry { null.x; } catch (e) { assert(/reading 'x'/.test(e.message), e.message); }\ntry { null[0] = 1; } catch (e) { assert(/setting '0'/.test(e.message), e.message); }");
    // JS-4: SetFunctionName.
    check("var s = Symbol('s');\nvar o = { get x() {}, set x(v) {}, [s]() {}, [Symbol()]() {} };\nvar d = Object.getOwnPropertyDescriptor(o, 'x');\nassert.sameValue(d.get.name, 'get x');\nassert.sameValue(d.set.name, 'set x');\nassert.sameValue(o[s].name, '[s]');\nassert.sameValue(o[Object.getOwnPropertySymbols(o)[1]].name, '');\nclass C { static get [s]() {} ['m' + 1]() {} }\nassert.sameValue(Object.getOwnPropertyDescriptor(C, s).get.name, 'get [s]');\nassert.sameValue(C.prototype.m1.name, 'm1');");
}

#[test]
fn wave1_object_and_function_apply_fixes() {
    // JS-5: the Object cluster.
    check("assert.sameValue({ toString: function () { return 42; } }.toLocaleString(), 42);\nassert.throws(TypeError, function () { Object.prototype.isPrototypeOf.call(null, {}); });\nassert.sameValue(Object.prototype.isPrototypeOf.call(null, 1), false);\nfunction Sub() {}\nSub.prototype = Object.prototype;\nvar o = Reflect.construct(Object, [42], Sub);\nassert.sameValue(o instanceof Number, false);\nassert.sameValue(new Object(42) instanceof Number, true);\nvar t = {}, seen;\nt.__defineGetter__('g', function () { return 1; });\nt.__defineSetter__('g', function (v) { seen = v; });\nt.g = 5;\nassert.sameValue(t.g + seen, 6);\nvar child = Object.create(t);\nassert.sameValue(typeof child.__lookupGetter__('g'), 'function');\nassert.sameValue(typeof child.__lookupSetter__('g'), 'function');\nassert.throws(TypeError, function () { t.__defineGetter__('h', {}); });");
    // JS-6: Function.prototype.apply.
    check("var read = false;\nvar args = { get length() { read = true; return 0; } };\nassert.throws(TypeError, function () { Function.prototype.apply.call({}, null, args); });\nassert.sameValue(read, false);\nassert.throws(TypeError, function () { (function () {}).apply(null, 'abc'); });\nassert.sameValue(Math.max.apply(null, [1, 3]), 3);\nassert.sameValue((function () { return arguments.length; }).apply(null, undefined), 0);");
}

#[test]
fn wave1_symbol_and_math_fixes() {
    // JS-7: Symbol.prototype protocols.
    check("assert.sameValue(Object.prototype.toString.call(Symbol()), '[object Symbol]');\nvar s = Symbol('q');\nassert.sameValue(Object(s)[Symbol.toPrimitive]('number'), s);\nassert.sameValue(Object.getOwnPropertyDescriptor(Symbol.prototype, Symbol.toPrimitive).writable, false);");
    // JS-8: the Math cluster.
    check("assert.sameValue(Object.prototype.toString.call(Math), '[object Math]');\nassert(Math.abs(Math.asinh(1) - Math.log(1 + Math.SQRT2)) < 1e-15, 'asinh(1)');\nassert(Math.abs(Math.acosh(2) - 1.3169578969248166) < 1e-15, 'acosh(2)');\nassert(Math.abs(Math.atanh(0.5) - 0.5493061443340549) < 1e-15, 'atanh(0.5)');\nassert.sameValue(Math.acosh(1), 0);\nassert.sameValue(Math.atanh(0), 0);\nassert.sameValue(Math.round(0.49999999999999994), 0);\nassert.sameValue(1 / Math.round(-0.5), -Infinity);\nassert.sameValue(Math.round(-1.5), -1);\nassert.sameValue(Math.round(1.5), 2);\nvar h = Math.hypot(1e200, 1e200);\nassert(h > 1e200 && h < Infinity, 'hypot overflow');\nassert(Math.hypot(1e-200, 1e-200) > 0, 'hypot underflow');\nassert.sameValue(Math.hypot(NaN, -Infinity), Infinity);\nassert.sameValue(Math.hypot(NaN, 1), NaN);");
}

#[test]
fn wave1_number_and_global_fixes() {
    // JS-9: Number and global.
    check("assert.sameValue(Number.parseInt, parseInt);\nassert.sameValue(Number.parseFloat, parseFloat);\nassert.sameValue((0).toExponential(), '0e+0');\nassert.sameValue((-0).toExponential(), '0e+0');\nassert.sameValue((0).toExponential(2), '0.00e+0');\nassert.sameValue((1.25).toExponential(1), '1.3e+0');\nassert.sameValue((9.99).toExponential(1), '1.0e+1');\nassert.sameValue((77.1234).toExponential(2), '7.71e+1');\nassert.sameValue((77.1234).toExponential(), '7.71234e+1');\nassert.sameValue((123456).toExponential(0), '1e+5');\nassert.sameValue((-1.5e-7).toExponential(3), '-1.500e-7');\nassert.sameValue(NaN.toExponential(), 'NaN');\nassert.sameValue((-Infinity).toExponential(1000), '-Infinity');\nassert.throws(RangeError, function () { (1).toExponential(-1); });\nassert.throws(Test262Error, function () { NaN.toPrecision({ valueOf: function () { throw new Test262Error(); } }); });\nassert.throws(URIError, function () { decodeURI('%+1'); });\nassert.throws(URIError, function () { decodeURIComponent('%1-'); });\nassert.sameValue(escape('\\u00e9 \\u20ac*'), '%E9%20%u20AC*');\nassert.sameValue(unescape('%E9%20%u20AC*%u00'), '\\u00e9 \\u20ac*%u00');\nvar text = 'h\\u00e9llo \\ud83d\\ude00 @*_+-./';\nassert.sameValue(unescape(escape(text)), text);");
}

/// Each source fails to compile with a SyntaxError (a script, sloppy
/// unless it says otherwise).
fn rejects(sources: &[&str]) {
    for source in sources {
        let mut rt = JsRuntime::new();
        match rt.eval_script_phased(source, "t.js") {
            Err((EvalPhase::Parse, e)) => {
                let text = rt.describe_exception(&e);
                assert!(text.contains("SyntaxError"), "{source}: {text}");
            }
            Err((_, e)) => panic!("{source}: not an early error: {}", rt.describe_exception(&e)),
            Ok(_) => panic!("{source}: accepted"),
        }
    }
}

/// A unique scratch folder, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("makepad-js-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn cli_main_arg_parsing_and_exit_codes() {
    let cli = |args: &[&str]| cli_main(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
    assert_eq!(cli(&["--help"]), 0, "--help prints usage");
    assert_eq!(cli(&["-h"]), 0, "-h prints usage");
    assert_eq!(cli(&["--no-such-flag"]), 2, "an unknown flag is a usage error");
    assert_eq!(cli(&["--builtin", "--json"]), 2, "a flag without its value is a usage error");
    let dir = TempDir::new("cli");
    let (json, md) = (dir.path("r.json"), dir.path("r.md"));
    assert_eq!(cli(&["--builtin", "--filter", "this-sloppy", "--json", &json, "--markdown", &md]), 0);
    let report = Test262Report::from_json(&std::fs::read_to_string(&json).unwrap()).expect("json report");
    assert!(report.passed >= 1 && report.failed == 0, "filtered run: {} passed", report.passed);
    assert!(std::fs::read_to_string(&md).unwrap().contains("language/expressions"), "markdown report written");
    assert_eq!(cli(&["--builtin", "--filter", "this-sloppy", "--fail-on-regress", &json]), 0, "no regression against itself");
    // A baseline in which a now-failing test passed is a regression.
    let root = dir.0.join("suite");
    std::fs::create_dir_all(root.join("test/language/x")).unwrap();
    std::fs::write(root.join("test/language/x/fails.js"), "/*---\ndescription: d\n---*/\nthrow new Test262Error('no');\n").unwrap();
    let pass = Test262CaseResult {
        id: "language/x/fails.js".into(),
        category: category_for_path("language/x/fails.js"),
        outcome: Test262Outcome::Pass,
        elapsed_us: 1,
        detail: String::new(),
    };
    let baseline = dir.path("baseline.json");
    std::fs::write(&baseline, Test262Report::from_results(vec![pass], 1).to_json()).unwrap();
    let root = root.to_string_lossy().into_owned();
    assert_eq!(cli(&["--root", &root, "--threads", "1", "--fail-on-regress", &baseline]), 1, "regression exits 1");
    assert_eq!(cli(&["--builtin", "--fail-on-regress", &dir.path("missing.json")]), 2, "unreadable baseline");
}

#[test]
fn wave2_lexer_separators_octals_escapes_comments() {
    check("assert.sameValue(1_000, 1000);\nassert.sameValue(0b1_0, 2);\nassert.sameValue(0xF_F, 255);\nassert.sameValue(1_0.0_1e1_0, 10.01e10);");
    rejects(&["0_0;", "0x_1;", "1._0;", "1_;", "1__0;", "1e_1;", "0b_1;", "08_1;"]);
    check(r#"assert.sameValue(010, 8); assert.sameValue(0777, 511); assert.sameValue(08, 8); assert.sameValue(09.5, 9.5);
assert.sameValue("\01", "\x01"); assert.sameValue("\08", "\0" + "8"); assert.sameValue("\377", "ÿ");
assert.sameValue("\400", " 0"); assert.sameValue("\8", "8");"#);
    rejects(&[
        "'use strict'; 010;", "'use strict'; 08;", r#"'use strict'; "\01";"#, r#""\01"; "use strict";"#,
        r#"'use strict'; "\8";"#, r#"function f() { "\01"; "use strict"; }"#, "`\\01`;",
    ]);
    // Escaped keywords: never identifiers, always property names.
    rejects(&["var v\\u0061r = 1;", "\\u0069f (1) {}", "var x = { a: 1 }; x.a; n\\u0065w Object();"]);
    check(r#"var o = { var: 1, if: 2 }; assert.sameValue(o.var + o.if, 3); assert.sameValue(o.var, 1);"#);
    // Hashbangs: scripts, eval and modules; never in a Function body.
    check(r##"assert.sameValue(eval("#!x\n1 + 1"), 2);
assert.throws(SyntaxError, function () { Function("#!x\n"); });
assert.throws(SyntaxError, function () { eval(" #!x\n"); });"##);
    // Annex B HTML-like comments.
    check("var x = 3;\nvar y = x --> 0;\nassert.sameValue(y, true);\nassert.sameValue(x, 2);\n<!-- x = 9;\n/* a\n*/ --> x = 9;\nassert.sameValue(x, 2);");
    let neg = "description: d\nflags: [module]\nnegative:\n  phase: parse\n  type: SyntaxError";
    let r = run(&[("m/html.js", neg, "<!-- no"), ("m/close.js", neg, "x\n--> no")], &[]);
    expect(&r, "m/html.js", Test262Outcome::Pass);
    expect(&r, "m/close.js", Test262Outcome::Pass);
    // A module hashbang parses only as the source's first line.
    let mut rt = JsRuntime::new();
    assert!(rt.compile_module("#!x\nexport var a = 1;", "first.js").is_ok(), "module hashbang");
    assert!(rt.compile_module("\n#!x\nexport var a = 1;", "second.js").is_err(), "hashbang after line one");
}

#[test]
fn wave2_parser_contextual_let_strict_and_patterns() {
    check(r#"var let = 1; let = 2; assert.sameValue(let, 2); let: ; assert.sameValue((let => let)(4), 4); var o = { a: 1 };
for (let in o) {} assert.sameValue(let, "a");
var yield = 3, await = 4, async = 5, of = 6, get = 7, set = 8, from = 9, as = 10;
assert.sameValue(yield + await + async + of + get + set + from + as, 52);"#);
    rejects(&[
        "let let = 1;", "const let = 1;", "if (true) let x = 1;", "while (false) let\n[a] = [];",
        "for (;;) const x = 1;", "label: let\n[a] = [];", "if (1) class C {}", "({a}) = {};", "([a]) = [];",
        "[(a = 1)] = [];", "({ get a(x) {} });", "({ set a() {} });", "({ set a(...b) {} });",
        "'use strict'; var implements;", "'use strict'; var package = 1;", "'use strict'; let static = 1;",
        "'use strict'; var let = 1;", "'use strict'; eval = 1;", "'use strict'; arguments++;",
        "'use strict'; function f(eval) {}", "function f(interface) { 'use strict'; }",
        "function eval() { 'use strict'; }", "function f(a, a) { 'use strict'; }", "'use strict'; ({ eval } = {});",
        "'use strict'; [arguments] = [];", "class C { m(protected) {} }", "function* g() { var yield; }",
        "async function f() { var await; }", "(function* yield() {});",
    ]);
    check("var o = { if: 1 }; if (o.if) { let x = 2; assert.sameValue(x, 2); }\nvar yieldIsName = function yield() { return 1; };\nassert.sameValue(yieldIsName(), 1);");
}

#[test]
fn wave2_compiler_eval_once_naming_scoping_completion() {
    check(r#"var n = 0; var k = { toString: function () { n++; return "p"; } }; var o = { p: 1 };
o[k] += 1; o[k]++; ++o[k]; o[k] ??= 5; o[k] ||= 5; o[k] &&= 9; assert.sameValue(o.p, 9); assert.sameValue(n, 6);
var hit = false; var bad = { toString: function () { hit = true; return "x"; } };
assert.throws(TypeError, function () { var b = null; b[bad] += 1; });
assert.throws(TypeError, function () { var b; b[bad]++; });
assert.throws(TypeError, function () { var b = null; b[bad] ??= 1; }); assert.sameValue(hit, false); var p = {};
p.foo = function () {}; assert.sameValue(p.foo.name, ""); var s = Symbol("s");
var q = { [s]: function () {}, ["c" + 1]: class {}, [Symbol()]: () => 0, ["named"]: function own() {} };
assert.sameValue(q[s].name, "[s]"); assert.sameValue(q.c1.name, "c1"); assert.sameValue(q.named.name, "own");
var withName = { ["k"]: class { static name() { return "kept"; } } };
assert.sameValue(withName.k.name(), "kept"); try {} catch (e) { var e = 1; } var x = { a: 1 };
assert.throws(ReferenceError, function () { for (let x in x) {} });
assert.throws(ReferenceError, function () { for (const y of [y]) {} });
assert.sameValue(eval("1; if (true) {}"), undefined); assert.sameValue(eval("1; {}"), 1);
assert.sameValue(eval("1; var z = 2;"), 1); assert.sameValue(eval("try { 1; } finally { 2; }"), 1);
assert.sameValue(eval("3; do { 4; break; } while (false)"), 4);
assert.sameValue(eval("5; while (false);"), undefined); assert.sameValue(eval("6; switch (1) {}"), undefined);
assert.sameValue(eval("7; try { throw 1; } catch (e) {}"), undefined);"#);
    rejects(&[
        "{ let x; { var x; } }", "let y; var y;", "try {} catch (e) { let e; }", "try {} catch ([e]) { var e; }",
        "'use strict'; { function f() {} function f() {} }", "{ function* g() {} function g() {} }",
        "{ async function h() {} function h() {} }", "for (let i of []) { var i; }", "function f(a = 1) { let a; }",
    ]);
    check("{ function dup() { return 1; } function dup() { return 2; } }\nassert.sameValue(dup(), 2);\nfunction f() { function g() {} var g; return typeof g; }\nassert.sameValue(f(), 'function');");
}

#[test]
fn wave2_annexb_block_function_hoisting() {
    check(r#"{ function f() { return 1; } } assert.sameValue(f(), 1); if (false) { function never() {} }
assert.sameValue(typeof never, "undefined"); var r1 = typeof mid, r2;
{ r2 = typeof mid; mid = 42; function mid() {} mid = 43; }
assert.sameValue([r1, r2, mid].join(), "undefined,function,42"); let outer = 1; { function outer() {} }
assert.sameValue(outer, 1); if (true) function single() { return 7; } assert.sameValue(single(), 7);
function inFn() { var before = typeof inner; { function inner() { return 2; } } return before + "," + inner(); }
assert.sameValue(inFn(), "undefined,2"); function shadowed() { let s = 1; { function s() {} } return s; }
assert.sameValue(shadowed(), 1); function param(p) { { function p() {} } return typeof p; }
assert.sameValue(param(1), "number"); switch (1) { case 1: function inCase() { return 3; } }
assert.sameValue(inCase(), 3); lbl: { function inLabel() { return 4; } } assert.sameValue(inLabel(), 4);
assert.sameValue(eval("{ function fromEval() { return 5; } } fromEval()"), 5); assert.sameValue(fromEval(), 5);"#);
    check(r#""use strict"; { function f() { return 1; } } assert.sameValue(typeof f, "undefined");"#);
    check("var mutated = (function () { { function m() {} m = 42; } return typeof m; })();\nassert.sameValue(mutated, 'function');");
}

#[test]
fn nested_binding_patterns_shadow_annex_b_functions() {
    check(r#"
        function nested({x}, [y], z) {
            let [a, {b}] = [1, {b: 2}], c = 3;
            let seen = [];
            try { throw {k: 4} } catch ({k}) {
                { function k() {} }
                seen.push(k);
            }
            for (let [n] of [[5]]) {
                { function n() {} }
                seen.push(n);
            }
            if (false) {} else if (false) {} else {
                function x() {} function y() {} function z() {}
                function a() {} function b() {} function c() {}
                function last() { return 6 }
            }
            return [x, y, z, a, b, c, seen, typeof k, typeof n, last()].join();
        }
        assert.sameValue(nested({x: 7}, [8], 9), "7,8,9,1,2,3,4,5,undefined,undefined,6");
    "#);
}

#[test]
fn wave2_mapped_arguments_and_nonsimple_callee() {
    let body = r#"function two(a, b) { arguments[0] = 1; b = 2; return [a, arguments[1], arguments.length].join(); }
assert.sameValue(two(0, 0), "1,2,2");
function unpassed(a, b) { arguments[1] = 5; return String(b) + arguments.length; }
assert.sameValue(unpassed(1), "undefined1");
function dup(a, a) { arguments[0] = 8; arguments[1] = 9; return a; } assert.sameValue(dup(1, 2), 9);
function del(a) { delete arguments[0]; arguments[0] = 3; return a + "," + arguments[0]; }
assert.sameValue(del(1), "1,3");
function acc(a) { Object.defineProperty(arguments, "0", { get: function () { return 4; } }); a = 5; return arguments[0]; }
assert.sameValue(acc(1), 4);
function ro(a) { Object.defineProperty(arguments, "0", { writable: false }); a = 6; return arguments[0]; }
assert.sameValue(ro(1), 1);
function frozen(a) { a = 2; Object.freeze(arguments); a = 3; var d = Object.getOwnPropertyDescriptor(arguments, "0"); return [arguments[0], d.writable].join(); }
assert.sameValue(frozen(1), "2,false");
function escape(a) { return { args: arguments, get: function () { return a; }, set: function (v) { a = v; } }; }
var e = escape(1); var junk = []; for (var i = 0; i < 50; i++) junk.push({ i: i }); e.args[0] = 7;
assert.sameValue(e.get(), 7); e.set(8); assert.sameValue(e.args[0], 8);
function nonSimple(a = 1) { a = 2; return arguments; } var ns = nonSimple(0); assert.sameValue(ns[0], 0);
assert.throws(TypeError, function () { ns.callee; }); function rest(a, ...r) { a = 9; return arguments[0]; }
assert.sameValue(rest(1), 1); function strict(a) { "use strict"; a = 2; return arguments[0]; }
assert.sameValue(strict(1), 1); function callee() { return arguments.callee; }
assert.sameValue(callee(), callee);"#;
    check(body);
    check_gc(body);
}

#[test]
fn wave2_with_statement_unscopables_and_eval() {
    let body = r#"var x = "global", y = "global"; var o = { x: 1, f: function () { return this; } }; with (o) {
assert.sameValue(x, 1); x = 2; assert.sameValue(typeof f, "function"); assert.sameValue(f(), o);
assert.sameValue(typeof missing, "undefined"); y = "set"; } assert.sameValue(o.x, 2);
assert.sameValue(y, "set"); assert.sameValue(o.y, undefined); with (o) { assert.sameValue(delete x, true); }
assert.sameValue("x" in o, false); var reads = 0; var u = { x: 3 };
u[Symbol.unscopables] = { get x() { reads++; return true; } }; with (u) { assert.sameValue(x, "global"); }
assert.sameValue(reads, 1); with (u) { assert.sameValue(typeof nowhere, "undefined"); }
assert.sameValue(reads, 1); var log = [];
var px = new Proxy({ v: 1 }, { has: function (t, k) { log.push(k); return k in t; } });
with (px) { assert.sameValue(v, 1); } assert(log.indexOf("v") >= 0, "with consults the proxy's has trap");
var w = { x: 0 }; with (w) { eval("var z = 1; x = 2"); } assert.sameValue(w.x, 2);
assert.sameValue("z" in w, false); assert.sameValue(z, 1);
assert.throws(TypeError, function () { with (null) {} }); with ("ab") { assert.sameValue(length, 2); }
function inner() { var local = 1; with ({ local: 5 }) { return function () { return local; }; } }
assert.sameValue(inner()(), 5);"#;
    check(body);
    check_gc(body);
    rejects(&["'use strict'; with ({}) {}", "function f() { 'use strict'; with ({}) {} }"]);
}

#[test]
fn wave2_nfe_source_tostring_and_class_static_proto() {
    let body = r#"assert.throws(TypeError, function () { (function f() { "use strict"; f = 1; })(); });
assert.sameValue((function f() { f = 1; return typeof f; })(), "function");
assert.sameValue((function f() { let f = 1; return f; })(), 1);
assert.sameValue((function f(f) { return f; })(3), 3);
assert.sameValue((function f() { var f = 2; return f; })(), 2); function decl ( a ) { return a; }
assert.sameValue(decl.toString(), "function decl ( a ) { return a; }");
assert.sameValue(((a, b) => a + b).toString(), "(a, b) => a + b");
assert.sameValue((async x => x).toString(), "async x => x");
var o = { m(a) { return a; }, get g() { return 1; }, *gen() {}, async am() {} };
assert.sameValue(o.m.toString(), "m(a) { return a; }");
assert.sameValue(Object.getOwnPropertyDescriptor(o, "g").get.toString(), "get g() { return 1; }");
assert.sameValue(o.gen.toString(), "*gen() {}"); assert.sameValue(o.am.toString(), "async am() {}");
class C { static s() {} constructor() {} }
assert.sameValue(C.toString(), "class C { static s() {} constructor() {} }");
assert.sameValue(C.s.toString(), "s() {}"); class D {} assert.sameValue(D.toString(), "class D {}");
var dyn = new Function("a", "b", "return a + b");
assert.sameValue(dyn.toString(), "function anonymous(a,b\n) {\nreturn a + b\n}");
assert.sameValue(Math.max.toString().indexOf("[native code]") > 0, true);
assert.throws(TypeError, function () { class E { static ["prototype"]() {} } });
assert.throws(TypeError, function () { class F { static get ["prototype"]() {} } });
class G { static length() { return 1; } static name() { return 2; } }
assert.sameValue(G.length() + G.name(), 3);"#;
    check(body);
    check_gc(body);
    rejects(&["class H { static prototype() {} }"]);
}

#[test]
fn wave2_function_prototype_hierarchy() {
    check("assert.sameValue(typeof GeneratorFunction + typeof AsyncFunction + typeof AsyncGeneratorFunction, 'undefinedundefinedundefined');");
    check(r#"var GeneratorFunction = Object.getPrototypeOf(function* () {}).constructor;
var AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
var AsyncGeneratorFunction = Object.getPrototypeOf(async function* () {}).constructor;
assert.sameValue(Object.getPrototypeOf(async () => {}), AsyncFunction.prototype);
assert.sameValue(Object.getPrototypeOf({ *m() {} }.m), GeneratorFunction.prototype);
for (var C of [GeneratorFunction, AsyncFunction, AsyncGeneratorFunction]) {
assert.sameValue(Object.getPrototypeOf(C), Function);
assert.sameValue(Object.getPrototypeOf(C.prototype), Function.prototype);
assert.sameValue(C.prototype.constructor, C); assert.sameValue(C.length, 1);
assert.sameValue(C.prototype[Symbol.toStringTag], C.name);
var d = Object.getOwnPropertyDescriptor(C, "prototype");
assert.sameValue(d.writable || d.enumerable || d.configurable, false); }

assert.sameValue(GeneratorFunction.prototype.prototype, Object.getPrototypeOf((function* () {})()).__proto__);
assert.sameValue(AsyncGeneratorFunction.prototype.prototype.constructor, AsyncGeneratorFunction.prototype);
var g = new GeneratorFunction("a", "yield a + 1;"); assert.sameValue(g(1).next().value, 2);
assert(g instanceof GeneratorFunction, "generator instanceof"); var af = new AsyncFunction("return 3;");
assert(af() instanceof Promise, "async function returns a promise");
var ag = AsyncGeneratorFunction("yield 1;"); assert.sameValue(typeof ag().next, "function");
assert.sameValue(Object.hasOwn((function* () {}).prototype, "constructor"), false);
assert.throws(SyntaxError, function () { GeneratorFunction("yield", ""); });
assert.throws(SyntaxError, function () { AsyncFunction("await 1", ""); });"#);
}

#[test]
fn report_json_markdown_and_compare_diff() {
    let r = |id: &str, outcome| Test262CaseResult {
        id: id.into(),
        category: category_for_path(id),
        outcome,
        elapsed_us: 5,
        detail: if outcome == Test262Outcome::Fail { "boom | \"quoted\"\nline".into() } else { String::new() },
    };
    use Test262Outcome::*;
    let before = Test262Report::from_results(vec![r("a/x/1.js", Pass), r("a/x/2.js", Fail), r("b/y/3.js", Pass), r("b/y/4.js", Skip)], 7);
    let after = Test262Report::from_results(vec![r("a/x/1.js", Fail), r("a/x/2.js", Pass), r("b/y/3.js", Pass), r("b/y/4.js", Skip), r("b/y/5.js", Timeout)], 9);
    assert_eq!((before.total, before.executed, before.passed, before.skipped), (4, 3, 2, 1));
    assert_eq!(after.categories.iter().map(|c| c.category.as_str()).collect::<Vec<_>>(), ["a/x", "b/y"]);
    assert_eq!(after.categories[1].timeout, 1);
    let json = after.to_json();
    assert!(json.contains("\"passed\": 2") && json.contains("\"outcome\": \"timeout\""), "{json}");
    let back = Test262Report::from_json(&json).expect("round trip");
    assert_eq!((back.total, back.passed, back.failed, back.timeout, back.skipped), (5, 2, 1, 1, 1));
    assert_eq!(back.results[0].detail, "boom | \"quoted\"\nline");
    let md = after.to_markdown();
    assert!(md.contains("| a/x | 1 | 1 | 0 | 0 | 0 | 50.0 |"), "{md}");
    assert!(md.contains("`a/x/1.js` | fail | boom \\| \"quoted\" line"), "{md}");
    let diff = compare_reports(&before, &after);
    assert_eq!(diff.fixed, vec!["a/x/2.js"]);
    assert_eq!(diff.regressed, vec!["a/x/1.js"]);
    assert_eq!((diff.before_passed, diff.after_passed), (2, 2));
    assert!(Test262Report::from_json("{\"results\": [").is_none());
}

#[test]
fn directory_discovery_and_fixture_filtering() {
    let dir = TempDir::new("test262");
    let lang = dir.0.join("test/language/import");
    let intl = dir.0.join("test/built-ins/Segmenter");
    let staging = dir.0.join("test/staging/draft");
    std::fs::create_dir_all(&lang).unwrap();
    std::fs::create_dir_all(&intl).unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(lang.join("b-main.js"), "/*---\ndescription: imports a disk fixture\nflags: [module]\n---*/\nimport { v } from './dep_FIXTURE.js';\nassert.sameValue(v, 3);\n").unwrap();
    std::fs::write(lang.join("dep_FIXTURE.js"), "export var v = 3;\n").unwrap();
    std::fs::write(lang.join("a-plain.js"), "/*---\ndescription: plain\n---*/\nassert.sameValue(1 + 1, 2);\n").unwrap();
    std::fs::write(lang.join("notes.txt"), "not a test").unwrap();
    std::fs::write(intl.join("segment.js"), "/*---\ndescription: intl\nfeatures: [Intl.Segmenter]\n---*/\nassert.sameValue(typeof new Intl.Segmenter().segment, 'function');\n").unwrap();
    std::fs::write(staging.join("proposal.js"), "/*---\ndescription: staging draft\n---*/\nthrow new Error('skipped');\n").unwrap();
    let cases = discover_test262_dir(&dir.0, None, true).unwrap();
    let ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["built-ins/Segmenter/segment.js", "language/import/a-plain.js", "language/import/b-main.js", "staging/draft/proposal.js"]);
    assert_eq!(cases[1].category, "language/import");
    assert!(cases[0].skip_reason.is_none());
    assert!(cases[1].skip_reason.is_none());
    assert!(cases[3].skip_reason.as_deref().is_some_and(|r| r.contains("staging/")));
    let only = discover_test262_dir(&dir.0, Some("language"), false).unwrap();
    assert_eq!(only.len(), 2);
    let config = Test262RunConfig { test262_root: Some(dir.0.clone()), threads: 2, ..Default::default() };
    let report = run_test262_cases(&cases, Arc::new(HashMap::new()), &config);
    let outcomes: Vec<Test262Outcome> = report.results.iter().map(|r| r.outcome).collect();
    assert_eq!(outcomes, [Test262Outcome::Pass, Test262Outcome::Pass, Test262Outcome::Pass, Test262Outcome::Skip], "{:?}", report.results);
    assert_eq!((report.skipped, report.executed), (1, 3));
}

#[test]
fn external_test262_root_hook() {
    let Some(root) = test262_root_from_env() else { return };
    let config = Test262RunConfig {
        test262_root: Some(root.clone()),
        threads: std::thread::available_parallelism().map_or(1, |n| n.get()).min(8),
        max_tests: Some(200),
        ..Default::default()
    };
    let cases = discover_test262_dir(&root, None, config.skip_unsupported_features).expect("read MAKEPAD_TEST262_ROOT");
    let report = run_test262_cases(&cases, Arc::new(HashMap::new()), &config);
    println!("{}", report.to_markdown());
    assert!(report.total <= 200);
}

#[test]
fn builtin_corpus_baseline_scoreboard() {
    const BASELINE_FLOOR: usize = 600;
    let corpus = builtin_corpus();
    assert_eq!(corpus.cases.len(), BASELINE_FLOOR);
    let mut ids: Vec<&str> = corpus.cases.iter().map(|c| c.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), BASELINE_FLOOR, "corpus ids are unique");
    let report = run_builtin_corpus(&Test262RunConfig { threads: 1, ..Default::default() });
    println!("{}", report.to_markdown());
    // Opt-in archive of the scoreboard (e.g. a wave's baseline for `test262 --fail-on-regress`).
    if let Some(dir) = std::env::var_os("MAKEPAD_TEST262_REPORT_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test262-builtin.json"), report.to_json()).unwrap();
        std::fs::write(dir.join("test262-builtin.md"), report.to_markdown()).unwrap();
    }
    // Opt-in dump of the scoreboard to the test's output, for an archive.
    if std::env::var_os("MAKEPAD_TEST262_DUMP").is_some() {
        println!("<<<TEST262-JSON\n{}\nTEST262-JSON>>>", report.to_json());
    }
    assert_eq!((report.total, report.timeout, report.error), (BASELINE_FLOOR, 0, 0));
    let failing: Vec<&str> = report.results.iter().filter(|r| r.outcome != Test262Outcome::Pass).map(|r| r.id.as_str()).collect();
    assert_eq!(report.passed, BASELINE_FLOOR, "not passing: {failing:?}");
    // Opt-in regression check against an archived scoreboard.
    if let Some(path) = std::env::var_os("MAKEPAD_TEST262_BASELINE") {
        let before = Test262Report::from_json(&std::fs::read_to_string(path).unwrap()).expect("baseline json");
        let diff = compare_reports(&before, &report);
        println!("{} fixed, {} regressed against the baseline", diff.fixed.len(), diff.regressed.len());
        assert!(diff.regressed.is_empty(), "regressed: {:?}", diff.regressed);
    }
}
