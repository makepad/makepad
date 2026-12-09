//! The Test262 host: built-in harness preludes (the `harness/*.js` API the
//! tests call, written for this runner), the native `$262` object, and the
//! `$DONE` tracker of async tests, which lives in Rust where script cannot
//! reach it.

use crate::atom::Atom;
use crate::error::JsException;
use crate::gc::{GcTracer, HostTraceHook};
use crate::object::{HostClassId, PropFlags};
use crate::value::JsValue;
use crate::vm::JsContext;
use crate::JsRuntime;
use std::collections::HashMap;
use std::path::Path;

const STA_JS: &str = r#"
function Test262Error(message) { this.message = message || ""; }
Test262Error.prototype.name = "Test262Error";
Test262Error.prototype.toString = function () { return this.name + ": " + this.message; };
Test262Error.thrower = function (message) { throw new Test262Error(message); };
var $ERROR = Test262Error.thrower;
function $DONOTEVALUATE() { throw "Test262: This statement should not be evaluated."; }
"#;

const ASSERT_JS: &str = r#"
function assert(mustBeTrue, message) {
  if (mustBeTrue === true) return;
  if (message === undefined) message = "Expected true but got " + assert._toString(mustBeTrue);
  throw new Test262Error(message);
}
assert._isSameValue = function (a, b) {
  if (a === b) return a !== 0 || 1 / a === 1 / b;
  return a !== a && b !== b;
};
assert._toString = function (value) {
  try {
    if (value === 0 && 1 / value === -Infinity) return "-0";
    return String(value);
  } catch (err) {
    if (err.name === "TypeError") return Object.prototype.toString.call(value);
    throw err;
  }
};
assert.sameValue = function (actual, expected, message) {
  if (assert._isSameValue(actual, expected)) return;
  throw new Test262Error((message === undefined ? "" : message + " ") + "Expected SameValue(«" +
    assert._toString(actual) + "», «" + assert._toString(expected) + "») to be true");
};
assert.notSameValue = function (actual, unexpected, message) {
  if (!assert._isSameValue(actual, unexpected)) return;
  throw new Test262Error((message === undefined ? "" : message + " ") + "Expected SameValue(«" +
    assert._toString(actual) + "», «" + assert._toString(unexpected) + "») to be false");
};
assert.throws = function (expectedErrorConstructor, func, message) {
  var prefix = message === undefined ? "" : message + " ";
  if (typeof func !== "function") throw new Test262Error(prefix + "assert.throws requires a function to run");
  try {
    func();
  } catch (thrown) {
    if (typeof thrown !== "object" || thrown === null) throw new Test262Error(prefix + "Thrown value was not an object!");
    if (thrown.constructor !== expectedErrorConstructor) {
      throw new Test262Error(prefix + "Expected a " + expectedErrorConstructor.name + " but got a " + (thrown.constructor ? thrown.constructor.name : "Object"));
    }
    return;
  }
  throw new Test262Error(prefix + "Expected a " + expectedErrorConstructor.name + " to be thrown but no exception was thrown at all");
};
"#;

const COMPARE_ARRAY_JS: &str = r#"
function compareArray(a, b) {
  if (b.length !== a.length) return false;
  for (var i = 0; i < a.length; i++) if (!compareArray.isSameValue(b[i], a[i])) return false;
  return true;
}
compareArray.isSameValue = function (a, b) {
  if (a === 0 && b === 0) return 1 / a === 1 / b;
  if (a !== a && b !== b) return true;
  return a === b;
};
compareArray.format = function (arrayLike) {
  return "[" + [].map.call(arrayLike, function (v) { return assert._toString(v); }).join(", ") + "]";
};
assert.compareArray = function (actual, expected, message) {
  message = message === undefined ? "" : String(message);
  assert(actual != null, "Actual argument shouldn't be nullish. " + message);
  assert(expected != null, "Expected argument shouldn't be nullish. " + message);
  if (!compareArray(actual, expected)) {
    assert(false, "Expected " + compareArray.format(actual) + " and " + compareArray.format(expected) + " to have the same contents. " + message);
  }
};
"#;

