#![forbid(unsafe_code)]

//! Built-in stand-ins for the WPT harness scripts. They keep the upstream
//! API (`test`, `async_test`, `promise_test`, the `assert_*` family,
//! `checkLayout`, `test_valid_value`, ...) and report through the same
//! completion callbacks, so `testharnessreport.js` reads both these and the
//! real `testharness.js` the same way. They are a small fraction of the size
//! of upstream's, which every scripted test would otherwise parse.

/// Always served: posts the results as one console line for the runner.
pub const REPORT_PREFIX: &str = "__WPT_REPORT__:";

/// The built-in harness's timeout, which the runner calls when a page runs
/// out of time: it reports the subtests that finished and times out the rest
/// (true when it reported).
pub const HARNESS_TIMEOUT_FN: &str = "__wptHarnessTimeout";

const TESTHARNESSREPORT_JS: &str = r#"add_completion_callback(function (tests, status) {
  var out = { status: status.status, message: status.message || null, tests: [] };
  for (var i = 0; i < tests.length; i++) {
    var t = tests[i];
    out.tests.push({ name: String(t.name), status: t.status, message: t.message == null ? null : String(t.message) });
  }
  console.log("__WPT_REPORT__:" + JSON.stringify(out));
});
"#;

const TESTHARNESS_JS: &str = r#"(function (global) {
  var tests = [], completions = [], pending = 0, loaded = false, finished = false;
  var explicit = false, explicitDone = false, harness = { status: 0, message: null };
  var promiseChain = Promise.resolve(), fileTest = null, singleTestNeedsTitle = false;
  function AssertionError(message) { this.message = message; }
  AssertionError.prototype.name = "AssertionError";
  AssertionError.prototype.toString = function () { return this.message; };
  function format_value(v) {
    if (typeof v === "string") return JSON.stringify(v);
    if (v === 0 && 1 / v < 0) return "-0";
    if (Array.isArray(v)) return "[" + v.map(format_value).join(", ") + "]";
    try { return String(v); } catch (e) { return "[object]"; }
  }
  function same_value(a, b) {
    if (typeof a !== typeof b) return false;
    if (typeof a === "number") {
      if (a !== a && b !== b) return true;
      if (a === 0 && b === 0) return 1 / a === 1 / b;
    }
    return a === b;
  }
  function fail(name, description, message) {
    throw new AssertionError(name + ": " + (description ? description + " " : "") + message);
  }
  function finish_single_test_title() {
    if (fileTest && singleTestNeedsTitle) {
      fileTest.name = document.title || (global.location && global.location.pathname) || "Untitled";
      singleTestNeedsTitle = !document.title && !loaded;
    }
  }
  function maybe_complete() {
    if (finished || pending > 0 || (singleTestNeedsTitle && !loaded)) return;
    if (explicit ? !explicitDone : !loaded) return;
    // As upstream: a page without tests yet is not done at its load event; a later
    // `onload="checkLayout(...)"` or timer still adds them.
    if (tests.length === 0 && !explicitDone) return;
    complete();
  }
  function complete() {
    finish_single_test_title();
    finished = true;
    var out = tests.map(function (t) { return { name: t.name, status: t.status === null ? 3 : t.status, message: t.message }; });
    completions.forEach(function (cb) { try { cb(out, harness); } catch (e) {} });
  }
  // As upstream's harness timeout: tests still open time out (status 2), and so does the harness.
  global.__wptHarnessTimeout = function () {
    if (finished || tests.length === 0) return false;
    tests.forEach(function (t) { if (t.status === null) { t.status = 2; t.message = "Test timed out"; } });
    harness = { status: 2, message: "Test timed out" };
    complete();
    return true;
  };
  function Test(name, properties) {
    if (fileTest) throw new Error("Cannot add a subtest in single_test mode");
    this.name = name; this.properties = properties || {}; this.status = null; this.message = null; this.cleanups = []; this.closed = false; this.on_close = null;
    // As upstream: a harness that already reported takes no more tests.
    if (!finished) tests.push(this);
    pending++;
  }
  Test.prototype.step = function (f, thisObj) {
    if (this.status !== null) return undefined;
    try { return f.apply(thisObj === undefined ? this : thisObj, Array.prototype.slice.call(arguments, 2)); }
    catch (e) { this.fail_with(e); }
    return undefined;
  };
  Test.prototype.step_func = function (f, thisObj) {
    var t = this;
    return function () { return t.step.apply(t, [f, thisObj === undefined ? t : thisObj].concat(Array.prototype.slice.call(arguments))); };
  };
  Test.prototype.step_func_done = function (f, thisObj) {
    var t = this;
    return function () { if (f) t.step.apply(t, [f, thisObj === undefined ? t : thisObj].concat(Array.prototype.slice.call(arguments))); t.done(); };
  };
  Test.prototype.unreached_func = function (d) { var t = this; return t.step_func(function () { assert_unreached(d); }); };
  Test.prototype.step_timeout = function (f, ms) { var t = this; return setTimeout(t.step_func(f), ms); };
  Test.prototype.add_cleanup = function (f) { this.cleanups.push(f); };
  Test.prototype.get_signal = function () {
    var c = new AbortController();
    this.add_cleanup(function () { c.abort(); });
    return c.signal;
  };
  Test.prototype.fail_with = function (e) {
    if (this.status !== null) return;
    this.status = 1;
    this.message = e && e.message !== undefined ? String(e.message) : String(e);
    this.close();
  };
  Test.prototype.done = function () { if (this.status === null) this.status = 0; this.close(); };
  Test.prototype.close = function () {
    if (this.closed) return;
    this.closed = true;
    var t = this, waits = [];
    this.cleanups.forEach(function (f) { try { waits.push(f()); } catch (e) {} });
    var end = function () {
      if (t.on_close) t.on_close();
      pending--;
      maybe_complete();
    };
    // As upstream: the test ends once the promises its cleanups return settle.
    waits = waits.filter(function (p) { return p && typeof p.then === "function"; });
    if (waits.length) Promise.allSettled(waits).then(end); else end();
  };
  global.test = function (f, name, properties) {
    var t = new Test(name || "test", properties);
    t.step(f, t, t);
    t.done();
    return t;
  };
  global.async_test = function (f, name, properties) {
    if (typeof f === "string") { properties = name; name = f; f = null; }
    var t = new Test(name || "async test", properties);
    if (f) t.step(f, t, t);
    return t;
  };
  global.promise_test = function (f, name, properties) {
    var t = new Test(name || "promise test", properties);
    // As upstream: the next promise_test starts once this one has a result, even when
    // a step failed while the returned promise never settles.
    promiseChain = promiseChain.then(function () {
      return new Promise(function (next) {
        t.on_close = next;
        var p;
        try { p = f.call(t, t); } catch (e) { p = Promise.reject(e); }
        Promise.resolve(p).then(function () { t.done(); }, function (e) { t.fail_with(e); });
      });
    });
    return t;
  };
  global.promise_setup = function (f, o) {
    if (o && o.explicit_done) explicit = true;
    pending++;
    promiseChain = promiseChain.then(function () { return f(); }).then(
      function () { pending--; maybe_complete(); },
      function (e) { harness = { status: 1, message: String(e) }; complete(); }
    );
  };
  global.generate_tests = function (f, args) {
    args.forEach(function (a) { test(function () { f.apply(null, a.slice(1)); }, a[0]); });
  };
  global.setup = function (a, b) {
    var f = typeof a === "function" ? a : null, o = typeof a === "object" && a ? a : b || {};
    if (o.single_test) {
      if (tests.length) throw new Error("Cannot set single_test after creating a test");
      singleTestNeedsTitle = !document.title;
      fileTest = new Test(document.title || "Untitled");
      var uncaught = function(e) {
        if (fileTest.closed) return;
        explicitDone = true;
        finish_single_test_title();
        fileTest.fail_with(e.error || e.reason || e.message || "Unhandled exception");
      };
      window.addEventListener("error", uncaught);
      window.addEventListener("unhandledrejection", uncaught);
    }
    if (o.explicit_done) explicit = true;
    // As upstream: a setup that throws ends the run at once, with the tests made so far.
    if (f) { try { f(); } catch (e) { harness = { status: 1, message: String(e) }; complete(); } }
  };
  global.done = function () {
    explicitDone = true;
    finish_single_test_title();
    if (fileTest) fileTest.done();
    maybe_complete();
  };
  global.add_completion_callback = function (f) { completions.push(f); };
  global.add_result_callback = function () {};
  global.step_timeout = function (f, ms) { return setTimeout(f, ms); };
  global.format_value = format_value;
  global.on_event = function (o, e, f) { o.addEventListener(e, f, false); };
  global.assert_equals = function (a, e, d) { if (!same_value(a, e)) fail("assert_equals", d, "expected " + format_value(e) + " but got " + format_value(a)); };
  global.assert_not_equals = function (a, e, d) { if (same_value(a, e)) fail("assert_not_equals", d, "got disallowed value " + format_value(a)); };
  global.assert_true = function (a, d) { if (a !== true) fail("assert_true", d, "expected true got " + format_value(a)); };
  global.assert_false = function (a, d) { if (a !== false) fail("assert_false", d, "expected false got " + format_value(a)); };
  global.assert_approx_equals = function (a, e, eps, d) {
    if (typeof a !== "number") fail("assert_approx_equals", d, "expected a number but got a " + typeof a);
    // As upstream: where neither value is finite, they must be equal (Infinity = Infinity, NaN = NaN).
    if (!isFinite(a) && !isFinite(e)) { assert_equals(a, e, d); return; }
    if (!(Math.abs(a - e) <= eps)) fail("assert_approx_equals", d, "expected " + format_value(e) + " +/- " + eps + " but got " + format_value(a));
  };
  global.assert_between_exclusive = function (x, min, max, d) {
    assert_greater_than(x, min, d);
    assert_less_than(x, max, d);
  };
  global.assert_between_inclusive = function (x, min, max, d) {
    if (typeof min !== typeof max) fail("assert_between_inclusive", d, "expected lower (" + typeof min + ") and upper (" + typeof max + ") types to match (test error)");
    if (typeof x !== "number" && typeof x !== "bigint") fail("assert_between_inclusive", d, "expected a number but got a " + typeof x);
    if (typeof x !== typeof min) fail("assert_between_inclusive", d, "expected a " + typeof min + " but got a " + typeof x);
    if (!(x >= min && x <= max)) fail("assert_between_inclusive", d, "expected a number greater than or equal to " + format_value(min) + " and less than or equal to " + format_value(max) + " but got " + format_value(x));
  };
  global.assert_in_array = function (a, list, d) { if (list.indexOf(a) < 0) fail("assert_in_array", d, "value " + format_value(a) + " not in array " + format_value(list)); };
  global.assert_array_equals = function (a, e, d) {
    if (!a || a.length !== e.length) fail("assert_array_equals", d, "lengths differ, expected " + format_value(e) + " got " + format_value(a));
    for (var i = 0; i < e.length; i++) if (!same_value(a[i], e[i])) fail("assert_array_equals", d, "expected " + format_value(e[i]) + " at index " + i + " got " + format_value(a[i]));
  };
  global.assert_array_approx_equals = function (a, e, eps, d) {
    if (!a || a.length !== e.length) fail("assert_array_approx_equals", d, "lengths differ, expected " + format_value(e) + " got " + format_value(a));
    for (var i = 0; i < e.length; i++) {
      if (typeof a[i] !== "number" || !(Math.abs(a[i] - e[i]) <= eps)) {
        fail("assert_array_approx_equals", d, "expected " + format_value(e[i]) + " +/- " + eps + " at index " + i + " got " + format_value(a[i]));
      }
    }
  };
  global.assert_object_equals = function (a, e, d) {
    if (typeof e !== "object" || e === null) { assert_equals(a, e, d); return; }
    if (typeof a !== "object" || a === null) fail("assert_object_equals", d, "expected object got " + format_value(a));
    Object.keys(e).forEach(function (k) { assert_object_equals(a[k], e[k], d); });
    Object.keys(a).forEach(function (k) { if (!(k in e)) fail("assert_object_equals", d, "unexpected property " + k); });
  };
  function compare(name, op) {
    return function (a, b, d) { if (typeof a !== "number" || !op(a, b)) fail(name, d, "got " + format_value(a) + ", bound " + format_value(b)); };
  }
  global.assert_greater_than = compare("assert_greater_than", function (a, b) { return a > b; });
  global.assert_greater_than_equal = compare("assert_greater_than_equal", function (a, b) { return a >= b; });
  global.assert_less_than = compare("assert_less_than", function (a, b) { return a < b; });
  global.assert_less_than_equal = compare("assert_less_than_equal", function (a, b) { return a <= b; });
  global.assert_regexp_match = function (a, re, d) { if (!re.test(a)) fail("assert_regexp_match", d, "expected " + format_value(a) + " to match " + re); };
  global.assert_own_property = function (o, p, d) { if (!o.hasOwnProperty(p)) fail("assert_own_property", d, "expected property " + p + " missing"); };
  global.assert_not_own_property = function (o, p, d) { if (o.hasOwnProperty(p)) fail("assert_not_own_property", d, "unexpected property " + p + " is found on object"); };
  global.assert_class_string = function (o, cls, d) {
    var actual = {}.toString.call(o), expected = "[object " + cls + "]";
    if (!same_value(actual, expected)) fail("assert_class_string", d, "expected " + format_value(expected) + " but got " + format_value(actual));
  };
  function assert_inherits_as(name) {
    return function (o, p, d) {
      if (!((typeof o === "object" && o !== null) || typeof o === "function" || String(o) === "[object HTMLAllCollection]")) fail(name, d, "provided value is not an object");
      if (!("hasOwnProperty" in o)) fail(name, d, "provided value is an object but has no hasOwnProperty method");
      if (o.hasOwnProperty(p)) fail(name, d, "property " + p + " found on object expected in prototype chain");
      if (!(p in o)) fail(name, d, "property " + p + " not found in prototype chain");
    };
  }
  global.assert_inherits = assert_inherits_as("assert_inherits");
  global.assert_idl_attribute = assert_inherits_as("assert_idl_attribute");
  global.assert_readonly = function (o, p, d) {
    if (!(p in o)) fail("assert_readonly", d, "property " + p + " not found");
    var desc;
    while (o && (desc = Object.getOwnPropertyDescriptor(o, p)) === undefined) o = Object.getPrototypeOf(o);
    if (desc === undefined) fail("assert_readonly", d, "could not find a descriptor for property " + p);
    if (desc.hasOwnProperty("value")) {
      if (desc.writable !== false) fail("assert_readonly", d, "descriptor [[Writable]] expected false got " + format_value(desc.writable));
    } else if (desc.hasOwnProperty("get") || desc.hasOwnProperty("set")) {
      if (desc.set !== undefined) fail("assert_readonly", d, "property " + p + " is an accessor property with a [[Set]] attribute, cannot test readonly-ness");
    } else {
      fail("assert_readonly", d, "Object.getOwnPropertyDescriptor must return a fully populated property descriptor");
    }
  };
  global.assert_implements = function (c, d) { if (!c) fail("assert_implements", d, "not implemented"); };
  global.assert_implements_optional = global.assert_implements;
  global.assert_unreached = function (d) { fail("assert_unreached", d, "reached unreachable code"); };
  function throws_js(ctor, f, d, name) {
    try { f.call(this); } catch (e) {
      if (e instanceof AssertionError) throw e;
      if (typeof e !== "object" || e === null) fail(name, d, "threw " + format_value(e) + " with type " + typeof e + ", not an object");
      if (typeof ctor !== "function") fail(name, d, format_value(ctor) + " is not a constructor");
      var base = ctor;
      while (base && !(typeof base === "function" && base.name === "Error")) base = Object.getPrototypeOf(base);
      if (base == null) fail(name, d, format_value(ctor) + " is not an Error subtype");
      if (e.constructor !== ctor || e.name !== ctor.name) fail(name, d, "threw " + format_value(e) + " (" + e.name + ") expected instance of " + ctor.name);
      return;
    }
    fail(name, d, "function did not throw");
  }
  global.assert_throws_js = function (ctor, f, d) { throws_js(ctor, f, d, "assert_throws_js"); };
  var dom_codes = { IndexSizeError: 1, HierarchyRequestError: 3, WrongDocumentError: 4, InvalidCharacterError: 5,
    NoModificationAllowedError: 7, NotFoundError: 8, NotSupportedError: 9, InUseAttributeError: 10, InvalidStateError: 11,
    SyntaxError: 12, InvalidModificationError: 13, NamespaceError: 14, InvalidAccessError: 15, TypeMismatchError: 17,
    SecurityError: 18, NetworkError: 19, AbortError: 20, URLMismatchError: 21, TimeoutError: 23, InvalidNodeTypeError: 24,
    DataCloneError: 25, EncodingError: 0, NotReadableError: 0, UnknownError: 0, ConstraintError: 0, DataError: 0,
    TransactionInactiveError: 0, ReadOnlyError: 0, VersionError: 0, OperationError: 0, NotAllowedError: 0, OptOutError: 0 };
  var dom_legacy_names = { INDEX_SIZE_ERR: "IndexSizeError", HIERARCHY_REQUEST_ERR: "HierarchyRequestError",
    WRONG_DOCUMENT_ERR: "WrongDocumentError", INVALID_CHARACTER_ERR: "InvalidCharacterError",
    NO_MODIFICATION_ALLOWED_ERR: "NoModificationAllowedError", NOT_FOUND_ERR: "NotFoundError",
    NOT_SUPPORTED_ERR: "NotSupportedError", INUSE_ATTRIBUTE_ERR: "InUseAttributeError", INVALID_STATE_ERR: "InvalidStateError",
    SYNTAX_ERR: "SyntaxError", INVALID_MODIFICATION_ERR: "InvalidModificationError", NAMESPACE_ERR: "NamespaceError",
    INVALID_ACCESS_ERR: "InvalidAccessError", TYPE_MISMATCH_ERR: "TypeMismatchError", SECURITY_ERR: "SecurityError",
    NETWORK_ERR: "NetworkError", ABORT_ERR: "AbortError", URL_MISMATCH_ERR: "URLMismatchError", TIMEOUT_ERR: "TimeoutError",
    INVALID_NODE_TYPE_ERR: "InvalidNodeTypeError", DATA_CLONE_ERR: "DataCloneError" };
  function throws_dom(type, f, d, name) {
    var expected = type;
    if (typeof type === "number") {
      expected = Object.keys(dom_codes).filter(function (k) { return type > 0 && dom_codes[k] === type; })[0];
      if (!expected) throw new AssertionError("Test bug: unrecognized DOMException code " + format_value(type) + " passed to " + name + "()");
    } else if (typeof type === "string") {
      if (type in dom_legacy_names) expected = dom_legacy_names[type];
      if (!(expected in dom_codes)) throw new AssertionError("Test bug: unrecognized DOMException code name or name " + format_value(type) + " passed to " + name + "()");
    } else {
      fail(name, d, format_value(type) + " is not a number or string");
    }
    try { f.call(this); } catch (e) {
      if (e instanceof AssertionError) throw e;
      if (!e || e.name !== expected) fail(name, d, "expected " + expected + " got " + format_value(e && e.name));
      return;
    }
    fail(name, d, "function did not throw");
  }
  // Both take an optional DOMException constructor from another global before the function.
  function dom_args(a, b, c) { return a && a.name === "DOMException" ? [b, c] : [a, b]; }
  global.assert_throws_dom = function (type, a, b, c) { var r = dom_args(a, b, c); throws_dom(type, r[0], r[1], "assert_throws_dom"); };
  function throws_exactly(exception, f, d, name) {
    try { f.call(this); } catch (e) {
      if (e instanceof AssertionError) throw e;
      if (!same_value(e, exception)) fail(name, d, "threw " + format_value(e) + " but we expected it to throw " + format_value(exception));
      return;
    }
    fail(name, d, "function did not throw");
  }
  global.assert_throws_exactly = function (exception, f, d) { throws_exactly(exception, f, d, "assert_throws_exactly"); };
  global.assert_any = function (assert_func, actual, expected_array) {
    var rest = Array.prototype.slice.call(arguments, 3), errors = [], passed = false;
    expected_array.forEach(function (expected) {
      try { assert_func.apply(this, [actual, expected].concat(rest)); passed = true; }
      catch (e) { errors.push(e.message); }
    });
    if (!passed) throw new AssertionError(errors.join("\n\n"));
  };
  function rejects(t, promise, d, check) {
    return new Promise(promise.then.bind(promise))
      .then(t.unreached_func("Should have rejected: " + d))
      .catch(function (e) { check(function () { throw e; }); });
  }
  global.promise_rejects_js = function (t, ctor, promise, d) {
    return rejects(t, promise, d, function (f) { throws_js(ctor, f, d, "promise_rejects_js"); });
  };
  global.promise_rejects_dom = function (t, type, a, b, c) {
    var r = dom_args(a, b, c);
    return rejects(t, r[0], r[1], function (f) { throws_dom(type, f, r[1], "promise_rejects_dom"); });
  };
  global.promise_rejects_exactly = function (t, exception, promise, d) {
    return rejects(t, promise, d, function (f) { throws_exactly(exception, f, d, "promise_rejects_exactly"); });
  };
  global.EventWatcher = function (t, node, types, timeoutPromise) {
    if (typeof types === "string") types = [types];
    var waitingFor = null, recorded = null;
    var handler = t.step_func(function (evt) {
      assert_true(!!waitingFor, "Not expecting event, but got " + evt.type + " event");
      assert_equals(evt.type, waitingFor.types[0], "Expected " + waitingFor.types[0] + " event, but got " + evt.type + " event instead");
      if (Array.isArray(recorded)) recorded.push(evt);
      if (waitingFor.types.length > 1) { waitingFor.types.shift(); return; }
      var resolve = waitingFor.resolve, result = recorded || evt;
      waitingFor = null; recorded = null;
      resolve(result);
    });
    types.forEach(function (type) { node.addEventListener(type, handler, false); });
    this.wait_for = function (wanted, options) {
      if (waitingFor) return Promise.reject("Already waiting for an event or events");
      if (typeof wanted === "string") wanted = [wanted];
      if (options && options.record === "all") recorded = [];
      return new Promise(function (resolve, reject) {
        var timeout = t.step_func(function () {
          if (!waitingFor || waitingFor.resolve !== resolve) return;
          assert_true(waitingFor.types.length === 0, "Timed out waiting for " + waitingFor.types.join(", "));
          var result = recorded;
          recorded = null; waitingFor = null;
          resolve(result);
        });
        if (timeoutPromise) timeoutPromise().then(timeout);
        waitingFor = { types: wanted, resolve: resolve, reject: reject };
      });
    };
    this.stop_watching = function () {
      types.forEach(function (type) { node.removeEventListener(type, handler, false); });
    };
    t.add_cleanup(this.stop_watching);
    return this;
  };
  global.AssertionError = AssertionError;
  if (typeof window === "undefined") {
    explicit = true;
    global.add_completion_callback(function (tests, status) {
      global.postMessage({__wptReport: {tests: tests, status: status.status, message: status.message}});
    });
    return;
  }
  window.addEventListener("load", function () {
    loaded = true;
    finish_single_test_title();
    if (fileTest && !explicit && !fileTest.closed) fileTest.done();
    setTimeout(maybe_complete, 0);
  });
})(this);
"#;

