//! Wave 3 VM: calls the interpreter finishes in the caller's frame. Each
//! leaf script runs twice, once with leaf bodies and once with a statement in
//! front that makes every body an ordinary framed call, and both must agree
//! on results, fuel, call depth and the observable call machinery.
//! `Function.prototype.call`/`apply` run their target in the caller's loop,
//! and fused reads (`x[++i]`, captured loop bounds) keep every slow path.

#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime};

/// The printed result of `src` with `/*P*/` replaced by `prefix`.
fn show(rt: &mut JsRuntime, src: &str, prefix: &str) -> String {
    match rt.eval(&src.replace("/*P*/", prefix), "leaf.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// Every body starts with the `/*P*/` placeholder.
fn agree(src: &str, expected: &str) {
    for prefix in ["", "void [];"] {
        let mut rt = JsRuntime::new();
        assert_eq!(show(&mut rt, src, prefix), expected, "prefix {prefix:?}");
    }
}

#[test]
fn w3_leaf_calls_read_only_plain_data() {
    agree(r#"
        function first(x) { /*P*/ return x; }
        function field(x) { /*P*/ return x.n; }
        var seen = 0, out = [];
        var o = {
            n: 1, v: [2, 3],
            size() { /*P*/ return this.v.length; },
            at(i) { /*P*/ return this.v[i]; },
            get() { /*P*/ return this.n; },
            yes() { /*P*/ return true; },
            nothing() { /*P*/ return undefined; },
        };
        for (var i = 0; i < 20; i++) {
            out[0] = first() === undefined && first(i, 9) === i && field(o) === 1 && o.size() === 2
                && o.at(i & 1) === 2 + (i & 1) && o.get() === 1 && o.yes() === true && o.nothing() === undefined;
        }
        out.push(o.get.call(5), o.yes.call("s"), o.size.call({v: "abc"}), o.at.call({v: "xy"}, 1));
        o.v = [, 4];
        Array.prototype[0] = 11;
        out.push(o.at(0), o.at(1), o.at(-1), o.at(9));
        delete Array.prototype[0];
        o.v = new Float64Array([1.5, 2.5]);
        out.push(o.at(1), o.at(2), o.size());
        Object.defineProperty(o, "n", { get() { seen++; return 9; } });
        out.push(o.get(), field(o), field(new Proxy(o, { get(t, k) { seen++; return k + "!"; } })), seen);
        out.join(",")
    "#, "true,,true,3,y,11,4,,,2.5,,2,9,9,n!,3");
}

#[test]
fn w3_strict_and_sloppy_receivers_match_framed_calls() {
    agree(r#"
        class K { get() { /*P*/ return this.n; } kind() { /*P*/ return this; } }
        var o = { n: 5, get: K.prototype.get, kind() { /*P*/ return this; } };
        var out = [o.get(), K.prototype.get.call(7), typeof K.prototype.kind.call(7)];
        out.push(typeof o.kind.call(7), o.kind.call(undefined) === globalThis, K.prototype.kind.call(undefined));
        Number.prototype.n = 8;
        out.push(K.prototype.get.call(7), o.get.call(7));
        out.join(",")
    "#, "5,,number,object,true,,8,8");
}

#[test]
fn w3_arithmetic_leaves_keep_coercion_and_number_semantics() {
    agree(r#"
        var called = 0;
        function inc(x) { /*P*/ return (x + 1) | 0; }
        function add(x, y) { /*P*/ return x + y; }
        function mul(x, y) { /*P*/ return x * y; }
        function div(x, y) { /*P*/ return x / y; }
        function less(x) { /*P*/ return x - 1; }
        function offset(x) { /*P*/ return x - 0; }
        var obj = { valueOf() { ++called; return 3; } };
        var bad = { valueOf() { ++called; throw obj; } };
        var out = [];
        for (var i = 0; i < 10; i++) out[0] = inc(less(div(mul(add(6, 2), 12), 4)));
        out.push(add("x", 2), add(1n, 2n) === 3n, Number.isNaN(less()), add(2147483647, 1), inc(2147483647));
        out.push(Object.is(mul(-1, 0), -0), div(1, -0), Object.is(offset(-0), -0), less(obj));
        try { inc(bad); } catch (e) { out.push(e === obj, called); }
        out.join(",")
    "#, "24,x2,true,true,2147483648,-2147483648,true,-Infinity,true,2,true,2");
}

#[test]
fn w3_forwarding_leaves_recheck_receiver_and_target() {
    agree(r#"
        function read() { /*P*/ return this.value; }
        function echo(x) { /*P*/ return x; }
        function forward() { /*P*/ return this.child.read(); }
        function pass(_, x) { /*P*/ return this.child.echo(x); }
        var proto = { read: read, echo: echo }, child = Object.create(proto);
        child.value = 7;
        var w = { child: child, forward: forward, pass: pass }, ok = true;
        for (var i = 0; i < 20; ++i) ok = ok && w.forward() === 7 && w.pass(42, i) === i && w.pass(42) === undefined;
        child.value = 8;
        ok = ok && w.forward() === 8;
        proto.read = function () { return this.alt; };
        child.alt = 19;
        ok = ok && w.forward() === 19;
        var seen = 0;
        Object.defineProperty(proto, "echo", { get() {
            ++seen;
            if (pass.arguments[0] !== 41) throw "missing wrapper arguments";
            return function (x) { return this.alt + x; };
        } });
        ok = ok && w.pass(41, 4) === 23 && seen === 1;
        w.child = new Proxy(child, { get(t, k) { ++seen; return t[k]; } });
        ok = ok && w.forward() === 19 && seen === 3;
        w.child = { child: { value: 8, read: read }, read: forward };
        for (var i = 0; i < 10; ++i) ok = ok && w.forward() === 8;
        ok + ":" + seen
    "#, "true:3");
}

#[test]
fn w3_leaf_calls_charge_fuel_and_depth_like_frames() {
    let src = r#"
        var progress = 0, depth = 0;
        var w = {
            child: { value: 1, get() { /*P*/ return this.value; } },
            read() { /*P*/ return this.child.get(); },
            nested() { /*P*/ return this.child.value; },
        };
        function deep() { depth += w.read() + w.nested(); return 1 + deep(); }
        for (var i = 0; i < 10; i++) w.read();
        try { deep(); } catch (e) { if (!(e instanceof RangeError)) throw e; }
        while (true) progress += w.read() + w.nested();
    "#;
    let run = |prefix: &str| {
        let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 8203, max_call_depth: 12, ..Default::default() });
        assert_eq!(rt.eval(&src.replace("/*P*/", prefix), "fuel.js"), Err(JsException::BudgetExceeded));
        let progress = rt.get_global("progress").as_number().unwrap();
        let depth = rt.get_global("depth").as_number().unwrap();
        assert!(progress > 1000.0 && depth > 0.0, "progress {progress} depth {depth}");
        (progress, depth, rt.last_ops_used())
    };
    assert_eq!(run(""), run("void [];"));
}

#[test]
fn w3_leaf_calls_survive_collection_at_every_safepoint() {
    for prefix in ["", "void [];"] {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(true);
        let out = show(&mut rt, r#"
            var o = { v: [1, 2, 3], at(i) { /*P*/ return this.v[i]; }, size() { /*P*/ return this.v.length; } };
            var sum = 0;
            for (var i = 0; i < 200; i++) { o.v = [i, i + 1, i + 2]; sum += o.at(i % 3) + o.size(); }
            sum
        "#, prefix);
        assert_eq!(out, "20699", "prefix {prefix:?}");
    }
}

#[test]
fn w3_call_and_apply_forward_like_the_natives() {
    let mut rt = JsRuntime::new();
    let out = show(&mut rt, r#"
        var out = [];
        function f() { return [this === globalThis ? "g" : typeof this === "object" ? this.tag : this].concat(Array.prototype.slice.call(arguments)).join("/"); }
        function s() { "use strict"; return String(this) + ":" + arguments.length; }
        var o = { tag: "o" };
        out.push(f.apply(o, [1, 2]), f.apply(o), f.apply(null, undefined), f.call(), f.call(o, 3, 4), s.call(), s.apply(undefined, null));
        function mapped(a, b) { a = 10; return f.apply(this, arguments); }
        function deleted(a, b) { delete arguments[1]; return f.apply(o, arguments); }
        function getter(a) { Object.defineProperty(arguments, 0, { get() { return "got"; } }); return f.apply(o, arguments); }
        function shortened(a, b) { arguments.length = 1; return f.apply(o, arguments); }
        function lengthened() { arguments.length = 3; return f.apply(o, arguments); }
        Object.prototype[1] = "p";
        out.push(mapped.call(o, 1, 2), deleted(1, 2), getter(1), shortened(1, 2), lengthened(1));
        out.push(f.apply(o, [1, , 3]), f.apply(o, { length: 2, 0: "a" }), f.apply(o, "xy".split("")));
        delete Object.prototype[1];
        out.push(Function.prototype.call.call(f, o, 5), Function.prototype.apply.call(f, o, [6]), Function.prototype.call.apply(f, [o, 7]));
        out.push(Math.max.apply(null, [1, 5, 3]), f.bind(o, 1).apply(null, [2]), f.call.bind(f)(o, 8));
        var arr = [1]; Array.prototype.push.apply(arr, [2, 3]); out.push(arr.join(""));
        for (var bad of [() => f.apply(o, 1), () => f.apply.call(1, o), () => f.call.call({}, o), () => new f.apply(), () => (class {}).call(o)]) {
            try { bad(); out.push("no"); } catch (e) { out.push(e.constructor.name); }
        }
        var thrown = { tag: "t" };
        try { f.apply(o, { get length() { throw thrown; } }); } catch (e) { out.push(e === thrown); }
        function r(n) { return n ? r.apply(null, [n - 1]) + 1 : 0; }
        function q(n) { return n ? q.call(null, n - 1) + 1 : 0; }
        out.push(r(400), q(400));
        function inner() { return inner.caller === outer; }
        function outer() { return inner.apply(null, []) && inner.call(); }
        out.push(outer());
        out.join(",")
    "#, "");
    assert_eq!(out, "o/1/2,o,g,g,o/3/4,undefined:0,undefined:0,o/10/2,o/1/p,o/got,o/1,o/1/p/,o/1/p/3,o/a/p,o/x/y,\
        o/5,o/6,o/7,5,o/1/2,o/8,123,TypeError,TypeError,TypeError,TypeError,TypeError,true,400,400,true");
}

#[test]
fn w3_forwarded_argument_lists_survive_collection() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let out = show(&mut rt, r#"
        function sum() { var t = 0; for (var i = 0; i < arguments.length; i++) t += arguments[i]; return t; }
        function viaArgs(a) { a = [a][0] + 1; return sum.apply(null, arguments); }
        var total = 0;
        for (var i = 0; i < 100; i++) {
            total += viaArgs(i, i + 1, { valueOf() { return 2; } });
            total += sum.apply(null, { length: 3, get 0() { return [i][0]; }, 1: i, 2: "x".length });
            total += sum.call(null, i, [1][0]) + sum.apply(null, [i, i]);
        }
        total
    "#, "");
    assert_eq!(out, "35250");
}

#[test]
fn w3_fused_element_reads_and_captured_bounds_keep_slow_paths() {
    let mut rt = JsRuntime::new();
    let out = show(&mut rt, r#"
        var out = [];
        function reads(x) { var i = -1, s = []; while (i < 4) s.push(x[++i]); return s.join("/"); }
        function edge(x, i) { var a = x[++i]; return a + ":" + i; }
        Array.prototype[2] = "p";
        out.push(reads([1, 2, , 4]), reads(new Int16Array([5, -6])), reads("abc"), reads({ 0: "o", get 1() { return "g"; } }));
        delete Array.prototype[2];
        out.push(edge([1.5, 2.5], 0), edge([1.5], 2147483646), edge([1.5], 2147483647), edge([1.5], -2), edge([1.5], "0"));
        function bound(n) {
            var hits = 0;
            function run() { for (var i = 0; i <= n; i++) hits++; for (var j = 10; j > n; j--) hits++; return hits; }
            return run();
        }
        var calls = 0;
        out.push(bound(3), bound("2"), bound({ valueOf() { calls++; return 1; } }), calls, bound(NaN), bound(undefined));
        (function () {
            function early() { for (var k = 0; k < late; k++); }
            try { early(); } catch (e) { out.push(e.constructor.name); }
            let late = 1;
        })();
        out.join(",")
    "#, "");
    assert_eq!(out, "1/2/p/4/,5/-6///,a/b/c//,o/g///,2.5:1,undefined:2147483647,undefined:2147483648,undefined:-1,\
        undefined:1,11,11,11,13,0,0,ReferenceError");
}