const PROPERTY_HELPER_JS: &str = r#"
function verifyProperty(obj, name, desc, options) {
  var original = Object.getOwnPropertyDescriptor(obj, name);
  var nameStr = typeof name === "symbol" ? name.toString() : String(name);
  if (desc === undefined) {
    assert.sameValue(original, undefined, "obj['" + nameStr + "'] descriptor should be undefined");
    return true;
  }
  assert(original !== undefined, "obj should have an own property " + nameStr);
  var failures = [];
  if (Object.prototype.hasOwnProperty.call(desc, "value") && !assert._isSameValue(desc.value, original.value)) {
    failures.push("value should be " + assert._toString(desc.value) + ", got " + assert._toString(original.value));
  }
  ["writable", "enumerable", "configurable"].forEach(function (k) {
    if (Object.prototype.hasOwnProperty.call(desc, k) && desc[k] !== original[k]) {
      failures.push(k + " should be " + desc[k]);
    }
  });
  ["get", "set"].forEach(function (k) {
    if (Object.prototype.hasOwnProperty.call(desc, k) && desc[k] !== original[k]) failures.push(k + " mismatch");
  });
  if (failures.length) throw new Test262Error("obj['" + nameStr + "']: " + failures.join("; "));
  if (options && options.restore) Object.defineProperty(obj, name, original);
  return true;
}
function verifyFlag(obj, name, flag, expected) {
  var d = Object.getOwnPropertyDescriptor(obj, name);
  assert(d !== undefined, "missing own property " + String(name));
  if (d[flag] !== expected) throw new Test262Error(String(name) + " " + flag + " should be " + expected);
}
function verifyEqualTo(obj, name, value) { assert._isSameValue(obj[name], value) || assert(false, String(name) + " value mismatch"); }
function verifyWritable(obj, name) { verifyFlag(obj, name, "writable", true); }
function verifyNotWritable(obj, name) { verifyFlag(obj, name, "writable", false); }
function verifyEnumerable(obj, name) { verifyFlag(obj, name, "enumerable", true); }
function verifyNotEnumerable(obj, name) { verifyFlag(obj, name, "enumerable", false); }
function verifyConfigurable(obj, name) { verifyFlag(obj, name, "configurable", true); }
function verifyNotConfigurable(obj, name) { verifyFlag(obj, name, "configurable", false); }
"#;

const DEEP_EQUAL_JS: &str = r#"
assert.deepEqual = function (actual, expected, message) {
  function eq(a, b, seen) {
    if (assert._isSameValue(a, b)) return true;
    if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
    if (Object.getPrototypeOf(a) !== Object.getPrototypeOf(b)) return false;
    for (var i = 0; i < seen.length; i++) if (seen[i][0] === a && seen[i][1] === b) return true;
    seen.push([a, b]);
    var ka = Object.keys(a), kb = Object.keys(b);
    if (ka.length !== kb.length) return false;
    for (var j = 0; j < ka.length; j++) {
      if (!Object.prototype.hasOwnProperty.call(b, ka[j]) || !eq(a[ka[j]], b[ka[j]], seen)) return false;
    }
    return true;
  }
  if (!eq(actual, expected, [])) {
    throw new Test262Error((message === undefined ? "" : message + " ") + "Expected deep equality");
  }
};
"#;

const FN_GLOBAL_OBJECT_JS: &str = "var fnGlobalObject = function () { return Function('return this')(); };\n";

const IS_CONSTRUCTOR_JS: &str = r#"
function isConstructor(f) {
  if (typeof f !== "function") throw new Test262Error("isConstructor invoked with a non-function value");
  try { Reflect.construct(function () {}, [], f); } catch (e) { return false; }
  return true;
}
"#;