const CHECK_LAYOUT_JS: &str = r#"(function (global) {
  function attr(node, name) { return node.getAttribute ? node.getAttribute(name) : null; }
  function check(node, out) {
    if (!node.getAttribute) return false;
    var ts = attr(node, "data-tolerance"), any = false;
    if (ts === null) ts = attr(node, "data-subpixel-tolerance");
    var tol = ts === null ? NaN : parseFloat(ts), exact = !(tol >= 0);
    function num(name, actual) {
      var v = attr(node, name);
      if (v === null) return;
      any = true;
      var d = Math.abs(actual() - parseFloat(v));
      if (isNaN(v) || isNaN(d) || (exact ? d >= 1 : d > tol)) out.push(name + ": expected " + v + " but got " + actual());
    }
    function px(name, prop) {
      num(name, function () { return parseFloat(getComputedStyle(node)[prop]); });
    }
    var cs = function () { return node.getBoundingClientRect(); };
    num("data-expected-width", function () { return node.offsetWidth; });
    num("data-expected-height", function () { return node.offsetHeight; });
    num("data-offset-x", function () { return node.offsetLeft; });
    num("data-offset-y", function () { return node.offsetTop; });
    num("data-expected-client-width", function () { return node.clientWidth; });
    num("data-expected-client-height", function () { return node.clientHeight; });
    num("data-expected-scroll-width", function () { return node.scrollWidth; });
    num("data-expected-scroll-height", function () { return node.scrollHeight; });
    num("data-total-x", function () { return node.offsetLeft + node.clientLeft; });
    num("data-total-y", function () { return node.offsetTop + node.clientTop; });
    num("data-expected-bounding-client-rect-width", function () { return cs().width; });
    num("data-expected-bounding-client-rect-height", function () { return cs().height; });
    num("data-expected-bbox-width", function () { return cs().width; });
    num("data-expected-bbox-height", function () { return cs().height; });
    num("data-expected-bbox-left", function () { return cs().left; });
    num("data-expected-bbox-top", function () { return cs().top; });
    num("data-expected-bbox-right", function () { return cs().right; });
    num("data-expected-bbox-bottom", function () { return cs().bottom; });
    ["top", "right", "bottom", "left"].forEach(function (s) {
      var cap = s.charAt(0).toUpperCase() + s.slice(1);
      px("data-expected-padding-" + s, "padding" + cap);
      px("data-expected-margin-" + s, "margin" + cap);
    });
    var display = attr(node, "data-expected-display");
    if (display !== null) {
      any = true;
      var got = getComputedStyle(node).display;
      if (got !== display) out.push("data-expected-display: expected " + display + " but got " + got);
    }
    var ratio = attr(node, "data-aspect-ratio");
    if (ratio !== null) {
      any = true;
      var r = node.offsetWidth / node.offsetHeight;
      if (!(Math.abs(r - parseFloat(ratio)) < 0.01)) out.push("data-aspect-ratio: expected " + ratio + " but got " + r);
    }
    return any;
  }
  function subtree(node, out) {
    var any = check(node, out);
    for (var c = node.firstChild; c; c = c.nextSibling) any = subtree(c, out) || any;
    return any;
  }
  global.checkLayout = function (selectorList, callDone) {
    setup({ explicit_done: true });
    var nodes = Array.prototype.slice.call(document.querySelectorAll(selectorList));
    var checkedLayout = false;
    nodes.forEach(function (node, i) {
      test(function () {
        var out = [];
        if (node.parentNode) checkedLayout = check(node.parentNode, out) || checkedLayout;
        checkedLayout = subtree(node, out) || checkedLayout;
        assert_equals(out.join("; "), "", "layout");
      }, selectorList + " " + (i + 1));
    });
    if (nodes.length === 0) test(function () { assert_unreached("no nodes match " + selectorList); }, selectorList);
    if (callDone !== false) done();
  };
})(this);
"#;

