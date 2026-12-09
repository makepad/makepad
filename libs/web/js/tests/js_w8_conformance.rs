//! Wave 8 conformance regression suite:
//! - Thread-safe `SharedArrayBuffer`, `Atomics.wait`/`notify`/`waitAsync`,
//!   `CanBlock` gating, and multi-agent `$262.agent` coordination.
//! - TypedArray GSAB/RAB `preventExtensions` and `set()` step ordering.
//! - Built-in, RegExp, Intl, and O(N) WeakMap ephemeron GC edge cases.
//! - Parser (`no_in`, bare arrow `member_tail`), class strict ranges,
//!   `super` destructuring/`for-in`/`for-of`, `for (let)` per-iteration
//!   update scoping, Annex B eval/with/labels, and legacy sloppy
//!   `fn.caller` / `fn.arguments`.

#![forbid(unsafe_code)]

use makepad_js::conformance::{
    category_for_path, parse_frontmatter, run_test262_cases, Test262Case, Test262Outcome, Test262RunConfig,
};
use makepad_js::JsRuntime;
use std::collections::HashMap;
use std::sync::Arc;

fn check(source: &str) {
    let mut rt = JsRuntime::new();
    for name in ["sta.js", "assert.js"] {
        let prelude = makepad_js::conformance::harness::builtin_harness(name).unwrap();
        rt.eval(prelude, name).unwrap();
    }
    if let Err(e) = rt.eval(source, "w8.js") {
        panic!("{}\n--- in ---\n{source}", rt.describe_exception(&e));
    }
}

fn run_case(id: &str, yaml: &str, body: &str) {
    let source = format!("/*---\n{yaml}\n---*/\n{body}\n");
    let case = Test262Case {
        id: id.to_string(),
        category: category_for_path(id),
        meta: parse_frontmatter(&source),
        source,
        disk_path: None,
        skip_reason: None,
    };
    let report = run_test262_cases(&[case], Arc::new(HashMap::new()), &Test262RunConfig::default());
    let r = &report.results[0];
    assert_eq!(r.outcome, Test262Outcome::Pass, "{id}: {}", r.detail);
}

#[test]
fn w8_shared_array_buffer_atomics_and_agents() {
    // CanBlock defaults to false on JsRuntime; Atomics.wait throws TypeError.
    let mut rt = JsRuntime::new();
    let sab = rt.eval("globalThis.sab = new SharedArrayBuffer(16); sab", "t.js").unwrap().as_obj().unwrap();
    assert!(rt.is_shared_buffer(sab));
    let ab = rt.eval("new ArrayBuffer(16)", "t.js").unwrap().as_obj().unwrap();
    assert!(!rt.is_shared_buffer(ab));
    let err = rt.eval("Atomics.wait(new Int32Array(sab), 0, 0, 1)", "t.js").unwrap_err();
    assert_eq!(rt.exception_error_name(&err).as_deref(), Some("TypeError"));

    // Enabling CanBlock allows synchronous Atomics.wait (both Int32Array and BigInt64Array).
    rt.set_can_block(true);
    let r = rt.eval(
        "var i32 = new Int32Array(sab); var bi64 = new BigInt64Array(sab); \
         Atomics.wait(i32, 0, 1) + ',' + Atomics.wait(i32, 0, 0, 0) + ',' + Atomics.wait(bi64, 1, 1n) + ',' + Atomics.wait(bi64, 1, 0n, 0)",
        "t.js",
    ).unwrap();
    assert_eq!(rt.to_rust_string(r).unwrap(), "not-equal,timed-out,not-equal,timed-out");

    // Multi-agent SharedArrayBuffer + Atomics.wait / Atomics.notify / Atomics.waitAsync via $262.agent.
    run_case(
        "built-ins/Atomics/w8-multi-agent-wait-notify.js",
        "description: multi-agent wait and notify\nflags: [CanBlockIsTrue, async]",
        r#"
var sab = new SharedArrayBuffer(16);
var i32 = new Int32Array(sab);

$262.agent.start(`
  $262.agent.receiveBroadcast(function(sab) {
    var v = new Int32Array(sab);
    Atomics.add(v, 1, 1);
    var res = Atomics.wait(v, 0, 0, 5000);
    $262.agent.report(res + ":" + Atomics.load(v, 0));
    $262.agent.leaving();
  });
`);
$262.agent.broadcast(sab);
while (Atomics.load(i32, 1) === 0) {
  $262.agent.sleep(1);
}
Atomics.store(i32, 0, 42);
var woken = Atomics.notify(i32, 0, 1);
assert.sameValue(woken, 1);
var report = null;
while ((report = $262.agent.getReport()) === null) {
  $262.agent.sleep(1);
}
assert.sameValue(report, "ok:42");

var asyncRes = Atomics.waitAsync(i32, 2, 0, 5000);
assert.sameValue(asyncRes.async, true);
Atomics.store(i32, 2, 99);
assert.sameValue(Atomics.notify(i32, 2, 1), 1);
asyncRes.value.then(function(outcome) {
  assert.sameValue(outcome, "ok");
  $DONE();
}, $DONE);
"#,
    );
}