const NANS_JS: &str = r#"
var NaNs = [NaN, Number.NaN, NaN * 0, 0 / 0, Infinity / Infinity, -(0 / 0), Math.pow(-1, 0.5), -Math.pow(-1, 0.5), Number("Not-a-Number")];
"#;

const PROMISE_HELPER_JS: &str = r#"
function checkSequence(arr, message) {
  arr.forEach(function (e, i) {
    if (e !== i + 1) throw new Test262Error((message ? message : "Steps in unexpected sequence:") + " '" + arr.join(",") + "'");
  });
  return true;
}
function checkSettledPromises(settleds, expected, message) {
  var prefix = message ? message + ": " : "";
  assert.sameValue(Array.isArray(settleds), true, prefix + "Settled values is an array");
  assert.sameValue(settleds.length, expected.length, prefix + "The settled values has a different length than expected");
  settleds.forEach(function (settled, i) {
    assert.sameValue(settled.status, expected[i].status, prefix + "The settled value has a different status");
    if (settled.status === "fulfilled") assert.sameValue(settled.value, expected[i].value, prefix + "value");
    else assert.sameValue(settled.reason, expected[i].reason, prefix + "reason");
  });
}
"#;

const ASYNC_HELPERS_JS: &str = r#"
function asyncTest(testFunc) {
  if (typeof testFunc !== "function") { $DONE(new Test262Error("asyncTest called with non-function argument")); return; }
  try {
    testFunc().then(function () { $DONE(); }, function (error) { $DONE(error); });
  } catch (syncError) {
    $DONE(syncError);
  }
}
assert.throwsAsync = function (expectedErrorConstructor, func, message) {
  return new Promise(function (resolve) {
    var fail = function (detail) { throw new Test262Error((message === undefined ? "" : message + " ") + detail); };
    var res;
    try { res = func(); } catch (thrown) { fail("Expected a promise, got a synchronous throw"); }
    if (res === null || typeof res !== "object" || typeof res.then !== "function") fail("Expected a thenable");
    res.then(function () { fail("Expected a " + expectedErrorConstructor.name + " rejection"); }, function (thrown) {
      if (typeof thrown !== "object" || thrown === null) fail("Thrown value was not an object!");
      if (thrown.constructor !== expectedErrorConstructor) fail("Expected a " + expectedErrorConstructor.name + " but got a " + (thrown.constructor ? thrown.constructor.name : "Object"));
    }).then(resolve);
  });
};
"#;

/// The built-in prelude for a `harness/` file, or `None` for one this
/// runner does not ship. `doneprintHandle.js` is empty: `$DONE` is native.
pub fn builtin_harness(name: &str) -> Option<&'static str> {
    Some(match name {
        "sta.js" => STA_JS,
        "assert.js" => ASSERT_JS,
        "compareArray.js" => COMPARE_ARRAY_JS,
        "propertyHelper.js" => PROPERTY_HELPER_JS,
        "deepEqual.js" => DEEP_EQUAL_JS,
        "fnGlobalObject.js" => FN_GLOBAL_OBJECT_JS,
        "isConstructor.js" => IS_CONSTRUCTOR_JS,
        "nans.js" => NANS_JS,
        "promiseHelper.js" => PROMISE_HELPER_JS,
        "asyncHelpers.js" => ASYNC_HELPERS_JS,
        "doneprintHandle.js" => "",
        _ => return None,
    })
}

/// Reads `<root>/harness/<name>` for every name once, before the workers
/// start. Missing files are left out; the built-in prelude stands in.
pub fn load_disk_harness(root: &Path, names: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for name in names {
        // `$DONE` stays native: the disk version would replace it.
        if name == "doneprintHandle.js" || name.contains("..") || out.contains_key(name) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(root.join("harness").join(name)) {
            out.insert(name.clone(), text);
        }
    }
    out
}