const PARSING_TESTCOMMON_JS: &str = r#"function test_valid_value(property, value, serialized, options) {
  if (arguments.length < 3) serialized = value;
  test(function () {
    var div = document.getElementById("target") || document.createElement("div");
    div.style[property] = "";
    div.style[property] = value;
    var read = div.style.getPropertyValue(property);
    assert_not_equals(read, "", "property should be set");
    if (options && options.comparisonFunction) options.comparisonFunction(read, serialized);
    else if (Array.isArray(serialized)) assert_in_array(read, serialized, "serialization should be sound");
    else assert_equals(read, serialized, "serialization should be canonical");
    div.style[property] = read;
    assert_equals(div.style.getPropertyValue(property), read, "serialization should round-trip");
  }, "e.style['" + property + "'] = " + JSON.stringify(value) + " should set the property value");
}
function test_invalid_value(property, value) {
  test(function () {
    var div = document.getElementById("target") || document.createElement("div");
    div.style[property] = "";
    div.style[property] = value;
    assert_equals(div.style.getPropertyValue(property), "");
  }, "e.style['" + property + "'] = " + JSON.stringify(value) + " should not set the property value");
}
function detachedStyleSheet() {
  var style = document.createElement("style");
  document.head.appendChild(style);
  var sheet = style.sheet;
  style.remove();
  return sheet;
}
function assertRuleRoundTrip(rule, expected, selector) {
  var sheet = detachedStyleSheet(), rules = sheet.cssRules;
  assert_equals(rules.length, 0);
  sheet.insertRule(rule);
  assert_equals(rules.length, 1);
  var key = selector ? "selectorText" : "cssText";
  var serialization = rules[0][key];
  if (Array.isArray(expected)) assert_in_array(serialization, expected);
  else assert_equals(serialization, expected);
  sheet.deleteRule(0);
  assert_equals(rules.length, 0);
  sheet.insertRule(serialization + (selector ? "{}" : ""));
  assert_equals(rules.length, 1);
  assert_equals(rules[0][key], serialization);
}
function test_valid_rule(rule, serialized) {
  test(function() { assertRuleRoundTrip(rule, serialized === undefined ? rule : serialized, false); },
       rule + " should be a valid rule");
}
function test_invalid_rule(rule) {
  test(function() {
    var sheet = detachedStyleSheet();
    assert_throws_dom("SyntaxError", function() { sheet.insertRule(rule); });
  }, rule + " should be an invalid rule");
}
function test_valid_selector(selector, serialized, options) {
  test(function() {
    document.querySelector(selector);
    assertRuleRoundTrip(selector + "{}", serialized === undefined ? selector : serialized, true);
    assert_equals(CSS.supports("selector(" + selector + ")"), !(options && options.onlyWhenForgiving));
  }, JSON.stringify(selector) + " should be a valid selector");
}
function test_invalid_selector(selector) {
  test(function() {
    var sheet = detachedStyleSheet();
    assert_throws_dom("SyntaxError", function() { document.querySelector(selector); });
    assert_throws_dom("SyntaxError", function() { sheet.insertRule(selector + "{}"); });
  }, JSON.stringify(selector) + " should be an invalid selector");
}
"#;

