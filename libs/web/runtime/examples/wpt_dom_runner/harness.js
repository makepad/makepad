// A small, fail-closed Window testharness bridge for sparse WPT checkouts.
// Only the APIs implemented here are exposed. A missing helper throws.
(function (g) {
    "use strict";
    const clean = v => String(v).replace(/[\t\r\n]/g, " ");
    const log = console.log.bind(console);
    const record = (...v) => log("WPT\t" + v.map(clean).join("\t"));
    let next = 0, queue = Promise.resolve(), single;
    class AssertionError extends Error {}
    class HarnessError extends Error {}
    function check(ok, text, desc) {
        if (!ok) throw new AssertionError((desc ? desc + ": " : "") + text);
    }
    function finish(t, status, message) {
        if (t.finished) return;
        t.finished = true;
        record("RESULT", t.id, status, message || "");
    }
    function complete(t, status, message) {
        if (t.finishing || t.finished) return;
        t.finishing = true;
        const cleanups = t.cleanups.splice(0).reverse();
        function run() {
            while (cleanups.length) {
                try {
                    const result = cleanups.shift()();
                    if (result && typeof result.then === "function") {
                        return Promise.resolve(result).then(run, err => finish(t, "ERROR", "cleanup: " + err));
                    }
                } catch (err) { finish(t, "ERROR", "cleanup: " + err); return; }
            }
            finish(t, status, message);
        }
        return run();
    }
    function fail(t, e) {
        const unsupported = e instanceof HarnessError ||
            (e instanceof ReferenceError && /assert_|promise_rejects|testharness/.test(String(e)));
        return complete(t, unsupported ? "ERROR" : "FAIL", String(e));
    }
    class Test {
        constructor(name, kind) {
            this.id = ++next;
            this.name = name === undefined ? document.title || location.pathname : String(name);
            this.cleanups = [];
            this.depth = 0;
            record("BEGIN", this.id, this.name, kind);
        }
        add_cleanup(f) { this.cleanups.push(f); }
        step(f, receiver, ...args) {
            if (this.finished || this.finishing) return;
            this.depth++;
            try { return f.apply(receiver === undefined ? this : receiver, args); }
            catch (e) { fail(this, e); }
            finally {
                this.depth--;
                if (this.depth === 0 && this.calledDone) complete(this, "PASS");
            }
        }
        step_func(f) { const t = this; return function (...a) { return t.step(f, this, ...a); }; }
        step_func_done(f) {
            const t = this;
            return this.step_func(function (...a) { if (f) f.apply(this, a); t.done(); });
        }
        unreached_func(desc) { return this.step_func(() => g.assert_unreached(desc)); }
        step_timeout(f, delay, ...args) { return setTimeout(this.step_func(f), delay, ...args); }
        done() { this.calledDone = true; if (!this.depth) return complete(this, "PASS"); }
    }
    g.format_value = value => {
        if (typeof value === "string") return JSON.stringify(value);
        return String(value);
    };
    g.test = (f, name) => {
        const t = new Test(name, "sync");
        t.step(function () {
            const result = f.call(t, t);
            check(!result || typeof result.then !== "function", "test callback returned a promise");
        });
        t.done();
    };
    g.async_test = (f, name) => {
        const cb = typeof f === "function";
        const t = new Test(cb ? name : f, "async");
        if (cb) t.step(f, t, t);
        return t;
    };
    g.promise_test = (f, name) => {
        const t = new Test(name, "promise");
        queue = queue.then(() => {
            record("START", t.id);
            return Promise.resolve().then(() => {
                const p = f.call(t, t);
                check(p && typeof p.then === "function", "promise_test callback must return a thenable");
                return p;
            }).then(() => t.done(), e => fail(t, e));
        });
    };
    g.setup = (f, opts) => {
        if (typeof f !== "function") { opts = f; f = null; }
        if (opts && opts.allow_uncaught_exception) record("ALLOW_ERRORS");
        if (opts && opts.explicit_done) record("WAIT");
        if (opts && opts.single_test) { single = new Test(undefined, "async"); record("WAIT"); }
        if (f) f();
    };
    g.promise_setup = f => { queue = queue.then(f).catch(e => {
        record("HARNESS_ERROR", String(e)); throw e;
    }); };
    g.done = () => { if (single) single.done(); record("DONE"); };
    g.step_timeout = (f, delay, ...args) => setTimeout(f, delay, ...args);
    g.generate_tests = (f, table) => { for (const [name, ...args] of table) g.test(function () { f.apply(this, args); }, name); };
    g.assert_true = (v, d) => check(v === true, "expected true, got " + String(v), d);
    g.assert_false = (v, d) => check(v === false, "expected false, got " + String(v), d);
    g.assert_equals = (a, b, d) => {
        if (!Object.is(a, b)) check(false, "expected " + String(b) + ", got " + String(a), d);
    };
    g.assert_not_equals = (a, b, d) => check(!Object.is(a, b), "values unexpectedly equal", d);
    g.assert_array_equals = (a, b, d) => {
        check(a != null && typeof a === "object", "expected an array-like object", d);
        g.assert_equals(a.length, b.length, d);
        for (let i = 0; i < b.length; i++) {
            g.assert_equals(i in a, i in b, d);
            g.assert_equals(a[i], b[i], d);
        }
    };
    g.assert_unreached = d => check(false, "reached unreachable code", d);
    g.assert_greater_than = (a, b, d) => check(a > b, "expected greater than " + b, d);
    g.assert_less_than = (a, b, d) => check(a < b, "expected less than " + b, d);
    g.assert_greater_than_equal = (a, b, d) => check(a >= b, "expected at least " + b, d);
    g.assert_less_than_equal = (a, b, d) => check(a <= b, "expected at most " + b, d);
    g.assert_between_inclusive = (a, lo, hi, d) => check(lo <= a && a <= hi, "outside bounds", d);
    g.assert_approx_equals = (a, b, e, d) => check(Math.abs(a - b) <= e, "outside tolerance", d);
    g.assert_in_array = (a, arr, d) => check(arr.indexOf(a) !== -1, "missing array member", d);
    g.assert_regexp_match = (a, re, d) => check(re.test(a), "regexp mismatch", d);
    g.assert_own_property = (a, key, d) => check(Object.prototype.hasOwnProperty.call(a, key), "missing own " + key, d);
    g.assert_not_own_property = (a, key, d) => check(!Object.prototype.hasOwnProperty.call(a, key), "unexpected own " + key, d);
    g.assert_any = (assertion, actual, expected, ...args) => {
        for (const value of expected) {
            try { assertion(actual, value, ...args); return; } catch (e) {
                if (!(e instanceof AssertionError)) throw e;
            }
        }
        check(false, "none of the expected values matched");
    };
    g.assert_class_string = (a, name, d) => g.assert_equals(Object.prototype.toString.call(a), "[object " + name + "]", d);
    g.assert_implements = (v, d) => check(!!v, "required feature unavailable", d);
    g.assert_implements_optional = (v, d) => { if (!v) throw new HarnessError("optional feature unavailable: " + d); };
    const codes = { IndexSizeError:1, HierarchyRequestError:3, WrongDocumentError:4, InvalidCharacterError:5,
        NoModificationAllowedError:7, NotFoundError:8, NotSupportedError:9, InUseAttributeError:10, InvalidStateError:11,
        SyntaxError:12, InvalidModificationError:13, NamespaceError:14, InvalidAccessError:15, TypeMismatchError:17,
        SecurityError:18, NetworkError:19, AbortError:20, URLMismatchError:21, QuotaExceededError:22,
        TimeoutError:23, InvalidNodeTypeError:24, DataCloneError:25 };
    const legacy = ["", "INDEX_SIZE_ERR", "DOMSTRING_SIZE_ERR", "HIERARCHY_REQUEST_ERR", "WRONG_DOCUMENT_ERR",
        "INVALID_CHARACTER_ERR", "NO_DATA_ALLOWED_ERR", "NO_MODIFICATION_ALLOWED_ERR", "NOT_FOUND_ERR",
        "NOT_SUPPORTED_ERR", "INUSE_ATTRIBUTE_ERR", "INVALID_STATE_ERR", "SYNTAX_ERR", "INVALID_MODIFICATION_ERR",
        "NAMESPACE_ERR", "INVALID_ACCESS_ERR", "VALIDATION_ERR", "TYPE_MISMATCH_ERR", "SECURITY_ERR", "NETWORK_ERR",
        "ABORT_ERR", "URL_MISMATCH_ERR", "QUOTA_EXCEEDED_ERR", "TIMEOUT_ERR", "INVALID_NODE_TYPE_ERR", "DATA_CLONE_ERR"];
    function caught(f, d) {
        try { f(); } catch (e) { return e; }
        check(false, "expected an exception", d);
    }
    g.assert_throws_js = (ctor, f, d) => { const e = caught(f, d); g.assert_equals(e && e.constructor, ctor, d); };
    g.assert_throws_exactly = (value, f, d) => g.assert_equals(caught(f, d), value, d);
    g.assert_throws_dom = (name, ctor, f, d) => {
        if (typeof f !== "function") { d = f; f = ctor; ctor = DOMException; }
        const e = caught(f, d);
        check(e instanceof ctor, "expected DOMException, got " + String(e), d);
        if (legacy.includes(name)) name = Object.keys(codes).find(k => codes[k] === legacy.indexOf(name));
        if (typeof name === "number") g.assert_equals(e.code, name, d);
        else {
            g.assert_equals(e.name, name, d);
            g.assert_equals(e.code, codes[name] || 0, d);
        }
    };
    function rejects(p, verify) {
        return p.then(() => g.assert_unreached("expected rejection"), e => verify(() => { throw e; }));
    }
    g.promise_rejects_js = (t, ctor, p, d) => rejects(p, f => g.assert_throws_js(ctor, f, d));
    g.promise_rejects_exactly = (t, value, p, d) => rejects(p, f => g.assert_throws_exactly(value, f, d));
    g.promise_rejects_dom = (t, name, ctor, p, d) => {
        if (typeof ctor !== "function") { d = p; p = ctor; ctor = DOMException; }
        return rejects(p, f => g.assert_throws_dom(name, ctor, f, d));
    };
    record("READY");
})(globalThis);