/// What the host saw of one test realm: the `$DONE` calls of an async test,
/// errors thrown by microtasks, and how the module evaluation promise
/// settled. Script holds no reference to it.
#[derive(Default)]
pub struct Test262Host {
    pub done_calls: u32,
    pub done_error: Option<String>,
    pub job_errors: Vec<String>,
    /// `Some(Ok(()))` once fulfilled; `Some(Err((error name, description)))`
    /// once rejected.
    pub module_settled: Option<Result<(), (Option<String>, String)>>,
    /// What `import` and `import()` load in this realm.
    pub loader: super::loader::ModuleLoader,
    /// Multi-agent `$262.agent` pool and host timers when enabled for a case.
    pub(crate) agent: Option<super::agent::AgentState>,
}

impl HostTraceHook for Test262Host {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        if let Some(agent) = &self.agent {
            agent.mark_roots(tracer);
        }
    }
    fn trace_host_object(&mut self, _class_id: HostClassId, _data_id: u64, _tracer: &mut GcTracer<'_>) {}
    fn finalize_host_object(&mut self, _class_id: HostClassId, _data_id: u64) {}
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

pub(crate) fn host<'a>(cx: &'a mut JsContext<'_>) -> Option<&'a mut Test262Host> {
    cx.host.as_mut().and_then(|h| h.as_any_mut()).and_then(|a| a.downcast_mut::<Test262Host>())
}

/// `String(v)`, or a placeholder when that throws.
pub(crate) fn describe(cx: &mut JsContext<'_>, v: JsValue) -> String {
    if let Some(sym) = v.as_sym() {
        return format!("Symbol({})", cx.vm.atoms.symbol_description(Atom(sym.0)).as_deref().unwrap_or(""));
    }
    cx.to_string(v).map(|s| s.to_string()).unwrap_or_else(|_| "<unprintable value>".to_string())
}

fn arg(args: &[JsValue], i: usize) -> JsValue {
    args.get(i).copied().unwrap_or(JsValue::UNDEFINED)
}

fn done(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let err = arg(args, 0);
    let text = if cx.vm.truthy(err) { Some(describe(cx, err)) } else { None };
    if let Some(h) = host(cx) {
        h.done_calls += 1;
        if h.done_error.is_none() {
            h.done_error = text;
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn print(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let line = args.iter().map(|&v| describe(cx, v)).collect::<Vec<_>>().join(" ");
    cx.vm.console_write("log", &line);
    Ok(JsValue::UNDEFINED)
}

fn eval_script(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let src = cx.to_string(arg(args, 0))?;
    cx.vm.tick()?;
    cx.vm.check_alloc(src.len())?;
    let key = cx.vm.atoms.intern("global");
    let target = this
        .as_obj()
        .and_then(|o| cx.vm.get_own(o, key))
        .and_then(|(s, _)| match s {
            crate::object::SlotValue::Data(v) => v.as_obj(),
            _ => None,
        })
        .unwrap_or(cx.vm.global);
    let target_realm = cx.vm.realm_of_global(target).unwrap_or(cx.vm.current_realm);
    let saved_realm = cx.vm.current_realm;
    cx.vm.switch_realm(target_realm);
    let result = (|| {
        let f = crate::compile_script_closure(cx.vm, &src, "<evalScript>")?;
        cx.call(JsValue::from_obj(f), JsValue::from_obj(target), &[])
    })();
    cx.vm.switch_realm(saved_realm);
    result
}

fn create_realm(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    let global = cx.vm.create_realm();
    cx.root(JsValue::from_obj(global));
    let obj = make_262_object(cx.vm, global, false);
    let key = cx.vm.atoms.intern("$262");
    cx.vm.define_value(global, key, JsValue::from_obj(obj), PropFlags::HIDDEN);
    Ok(JsValue::from_obj(obj))
}

fn gc(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    cx.collect_garbage();
    Ok(JsValue::UNDEFINED)
}

fn detach_array_buffer(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    match arg(args, 0).as_obj() {
        Some(o) if crate::detach_buffer(cx.vm, o) => Ok(JsValue::NULL),
        _ => Err(cx.vm.type_error("detachArrayBuffer: not a detachable ArrayBuffer")),
    }
}

pub(crate) fn module_fulfilled(cx: &mut JsContext<'_>, _this: JsValue, _args: &[JsValue]) -> Result<JsValue, JsException> {
    if let Some(h) = host(cx) {
        h.module_settled = Some(Ok(()));
    }
    Ok(JsValue::UNDEFINED)
}

pub(crate) fn module_rejected(cx: &mut JsContext<'_>, _this: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
    let reason = arg(args, 0);
    let name = crate::error_name_of(cx, reason);
    let text = describe(cx, reason);
    if let Some(h) = host(cx) {
        h.module_settled = Some(Err((name, text)));
    }
    Ok(JsValue::UNDEFINED)
}

fn make_262_object(vm: &mut crate::vm::Vm, global: crate::value::ObjId, with_agent: bool) -> crate::value::ObjId {
    let obj = vm.new_object();
    let key = vm.atoms.intern("global");
    vm.define_value(obj, key, JsValue::from_obj(global), PropFlags::HIDDEN);
    let fns: [(&str, u16, crate::vm::NativeCallback); 4] = [
        ("evalScript", 1, eval_script),
        ("gc", 0, gc),
        ("detachArrayBuffer", 1, detach_array_buffer),
        ("createRealm", 0, create_realm),
    ];
    for (name, length, f) in fns {
        let func = vm.new_native_fn(name, length, f, false);
        let key = vm.atoms.intern(name);
        vm.define_value(obj, key, JsValue::from_obj(func), PropFlags::HIDDEN);
    }
    let dda = vm.alloc_object(Some(vm.realm.object_proto), crate::object::ObjectKind::HtmlDda);
    let dda_key = vm.atoms.intern("IsHTMLDDA");
    vm.define_value(obj, dda_key, JsValue::from_obj(dda), PropFlags::HIDDEN);
    let realm_id = vm.realm_of_global(global).unwrap_or(vm.current_realm);
    let ams = vm.realm_ref(realm_id).abstract_module_source_ctor;
    let ams_key = vm.atoms.intern("AbstractModuleSource");
    vm.define_value(obj, ams_key, JsValue::from_obj(ams), PropFlags::HIDDEN);
    if with_agent {
        super::agent::install_agent_object(vm, obj, true);
    }
    obj
}

/// Installs `$262` (`global`, `evalScript`, `gc`, `detachArrayBuffer`,
/// `createRealm`), the native `$DONE` and `print` on the realm's global object.
pub fn install_test262_host(rt: &mut JsRuntime) {
    install_test262_host_for(rt, true, false);
}

/// Installs the Test262 host globals, exposing `$DONE` only when `is_async`
/// and `$262.agent` / `setTimeout` when `with_agent`.
pub(crate) fn install_test262_host_for(rt: &mut JsRuntime, is_async: bool, with_agent: bool) {
    let vm = &mut rt.vm;
    let global = vm.global;
    let obj = make_262_object(vm, global, with_agent);
    let key = vm.atoms.intern("$262");
    vm.define_value(global, key, JsValue::from_obj(obj), PropFlags::HIDDEN);
    if is_async {
        let func = vm.new_native_fn("$DONE", 1, done, false);
        let key = vm.atoms.intern("$DONE");
        vm.define_value(global, key, JsValue::from_obj(func), PropFlags::HIDDEN);
    }
    let func = vm.new_native_fn("print", 1, print, false);
    let key = vm.atoms.intern("print");
    vm.define_value(global, key, JsValue::from_obj(func), PropFlags::HIDDEN);
    vm.charge_atoms();
}