const COMPUTED_TESTCOMMON_JS: &str = r#"function test_computed_value(property, specified, computed, titleExtra, options) {
  if (!computed) computed = specified;
  options = options || {};
  test(function () {
    var target = document.getElementById("target");
    assert_true(property in getComputedStyle(target), property + " doesn't seem to be supported in the computed style");
    assert_true(CSS.supports(property, specified), "'" + specified + "' is a supported value for " + property + ".");
    target.style[property] = "";
    target.style[property] = specified;
    var read = getComputedStyle(target)[property];
    if (options.comparisonFunction) options.comparisonFunction(read, computed);
    else if (Array.isArray(computed)) assert_in_array(read, computed);
    else assert_equals(read, computed);
    if (read !== specified) {
      target.style[property] = "";
      target.style[property] = read;
      assert_equals(getComputedStyle(target)[property], read, "computed value should round-trip");
    }
  }, "Property " + property + " value '" + specified + "'" + (titleExtra ? " " + titleExtra : ""));
}
function test_pseudo_computed_value(pseudo, property, specified, computed, titleExtra) {
  if (!computed) computed = specified;
  test(function () {
    assert_true(/^::\w+$/.test(pseudo), pseudo + " doesn't seem to be a pseudo-element");
    var sheet = document.createElement("style"), target = document.getElementById("target");
    document.documentElement.appendChild(sheet);
    try {
      sheet.sheet.insertRule('#target' + pseudo + '{}');
      var style = sheet.sheet.cssRules[0].style, read = function () { return getComputedStyle(target, pseudo)[property]; };
      assert_true(property in getComputedStyle(target, pseudo), property + " doesn't seem to be supported in the computed style");
      assert_true(CSS.supports(property, specified), "'" + specified + "' is a supported value for " + property + ".");
      style[property] = specified;
      var value = read();
      if (Array.isArray(computed)) assert_in_array(value, computed);
      else assert_equals(value, computed);
      if (value !== specified) {
        style[property] = "";
        style[property] = value;
        assert_equals(read(), value, "computed value should round-trip");
      }
    } finally {
      sheet.remove();
    }
  }, "Property " + property + " value '" + specified + "' in " + pseudo + (titleExtra ? " " + titleExtra : ""));
}
function testTransformValuesCloseTo(specified, epsilon, expected, description) {
  test(function() {
    var target = document.getElementById("target");
    function matrix(value) {
      target.style.transform = value;
      return getComputedStyle(target).transform.replace("matrix(", "").replace(")", "").split(",").map(parseFloat);
    }
    target.style.transform = "initial";
    assert_array_approx_equals(matrix(specified), matrix(expected), epsilon);
  }, description || "Property " + specified + " value expected same with " + expected + " in +/-" + epsilon);
}
"#;

