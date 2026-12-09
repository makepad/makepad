#![forbid(unsafe_code)]

//! Built-in stand-ins for the WPT harness scripts. They keep the upstream
//! API (`test`, `async_test`, `promise_test`, the `assert_*` family,
//! `checkLayout`, `test_valid_value`, ...) and report through the same
//! completion callbacks, so `testharnessreport.js` reads both these and the
//! real `testharness.js` the same way. They are a small fraction of the size
//! of upstream's, which every scripted test would otherwise parse.

/// Always served: posts the results as one console line for the runner.
pub const REPORT_PREFIX: &str = "__WPT_REPORT__:";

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
    finish_single_test_title();
    finished = true;
    var out = tests.map(function (t) { return { name: t.name, status: t.status === null ? 3 : t.status, message: t.message }; });
    completions.forEach(function (cb) { try { cb(out, harness); } catch (e) {} });
  }
  function Test(name) {
    if (fileTest) throw new Error("Cannot add a subtest in single_test mode");
    this.name = name; this.status = null; this.message = null; this.cleanups = []; this.closed = false;
    tests.push(this); pending++;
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
    this.cleanups.forEach(function (f) { try { f(); } catch (e) {} });
    pending--;
    maybe_complete();
  };
  global.test = function (f, name) {
    var t = new Test(name || "test");
    t.step(f, t, t);
    t.done();
    return t;
  };
  global.async_test = function (f, name) {
    if (typeof f === "string") { name = f; f = null; }
    var t = new Test(name || "async test");
    if (f) t.step(f, t, t);
    return t;
  };
  global.promise_test = function (f, name) {
    var t = new Test(name || "promise test");
    promiseChain = promiseChain.then(function () {
      try { return f.call(t, t); } catch (e) { return Promise.reject(e); }
    }).then(function () { t.done(); }, function (e) { t.fail_with(e); });
    return t;
  };
  global.promise_setup = function (f, o) {
    if (o && o.explicit_done) explicit = true;
    pending++;
    promiseChain = promiseChain.then(function () { return f(); }).then(
      function () { pending--; maybe_complete(); },
      function (e) { harness = { status: 1, message: String(e) }; pending--; maybe_complete(); }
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
    if (f) { try { f(); } catch (e) { harness = { status: 1, message: String(e) }; } }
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
    if (typeof a !== "number" || !(Math.abs(a - e) <= eps)) fail("assert_approx_equals", d, "expected " + format_value(e) + " +/- " + eps + " but got " + format_value(a));
  };
  global.assert_between_exclusive = function (x, min, max, d) {
    assert_greater_than(x, min, d);
    assert_less_than(x, max, d);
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
  global.assert_own_property = function (o, p, d) { if (!Object.prototype.hasOwnProperty.call(o, p)) fail("assert_own_property", d, "expected property " + p); };
  global.assert_implements = function (c, d) { if (!c) fail("assert_implements", d, "not implemented"); };
  global.assert_implements_optional = global.assert_implements;
  global.assert_unreached = function (d) { fail("assert_unreached", d, "reached unreachable code"); };
  global.assert_throws_js = function (ctor, f, d) {
    try { f(); } catch (e) { if (!(e instanceof ctor)) fail("assert_throws_js", d, "wrong exception " + format_value(e)); return; }
    fail("assert_throws_js", d, "function did not throw");
  };
  var codes = { IndexSizeError: 1, HierarchyRequestError: 3, NotFoundError: 8, NotSupportedError: 9, InvalidStateError: 11, SyntaxError: 12, NoModificationAllowedError: 7 };
  global.assert_throws_dom = function (type, f, d) {
    if (typeof type === "number") type = Object.keys(codes).filter(function (k) { return codes[k] === type; })[0];
    try { f(); } catch (e) { if (!e || e.name !== type) fail("assert_throws_dom", d, "expected " + type + " got " + format_value(e && e.name)); return; }
    fail("assert_throws_dom", d, "function did not throw");
  };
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

const PARSING_TESTCOMMON_JS: &str = r#"function test_valid_value(property, value, serialized) {
  if (arguments.length < 3) serialized = value;
  test(function () {
    var div = document.getElementById("target") || document.createElement("div");
    div.style[property] = "";
    div.style[property] = value;
    var read = div.style.getPropertyValue(property);
    assert_not_equals(read, "", "property should be set");
    if (Array.isArray(serialized)) assert_in_array(read, serialized, "serialization should be sound");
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