#[test]
fn w8_typed_array_gsab_seal_and_set_ordering() {
    check(r#"
var gsab = new SharedArrayBuffer(16, { maxByteLength: 32 });
var fixed = new Int32Array(gsab, 0, 2);
var tracking = new Int32Array(gsab);
assert.sameValue(Reflect.preventExtensions(tracking), false);
assert.throws(TypeError, function () { Object.preventExtensions(tracking); });
assert.throws(TypeError, function () { Object.seal(tracking); });
assert.sameValue(Reflect.preventExtensions(fixed), true);
assert.sameValue(Object.isExtensible(fixed), false);

var rab = new ArrayBuffer(16, { maxByteLength: 32 });
var rabFixed = new Int32Array(rab, 0, 2);
assert.sameValue(Reflect.preventExtensions(rabFixed), false);

// TypedArray.prototype.set: negative offset RangeError before detached check,
// and detached source length read does not spuriously throw after length-0 copy.
var a = new Uint8Array(4);
assert.throws(RangeError, function () { a.set([1], -1); });
var ab = new ArrayBuffer(4);
var v = new Uint8Array(ab);
ab.transfer();
assert.throws(RangeError, function () { v.set([1], -1); });
var target = new Uint8Array(4);
var src = { get length() { return 0; } };
target.set(src, 0);
assert.sameValue(target[0], 0);
"#);
}

#[test]
fn w8_builtins_regexp_intl_and_weakmap_gc() {
    check(r#"
// Array.from oversized length throws RangeError immediately (ECMA-262 ArrayCreate).
assert.throws(RangeError, function () { Array.from({ length: 1e15 }); });

// Array.prototype.reverse / splice respect indexed accessors on prototype.
var hits = [];
Object.defineProperty(Array.prototype, 1, {
  configurable: true,
  get() { return 77; },
  set(v) { hits.push(v); }
});
try {
  var arr = [10, , 20, 30];
  arr.reverse();
  assert.sameValue(arr[0], 30);
  assert.sameValue(arr[2], 77);
  assert.sameValue(arr[3], 10);
  assert.sameValue(hits.join(","), "20");
} finally {
  delete Array.prototype[1];
}

// Date.parse lax space-separated web-compat dates.
assert.sameValue(Number.isNaN(Date.parse("2024-03-05 12:34:56")), false);
assert.sameValue(Number.isNaN(Date.parse("2024-3-5 1:2:3")), false);

// JSON.stringify replacer array with trailing holes.
var replacer = ["a"];
replacer.length = 5;
assert.sameValue(JSON.stringify({ a: 1, b: 2 }, replacer), '{"a":1}');

// Math.atanh accuracy near 0.
assert.sameValue(Math.abs(Math.atanh(1e-10) - 1e-10) < 1e-24, true);
assert.sameValue(Math.atanh(0), 0);

// Number.prototype.toFixed sign for -0 vs tiny negative values.
assert.sameValue((-0).toFixed(0), "0");
assert.sameValue((-0).toFixed(2), "0.00");
assert.sameValue((-1e-20).toFixed(0), "-0");
assert.sameValue((-0.0001).toFixed(2), "-0.00");

// RegExp.prototype.exec re-reads compiled pattern after lastIndex ToLength.
var re = /a/g;
re.lastIndex = { valueOf() { re.compile("b", "g"); return 0; } };
var m = re.exec("ab");
assert.sameValue(m[0], "b");

// German numeric YMD date formatting.
var de = new Intl.DateTimeFormat("de", { year: "numeric", month: "numeric", day: "numeric", timeZone: "UTC" })
  .format(Date.UTC(2024, 0, 5));
assert.sameValue(de, "5.1.2024");

// Deep WeakMap chain completes quickly under ephemeron marking.
var wm = new WeakMap();
var head = {};
var cur = head;
for (var i = 0; i < 400; i++) {
  var next = {};
  wm.set(cur, next);
  cur = next;
}
assert.sameValue(wm.has(head), true);
"#);
}

#[test]
fn w8_parser_super_annexb_and_sloppy_function_props() {
    check(r#"
// Concise arrow preserves no_in in for-in head.
var out = [];
for (var x = () => ({}) in { a: 1, b: 2 }) out.push(x);
assert.sameValue(out.join(","), "a,b");

// Unparenthesized arrow ends MemberExpression (ASI before computed class field)
// and computed class field NamedEvaluation names anonymous arrows/functions.
class C {
  ["arrowFunc"] = () => {}
  ["asyncArrowFunc"] = async () => {};
  [5] = () => {}
}
var inst = new C();
assert.sameValue(inst.arrowFunc.name, "arrowFunc");
assert.sameValue(inst.asyncArrowFunc.name, "asyncArrowFunc");
assert.sameValue(inst[5].name, "5");

// Class heritage and computed keys execute in strict mode inside sloppy functions.
function sloppyWithClass() {
  assert.throws(ReferenceError, function () {
    class Bad extends (undeclaredHeritage = 1) {}
  });
  assert.throws(ReferenceError, function () {
    class BadKey { [undeclaredKey = 1]() {} }
  });
}
sloppyWithClass();

// delete on primitive string length and valid indices.
assert.sameValue(delete "abc".length, false);
assert.sameValue(delete "abc"[0], false);
assert.sameValue(delete "abc"[9], true);
assert.throws(TypeError, function () { "use strict"; delete "abc".length; });
assert.throws(TypeError, function () { "use strict"; delete "abc"[1]; });

// super.prop / super[key] in destructuring, rest, and for-in / for-of.
var log = [];
class Base {}
Object.defineProperty(Base.prototype, "a", { set(v) { log.push("set a=" + v); this._a = v; } });
Object.defineProperty(Base.prototype, "b", { set(v) { log.push("set b=" + v); this._b = v; } });
class Derived extends Base {
  run() {
    [super.a, super[(log.push("key b"), "b")]] = [10, 20];
    assert.sameValue(this._a, 10);
    assert.sameValue(this._b, 20);
    for (super.a in { k1: 1, k2: 2 }) {}
    assert.sameValue(this._a, "k2");
    for (super["b"] of [3, 4]) {}
    assert.sameValue(this._b, 4);
  }
}
new Derived().run();
assert.sameValue(log[0], "set a=10");
assert.sameValue(log[1], "key b");
assert.sameValue(log[2], "set b=20");

// for (let) shares per-iteration binding between update and the next test/body.
var fns = [];
for (let i = 0; i < 3; fns.push(() => i), i++) {}
assert.sameValue(fns.map(f => f()).join(","), "1,2,3");

// Annex B labelled block function declarations & eval inside with.
var annexLog = "";
function annexWithEval() {
  annexLog += g();
  function g() { return "outer"; }
  var o = { g() { return "with"; } };
  with (o) {
    eval("{ function g() { return 'eval'; } }");
  }
  annexLog += ":" + g() + ":" + o.g();
}
annexWithEval();
assert.sameValue(annexLog, "outer:eval:with");
{ fLbl(); l0: l1: function fLbl() { return 99; } }
assert.sameValue(fLbl(), 99);

// Legacy sloppy fn.caller (skipping sloppy eval frames) & fn.arguments.
function innerCaller() { return arguments.callee.caller; }
function viaEval() { return eval("eval('innerCaller()')"); }
function outerCaller() { return viaEval(); }
assert.sameValue(outerCaller(), viaEval);
function withArgs(a, b) {
  var args = withArgs.arguments;
  assert.sameValue(args !== null, true);
  assert.sameValue(args.length, 2);
  assert.sameValue(args[0], 7);
  assert.sameValue(args[1], undefined);
}
assert.sameValue(withArgs.arguments, null);
withArgs(7, undefined);
assert.sameValue(withArgs.arguments, null);
function strictFn() { "use strict"; }
assert.throws(TypeError, function () { strictFn.caller; });
assert.throws(TypeError, function () { strictFn.arguments; });
"#);
}

#[test]
fn nonextensible_applies_to_private_stage3() {
    check(r#"
"use strict";
class OverrideBase {
  constructor(o) { return o; }
}
class WithField extends OverrideBase {
  #x = 1;
  static read(o) { return o.#x; }
  static bump(o) { o.#x++; }
}
class WithMethod extends OverrideBase {
  #m() { return 42; }
  static callM(o) { return o.#m(); }
}
class WithAccessor extends OverrideBase {
  get #a() { return 7; }
  set #a(v) {}
  static readA(o) { return o.#a; }
}

// Adding private fields/methods/accessors to non-extensible objects throws TypeError.
assert.throws(TypeError, () => new WithField(Object.preventExtensions({})));
assert.throws(TypeError, () => new WithField(Object.seal({})));
assert.throws(TypeError, () => new WithField(Object.freeze({})));
assert.throws(TypeError, () => new WithMethod(Object.preventExtensions({})));
assert.throws(TypeError, () => new WithAccessor(Object.preventExtensions({})));

// Base class field initializer preventing extensions before PrivateFieldAdd.
class BaseNonExt {
  #g = (Object.preventExtensions(this), 1);
}
assert.throws(TypeError, () => new BaseNonExt());

// Static private field on non-extensible constructor.
assert.throws(TypeError, () => {
  class StaticNonExt {
    static #g = (Object.preventExtensions(StaticNonExt), 1);
  }
});

// Existing private fields remain readable and mutable after seal/freeze.
const obj = {};
new WithField(obj);
Object.freeze(obj);
assert.sameValue(WithField.read(obj), 1);
WithField.bump(obj);
assert.sameValue(WithField.read(obj), 2);
assert.sameValue(Object.isFrozen(obj), true);

// Proxy isExtensible trap is consulted; non-extensible target and revoked proxies throw TypeError.
let trapCalls = 0;
const extProxy = new Proxy({}, {
  isExtensible(t) { trapCalls++; return Reflect.isExtensible(t); }
});
new WithField(extProxy);
assert.sameValue(trapCalls, 1);
assert.sameValue(WithField.read(extProxy), 1);

const nonExtProxy = new Proxy(Object.preventExtensions({}), {});
assert.throws(TypeError, () => new WithField(nonExtProxy));

const rev = Proxy.revocable({}, {});
rev.revoke();
assert.throws(TypeError, () => new WithField(rev.proxy));
"#);
}