const SHORTHAND_TESTCOMMON_JS: &str = r#"function test_shorthand_value(property, value, longhands) {
  Object.keys(longhands).sort().forEach(function (longhand) {
    test(function () {
      var div = document.getElementById("target") || document.createElement("div");
      div.style[property] = "";
      try {
        div.style[property] = value;
        var read = div.style[longhand];
        assert_equals(read, longhands[longhand], longhand + " should be canonical");
        div.style[longhand] = "";
        div.style[longhand] = read;
        assert_equals(div.style[longhand], read, "serialization should round-trip");
      } finally {
        div.style[property] = "";
      }
    }, "e.style['" + property + "'] = " + JSON.stringify(value) + " should set " + longhand);
  });
}
function is_property_in_longhands(t, name) {
  var e = document.createElement("div");
  document.body.appendChild(e);
  t.add_cleanup(function() { e.remove(); });
  return Array.from(getComputedStyle(e)).includes(name);
}
function test_is_legacy_name_alias(oldName, newName) {
  test(function(t) {
    var a = document.createElement("div").style;
    a.setProperty(oldName, "inherit");
    assert_equals(a.getPropertyValue(oldName), "inherit");
    assert_equals(a.getPropertyValue(newName), "inherit");
    assert_equals(a.cssText, newName + ": inherit;");
    var b = document.createElement("div").style;
    b.setProperty(oldName, "var(--v)");
    assert_equals(b.getPropertyValue(newName), "var(--v)");
    var c = document.createElement("div").style;
    c.setProperty(newName, "var(--w)");
    assert_equals(c.getPropertyValue(oldName), "var(--w)");
    assert_false(is_property_in_longhands(t, oldName));
  }, oldName + " is a legacy name alias for " + newName);
}
"#;

/// The engine measures and draws Ahem natively; the stylesheet only has to exist.
const AHEM_CSS: &str = "/* Ahem is built into the conformance runner. */\n";

/// The upstream server's alias for the parser bundled with the checkout.
pub const WEBIDL_PARSER: &str = "resources/WebIDLParser.js";
pub const WEBIDL_BUNDLE: &str = "resources/webidl2/lib/webidl2.js";

/// Files the runner always serves itself.
pub fn always(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "resources/testharnessreport.js" => Some((TESTHARNESSREPORT_JS, "text/javascript")),
        "resources/testdriver-vendor.js" => Some((crate::testdriver::VENDOR, "text/javascript")),
        "fonts/ahem.css" => Some((AHEM_CSS, "text/css")),
        _ => None,
    }
}

const GREEN_SQUARE_XHT: &str = r#"<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "http://www.w3.org/TR/xhtml1/DTD/xhtml1-strict.dtd">
<html xmlns="http://www.w3.org/1999/xhtml">
 <head>
  <title>CSS Reftest Reference</title>
  <style type="text/css"><![CDATA[
  div
  {
  background-color: green;
  height: 100px;
  width: 100px;
  }
  ]]></style>
 </head>
 <body>
  <p>Test passes if there is a filled green square and <strong>no red</strong>.</p>
  <div></div>
 </body>
</html>
"#;
/// A reference page of a sentence and a green square of `$side` pixels.
/// Opt-in (`--body-onload-stand-in`), for measuring layout behind an engine gap: a page's
/// `<body onload="...">` is the window's load handler (HTML, window-reflecting body
/// handlers). Where the engine leaves `window.onload` unset, this runs the attribute at
/// the load event; where the engine sets it, this does nothing.
pub const BODY_ONLOAD_STAND_IN_JS: &str = r#"
window.addEventListener("load", function (event) {
  var body = document.body;
  if (window.onload || !body || !body.hasAttribute("onload")) return;
  var handler = typeof body.onload === "function" ? body.onload : new Function("event", body.getAttribute("onload"));
  handler.call(window, event);
});
"#;

macro_rules! green_square {
    ($side:literal, $sentence:literal) => {
        concat!("<!DOCTYPE html>\n<title>CSS Reftest Reference</title>\n<style>div { background-color: green; height: ", $side,
            "px; width: ", $side, "px; }</style>\n<p>", $sentence, "</p>\n<div></div>\n")
    };
}
const BLANK_HTML: &str = "<!DOCTYPE html>\n<title>CSS Reftest Reference</title>\n";

/// The references in `css/reference/` that tests of every module link. A checkout of only
/// some modules has no such folder; these stand in for the five that most tests name, and
/// only when the checkout has no file at the path. The first is the page the modules'
/// own `reference/` folders hold; the others show the sentence that their tests show.
pub fn shared_reference(path: &str) -> Option<(&'static str, &'static str)> {
    let html = match path {
        "css/reference/ref-filled-green-100px-square.xht" => GREEN_SQUARE_XHT,
        "css/reference/ref-filled-green-100px-square-only.html" => green_square!("100", "Test passes if there is a filled green square."),
        "css/reference/ref-filled-green-200px-square.html" => green_square!("200", "Test passes if there is a filled green square and <strong>no red</strong>."),
        "css/reference/ref-filled-green-300px-square.html" => green_square!("300", "Test passes if there is a filled green square and <strong>no red</strong>."),
        "css/reference/blank.html" => BLANK_HTML,
        _ => return None,
    };
    Some((html, "text/html; charset=utf-8"))
}

/// The fast stand-ins for the upstream harness scripts.
pub fn fast(path: &str) -> Option<(&'static str, &'static str)> {
    let js = match path {
        "resources/testharness.js" => TESTHARNESS_JS,
        "resources/check-layout-th.js" => CHECK_LAYOUT_JS,
        "css/support/parsing-testcommon.js" => PARSING_TESTCOMMON_JS,
        "css/support/computed-testcommon.js" => COMPUTED_TESTCOMMON_JS,
        "css/support/shorthand-testcommon.js" => SHORTHAND_TESTCOMMON_JS,
        _ => return None,
    };
    Some((js, "text/javascript"))
}

/// Animation support for partial WPT checkouts. Each library exposes the same
/// helpers whether it is the first or the only support script on a page.
pub fn missing_fallback(path: &str) -> Option<(&'static str, &'static str)> {
    macro_rules! with_frames {
        ($helpers:literal) => { concat!(r#"
function waitForAnimationFrames(count, onFrame) {
  return new Promise(function(resolve) {
    if (count <= 0) { resolve(); return; }
    function frame(time) {
      if (onFrame) onFrame(time);
      if (--count <= 0) resolve();
      else requestAnimationFrame(frame);
    }
    requestAnimationFrame(frame);
  });
}
"#, $helpers) };
    }
    let js = match path {
        "service-workers/service-worker/resources/test-helpers.sub.js" => r#"
function with_iframe(url) {
  return new Promise(function(resolve, reject) {
    var frame = document.createElement("iframe");
    frame.onload = function() { resolve(frame); };
    frame.onerror = reject;
    frame.src = url;
    document.body.appendChild(frame);
  });
}
"#,
        "html/resources/common.js" => r#"
var HTML5_ELEMENTS = ("a abbr address area article aside audio b base bdi bdo blockquote body br button " +
  "canvas caption cite code col colgroup command data datalist dd del details dfn dialog div dl dt em embed " +
  "fieldset figcaption figure footer form h1 h2 h3 h4 h5 h6 head header hgroup hr html i iframe img input " +
  "ins kbd keygen label legend li link main map mark menu menuitem meta meter nav noscript object ol optgroup " +
  "option output p param picture pre progress q rp rt ruby s samp script section select slot small source span " +
  "strong style sub summary sup table tbody td template textarea tfoot th thead time title tr track u ul var " +
  "video wbr").split(" ");
var HTML5_VOID_ELEMENTS = "area base br col command embed hr img input keygen link meta param source track wbr".split(" ");
var HTML5_INPUT_TYPES = ("hidden text search tel url email password datetime date month week time datetime-local " +
  "number range color checkbox radio file submit image reset button").split(" ");
function isVoidElement(name) { return HTML5_VOID_ELEMENTS.indexOf(name) >= 0; }
function newHTMLDocument() { return document.implementation.createHTMLDocument("Test Document"); }
function newXHTMLDocument() {
  var ns = "http://www.w3.org/1999/xhtml";
  var doc = document.implementation.createDocument(ns, "html", null);
  doc.documentElement.appendChild(doc.createElementNS(ns, "head"));
  doc.documentElement.appendChild(doc.createElementNS(ns, "body"));
  return doc;
}
// One subtest that runs `body` once `url` has loaded in a frame.
function testInIFrame(url, body, name, properties) {
  var t = async_test(name, properties);
  var frame = document.createElement("iframe");
  t.add_cleanup(function () { frame.remove(); });
  frame.onload = t.step_func_done(function () { body({ iframes: [frame] }); });
  frame.src = url;
  document.body.appendChild(frame);
}
"#,
        "css/mediaqueries/resources/matchmedia-utils.js" => r#"
function query_is_css_parseable(query) {
  var style = document.createElement("style");
  document.head.appendChild(style);
  var sheet = style.sheet;
  try {
    sheet.insertRule("@media " + query + "{}", 0);
    return sheet.cssRules.length == 1 && sheet.cssRules[0].media.mediaText != "not all";
  } finally {
    while (sheet.cssRules.length) sheet.deleteRule(0);
    style.remove();
  }
}
function query_is_js_parseable(query) { return window.matchMedia(query).media == query; }
function query_is_known(query) { return window.matchMedia("(" + query + ") or (not " + query + ")").matches; }
function query_is_unknown(query) { return !query_is_known(query); }
function query_should_be_known(query) {
  test(function () {
    assert_true(query_is_js_parseable(query), "Can parse with JS");
    assert_true(query_is_css_parseable(query), "Can parse with CSS");
    assert_true(query_is_known(query));
  }, "Should be known: '" + query + "'");
}
function query_should_be_unknown(query) {
  test(function () {
    assert_true(query_is_js_parseable(query), "Can parse with JS");
    assert_true(query_is_css_parseable(query), "Can parse with CSS");
    assert_true(query_is_unknown(query));
  }, "Should be unknown: '" + query + "'");
}
function query_should_be_js_parseable(query) {
  test(function () { assert_true(query_is_js_parseable(query)); }, "Should be parseable in JS: '" + query + "'");
}
function query_should_not_be_js_parseable(query) {
  test(function () { assert_false(query_is_js_parseable(query)); }, "Should not be parseable in JS: '" + query + "'");
}
function query_should_be_css_parseable(query) {
  test(function () { assert_true(query_is_css_parseable(query)); }, "Should be parseable in CSS: '" + query + "'");
}
function query_should_not_be_css_parseable(query) {
  test(function () { assert_false(query_is_css_parseable(query)); }, "Should not be parseable in CSS: '" + query + "'");
}
"#,
        "css/css-conditional/container-queries/support/cq-testcommon.js" => r#"
function test_cq_condition_unknown(condition) {
  test(function(t) {
    var container = document.createElement("div");
    container.style.containerType = "size";
    var target = document.createElement("div");
    container.appendChild(target);
    document.body.appendChild(container);
    var style = document.createElement("style");
    document.head.appendChild(style);
    t.add_cleanup(function() { container.remove(); style.remove(); });
    function matches(query) {
      style.textContent = "@container " + query + " { * { --cq-matches: yes } }";
      assert_equals(style.sheet.cssRules.length, 1, "condition parses");
      return getComputedStyle(target).getPropertyValue("--cq-matches").trim() === "yes";
    }
    assert_true(matches("(min-width: 0px)"), "positive control");
    assert_false(matches(condition));
    assert_false(matches("not " + condition));
  }, "Unknown container condition " + condition);
}
"#,
        "web-animations/testcommon.js" => with_frames!(r#"
function waitForNextFrame() { return new Promise(requestAnimationFrame); }
function waitForCompositorReady() { return waitForAnimationFrames(2); }
function runAndWaitForFrameUpdate(callback) {
  return waitForAnimationFrames(1).then(function() {
    callback();
    return waitForAnimationFrames(1);
  });
}
function createDiv(test, attrs) {
  var div = document.createElement('div');
  if (attrs) {
    Object.keys(attrs).forEach(function(key) { div.setAttribute(key, attrs[key]); });
  }
  document.body.appendChild(div);
  if (test) test.add_cleanup(function() { div.remove(); });
  return div;
}
function addStyle(test, rules) {
  var style = document.createElement('style');
  style.textContent = Object.keys(rules || {}).map(function(selector) {
    return selector + ' { ' + rules[selector] + ' }';
  }).join('\n');
  document.head.appendChild(style);
  if (test) test.add_cleanup(function() { style.remove(); });
  return style;
}
"#),
        "web-animations/resources/timing-utils.js" => r#"
function waitForNextFrame() { return new Promise(requestAnimationFrame); }
function waitForAnimationTime(animation, time) {
  return animation.ready.then(function() {
    return new Promise(function(resolve) {
      function checkTime() {
        if (animation.currentTime !== null && animation.currentTime >= time) resolve();
        else requestAnimationFrame(checkTime);
      }
      checkTime();
    });
  });
}
"#,
        "css/css-transitions/support/helper.js" => with_frames!(r#"
function flushComputedStyle(element) { return getComputedStyle(element).width; }
function waitForFrame() { return waitForAnimationFrames(1); }
"#),
        _ => return None,
    };
    Some((js, "text/javascript"))
}

#[cfg(test)]
mod tests {
    use crate::WptFsTransport;
    use std::{collections::HashMap, fs, sync::Arc};

    fn single_test(html: &str) -> crate::WptSubtestResult {
        let path = "t/single.html";
        let html = format!("<!doctype html><script src='/resources/testharness.js'></script>\
            <script src='/resources/testharnessreport.js'></script>{html}");
        let case = crate::case_for(path, &crate::parse_metadata(&html)).unwrap();
        let files = Arc::new(HashMap::from([(path.into(), (html.into_bytes(), "text/html"))]));
        let report = crate::run_wpt_cases(&[case], files, &Default::default());
        let result = &report.results[0];
        assert_eq!(result.subtests.len(), 1, "{result:?}");
        result.subtests[0].clone()
    }

    fn subtests(html: &str) -> Vec<crate::WptSubtestResult> {
        let path = "t/many.html";
        let html = format!("<!doctype html><script src='/resources/testharness.js'></script>\
            <script src='/resources/testharnessreport.js'></script>{html}");
        let case = crate::case_for(path, &crate::parse_metadata(&html)).unwrap();
        let files = Arc::new(HashMap::from([(path.into(), (html.into_bytes(), "text/html"))]));
        crate::run_wpt_cases(&[case], files, &Default::default()).results.remove(0).subtests
    }

    /// Each upstream helper passes on a valid input and fails on an invalid one; the
    /// subtest name says which outcome it expects.
    #[test]
    fn wpt_upstream_assertion_helpers_pass_and_fail() {
        let results = subtests(r#"<div id=d></div><script>
var d = document.getElementById("d");
function Base() {} Base.prototype.inherited = 1;
var own = new Base(); own.mine = 2;
var ro = {}; Object.defineProperty(ro, "fixed", { value: 1, writable: false });
Object.defineProperty(ro, "getter", { get: function () { return 1; } });
var wr = { open: 1 };
function dom(name) { var e = new Error(name); e.name = name; return e; }
test(function () { assert_class_string([], "Array"); assert_class_string(d, "HTMLDivElement"); }, "pass class_string");
test(function () { assert_class_string({}, "Array"); }, "fail class_string");
test(function () { assert_idl_attribute(own, "inherited"); assert_inherits(own, "inherited"); }, "pass idl_attribute");
test(function () { assert_idl_attribute(own, "mine"); }, "fail idl_attribute own");
test(function () { assert_inherits(own, "absent"); }, "fail inherits absent");
test(function () { assert_readonly(ro, "fixed"); assert_readonly(ro, "getter"); }, "pass readonly");
test(function () { assert_readonly(wr, "open"); }, "fail readonly");
test(function () { assert_not_own_property(own, "inherited"); }, "pass not_own_property");
test(function () { assert_not_own_property(own, "mine"); }, "fail not_own_property");
test(function () { assert_between_inclusive(2, 2, 3); }, "pass between_inclusive");
test(function () { assert_between_inclusive(4, 2, 3); }, "fail between_inclusive");
test(function () { assert_approx_equals(Infinity, Infinity, 1); assert_approx_equals(NaN, NaN, 1); assert_approx_equals(1.05, 1, 0.1); }, "pass approx non-finite");
test(function () { assert_approx_equals(Infinity, -Infinity, 1); }, "fail approx infinities");
test(function () { assert_approx_equals(NaN, 1, 1); }, "fail approx NaN");
test(function () { assert_approx_equals("1", 1, 1); }, "fail approx string");
test(function () { assert_throws_js(TypeError, function () { null.x; }); }, "pass throws_js");
test(function () { assert_throws_js(Error, function () { null.x; }); }, "fail throws_js subclass");
test(function () { assert_throws_dom("SYNTAX_ERR", function () { throw dom("SyntaxError"); }); assert_throws_dom(12, function () { throw dom("SyntaxError"); }); }, "pass throws_dom legacy");
test(function () { assert_throws_dom("NotFoundError", function () { throw dom("SyntaxError"); }); }, "fail throws_dom");
test(function () { var x = {}; assert_throws_exactly(x, function () { throw x; }); }, "pass throws_exactly");
test(function () { assert_throws_exactly({}, function () { throw {}; }); }, "fail throws_exactly");
test(function () { assert_any(assert_equals, 2, [1, 2]); }, "pass any");
test(function () { assert_any(assert_equals, 3, [1, 2]); }, "fail any");
promise_test(function (t) { return promise_rejects_js(t, TypeError, Promise.reject(new TypeError("x"))); }, "pass rejects_js");
promise_test(function (t) { return promise_rejects_js(t, TypeError, Promise.resolve(1)); }, "fail rejects_js resolved");
promise_test(function (t) { return promise_rejects_dom(t, "AbortError", Promise.reject(dom("AbortError"))); }, "pass rejects_dom");
promise_test(function (t) { return promise_rejects_dom(t, "AbortError", Promise.reject(dom("SyntaxError"))); }, "fail rejects_dom");
promise_test(function (t) { return promise_rejects_exactly(t, 7, Promise.reject(7)); }, "pass rejects_exactly");
promise_test(function (t) { return promise_rejects_exactly(t, 7, Promise.reject(8)); }, "fail rejects_exactly");
promise_test(function (t) {
  var w = new EventWatcher(t, d, ["a", "b"]);
  var p = w.wait_for(["a", "b"], { record: "all" });
  d.dispatchEvent(new Event("a")); d.dispatchEvent(new Event("b"));
  return p.then(function (evts) { assert_equals(evts.length, 2); });
}, "pass event_watcher");
promise_test(function (t) {
  var w = new EventWatcher(t, d, ["a", "b"]);
  var p = w.wait_for("a");
  d.dispatchEvent(new Event("b"));
  return p;
}, "fail event_watcher order");
</script>"#);
        assert_eq!(results.len(), 31, "{results:#?}");
        for t in &results {
            assert_eq!(t.passed, t.name.starts_with("pass"), "{t:?}");
        }
    }

    #[test]
    fn wpt_single_test_completes_on_load_without_explicit_done() {
        let t = single_test("<title>On load</title><script>setup({single_test:true})</script>");
        assert!(t.passed, "{t:?}");
        assert_eq!(t.name, "On load");
    }

    #[test]
    fn wpt_single_test_captures_title_parsed_after_setup() {
        let setup = "<script>setup({single_test:true})</script><title>Late title</title>";
        let t = single_test(setup);
        assert!(t.passed, "{t:?}");
        assert_eq!(t.name, "Late title");
        let t = single_test(&format!("{setup}<script>assert_true(false)</script>"));
        assert!(!t.passed);
        assert_eq!(t.name, "Late title");
        let t = single_test("<script>setup({single_test:true,explicit_done:true});done()</script><title>After done</title>");
        assert!(t.passed, "{t:?}");
        assert_eq!(t.name, "After done");
    }

    #[test]
    fn webidl_parser_uses_the_checkout_bundle_only_when_missing() {
        let root = std::env::temp_dir().join(format!("wpt-idl-{}", std::process::id()));
        fs::create_dir_all(root.join("resources/webidl2/lib")).unwrap();
        let transport = WptFsTransport::new(Some(&root), Arc::new(HashMap::new()), true);
        let parser = "/resources/WebIDLParser.js?v=1";
        assert!(transport.resolve(parser).is_none());
        fs::write(root.join(super::WEBIDL_BUNDLE), b"bundle").unwrap();
        assert_eq!(transport.resolve(parser).unwrap(), (b"bundle".to_vec(), "text/javascript"));
        fs::write(root.join(super::WEBIDL_PARSER), b"direct").unwrap();
        assert_eq!(transport.resolve(parser).unwrap().0, b"direct");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn animation_support_falls_back_only_for_missing_files() {
        let root = std::env::temp_dir().join(format!("wpt-anim-shims-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let lib = "web-animations/testcommon.js";
        let virtual_lib = "css/css-transitions/support/helper.js";
        let files = HashMap::from([(virtual_lib.into(), (b"virtual".to_vec(), "text/javascript"))]);
        let transport = WptFsTransport::new(Some(&root), Arc::new(files), false);
        assert_eq!(transport.resolve(lib).unwrap().1, "text/javascript");
        assert!(transport.resolve("web-animations/resources/timing-utils.js").is_some());
        assert!(transport.resolve("some/testcommon.js").is_none());
        fs::create_dir(root.join("web-animations")).unwrap();
        fs::write(root.join(lib), b"checkout").unwrap();
        assert_eq!(transport.resolve("/web-animations/testcommon.js?v=1").unwrap().0, b"checkout");
        assert_eq!(transport.resolve(virtual_lib).unwrap().0, b"virtual");
        fs::remove_dir_all(root).unwrap();
    }
}
