//! Unit tests for Slices 2 & 3: PrototypeEpoch, inline caches (Mono/Poly/Mega),
//! GC weak-sweep ABA prevention, cross-realm isolation, lazy `.prototype`,
//! flat `saved_args`/`try_stack` arenas, `> 8` native args, and register-pinned
//! `sync_out!` stack traces.

use crate::conformance::install_test262_host;
use crate::ic::IcSite;
use crate::{JsBudget, JsRuntime, JsValue};

fn eval_str(rt: &mut JsRuntime, src: &str) -> String {
    let v = rt.eval(src, "ic_test.js").unwrap_or_else(|e| {
        panic!("JS error: {}", rt.describe_exception(&e));
    });
    rt.to_rust_string(v).unwrap()
}

fn eval_num(rt: &mut JsRuntime, src: &str) -> f64 {
    let v = rt.eval(src, "ic_test.js").unwrap_or_else(|e| {
        panic!("JS error: {}", rt.describe_exception(&e));
    });
    v.as_number().expect("expected numeric result")
}

#[test]
fn ic_proto_mutation_invalidates() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        const Proto = { m() { return 1; }, v: 10 };
        const MidProto = Object.create(Proto);
        const OtherProto = { m() { return 4; }, v: 40 };
        const o = Object.create(MidProto);
        function readV(x) { return x.v; }
        function callM(x) { return x.m(); }
        let r = [];
        for (let i = 0; i < 10; i++) { readV(o); callM(o); }
        r.push(readV(o), callM(o));
        // Mutate holder value in place (live slot read, no shape change).
        Proto.v = 20;
        Proto.m = function() { return 2; };
        r.push(readV(o), callM(o));
        // Add shadowing property on MidProto (must bump proto_epoch).
        MidProto.v = 30;
        MidProto.m = function() { return 3; };
        r.push(readV(o), callM(o));
        // Delete shadowing property on MidProto (must bump proto_epoch).
        delete MidProto.v;
        delete MidProto.m;
        r.push(readV(o), callM(o));
        // Replace prototype on o (different proto_raw, SAME ShapeId!).
        Object.setPrototypeOf(o, OtherProto);
        r.push(readV(o), callM(o));
        r.join(",");
        "#,
    );
    assert_eq!(out, "10,1,20,2,30,3,20,2,40,4");
}

#[test]
fn ic_proxy_inserted_in_proto_chain() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        const Grand = { x: 10, y: 100 };
        const Proto = Object.create(Grand);
        const o = Object.create(Proto);
        function getX(a) { return a.x; }
        function getY(a) { return a.y; }
        for (let i = 0; i < 10; i++) { getX(o); getY(o); }
        const seen = [];
        const proxy = new Proxy({ x: 99, y: 999 }, {
            get(target, key, recv) {
                seen.push(String(key) + ":" + (recv === o));
                return target[key] * 2;
            }
        });
        Object.setPrototypeOf(Proto, proxy);
        const a = getX(o);
        const b = getY(o);
        [a, b, seen.join("|")].join(",");
        "#,
    );
    assert_eq!(out, "198,1998,x:true|y:true");
}

#[test]
fn ic_freeze_seal_nonwritable() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        function setStrict(o, v) { "use strict"; o.x = v; }
        function setSloppy(o, v) { o.x = v; }
        function addStrict(o, v) { "use strict"; o.y = v; }
        function addSloppy(o, v) { o.y = v; }

        // Warm SetOwnWritable & SetTransitionAdd ICs.
        for (let i = 0; i < 8; i++) {
            let tmp = { x: i };
            setStrict(tmp, i + 1);
            setSloppy(tmp, i + 2);
            addStrict(tmp, i + 3);
            let tmp2 = { x: i };
            addSloppy(tmp2, i + 4);
        }

        // 1. Object.freeze blocks both overwrite and add.
        const f = { x: 1 };
        setStrict(f, 2);
        Object.freeze(f);
        let fStrictErr = false;
        try { setStrict(f, 3); } catch (e) { fStrictErr = e instanceof TypeError; }
        setSloppy(f, 4);
        let fAddErr = false;
        try { addStrict(f, 5); } catch (e) { fAddErr = e instanceof TypeError; }
        addSloppy(f, 6);

        // 2. Object.seal allows writable overwrite, blocks add.
        const s = { x: 10 };
        Object.seal(s);
        setStrict(s, 11);
        let sAddErr = false;
        try { addStrict(s, 12); } catch (e) { sAddErr = e instanceof TypeError; }
        addSloppy(s, 13);

        // 3. defineProperty writable: false blocks overwrite.
        const nw = { x: 20 };
        setStrict(nw, 21);
        Object.defineProperty(nw, "x", { writable: false });
        let nwErr = false;
        try { setStrict(nw, 22); } catch (e) { nwErr = e instanceof TypeError; }
        setSloppy(nw, 23);

        [f.x, "y" in f, fStrictErr, fAddErr, s.x, "y" in s, sAddErr, nw.x, nwErr].join(",");
        "#,
    );
    assert_eq!(out, "2,false,true,true,11,false,true,21,true");
}

#[test]
fn ic_proto_setter_blocks_add_transition() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        function Foo(v) { this.x = v; }
        function Bar(v) { "use strict"; this.x = v; }
        for (let i = 0; i < 10; i++) { new Foo(i); new Bar(i); }

        const log = [];
        Object.defineProperty(Foo.prototype, "x", {
            set(v) { log.push(v); },
            configurable: true,
        });
        const a = new Foo(42);
        const b = new Foo(99);
        const hasOwnA = Object.prototype.hasOwnProperty.call(a, "x");
        const hasOwnB = Object.prototype.hasOwnProperty.call(b, "x");

        // Non-writable data property on prototype also blocks SetTransitionAdd.
        Object.defineProperty(Bar.prototype, "x", { value: 7, writable: false });
        let strictBlocked = false;
        try { new Bar(123); } catch (e) { strictBlocked = e instanceof TypeError; }

        [log.join("|"), hasOwnA, hasOwnB, strictBlocked].join(",");
        "#,
    );
    assert_eq!(out, "42|99,false,false,true");
}

#[test]
fn ic_poly4_and_megamorphic() {
    let mut rt = JsRuntime::new();
    let sum4 = eval_num(
        &mut rt,
        r#"
        function read4(o) { return o.x; }
        const objs4 = [
            { x: 1 },
            { a: 0, x: 2 },
            { a: 0, b: 0, x: 3 },
            { a: 0, b: 0, c: 0, x: 4 },
        ];
        let s4 = 0;
        for (let i = 0; i < 40; i++) s4 += read4(objs4[i & 3]);
        s4;
        "#,
    );
    assert_eq!(sum4, 100.0);
    let has_poly4 = rt
        .vm
        .heap
        .ic_tables
        .iter()
        .flatten()
        .any(|site| matches!(site, IcSite::Poly { len: 4, .. }));
    assert!(has_poly4, "expected 4-shape site to populate IcSite::Poly(len=4)");

    let sum8 = eval_num(
        &mut rt,
        r#"
        function read8(o) { return o.x; }
        const p = { x: 8 };
        const objs8 = [
            { x: 1 },
            { a: 0, x: 2 },
            { a: 0, b: 0, x: 3 },
            { a: 0, b: 0, c: 0, x: 4 },
            { d: 0, x: 5 },
            { e: 0, x: 6 },
            { f: 0, x: 7 },
            Object.create(p),
        ];
        let s8 = 0;
        for (let i = 0; i < 80; i++) s8 += read8(objs8[i & 7]);
        s8;
        "#,
    );
    assert_eq!(sum8, 360.0);
    let has_mega = rt
        .vm
        .heap
        .ic_tables
        .iter()
        .flatten()
        .any(|site| matches!(site, IcSite::Megamorphic));
    assert!(has_mega, "expected 8-shape site to transition to IcSite::Megamorphic");
}

#[test]
fn ic_gc_shape_reuse_no_aba() {
    let mut rt = JsRuntime::new();
    eval_str(
        &mut rt,
        r#"
        globalThis.getA = function(o) { return o.a; };
        {
            const tmp = {};
            tmp.k0 = 1; tmp.k1 = 2; tmp.a = 777;
            for (let i = 0; i < 10; i++) {
                if (getA(tmp) !== 777) throw new Error("warm fail");
            }
        }
        "#,
    );
    // Collect temporary objects and their dead shapes so ShapeIds get recycled.
    rt.collect_garbage(None);
    rt.collect_garbage(None);

    // Allocate many fresh shapes to reuse freed ShapeIds with different slot order.
    let out = eval_str(
        &mut rt,
        r#"
        let ok = true;
        for (let i = 0; i < 32; i++) {
            const o = {};
            o["z" + i] = 1000 + i;
            o["y" + i] = 2000 + i;
            o.a = 3000 + i;
            if (getA(o) !== 3000 + i) ok = false;
        }
        const noA = {};
        noA.p0 = 11; noA.p1 = 22; noA.p2 = 33;
        ok = ok && (getA(noA) === undefined);
        String(ok);
        "#,
    );
    assert_eq!(out, "true");

    // Also run under stress_gc = true to exercise weak-sweep on every safepoint.
    rt.set_stress_gc(true);
    let out2 = eval_str(
        &mut rt,
        r#"
        function readK(o) { return o.k; }
        let total = 0;
        for (let i = 0; i < 12; i++) {
            const o = {};
            o["u" + i] = i;
            o.k = i * 10;
            total += readK(o);
        }
        String(total);
        "#,
    );
    assert_eq!(out2, "660");
}

#[test]
fn ic_cross_realm_global_and_prim() {
    let mut rt = JsRuntime::new();
    install_test262_host(&mut rt);
    let out = eval_str(
        &mut rt,
        r#"
        globalThis.G = "mainG";
        let L = "mainL";
        String.prototype.tag = "mainStr";
        Number.prototype.tag = "mainNum";

        const r2 = $262.createRealm();
        r2.global.G = "realm2G";
        r2.evalScript('let L = "realm2L"; String.prototype.tag = "realm2Str"; Number.prototype.tag = "realm2Num";');

        function readMain() { return G + "|" + L + "|" + "hi".tag + "|" + (5).tag; }
        const readR2 = r2.evalScript('(function readR2() { return G + "|" + L + "|" + "hi".tag + "|" + (5).tag; })');

        // Interleave calls repeatedly so GlobalSlot, GlobalLex, and PrimProto ICs stay warm.
        let lastMain = "";
        let lastR2 = "";
        for (let i = 0; i < 10; i++) {
            lastMain = readMain();
            lastR2 = readR2();
        }

        // Also verify ShadowRealm isolation.
        const sr = new ShadowRealm();
        sr.evaluate('globalThis.G = "srG"; String.prototype.tag = "srStr";');
        const srRead = sr.evaluate('() => G + "|" + "x".tag');
        let lastSr = "";
        for (let i = 0; i < 6; i++) {
            lastMain = readMain();
            lastSr = srRead();
        }
        [lastMain, lastR2, lastSr].join(" / ");
        "#,
    );
    assert_eq!(
        out,
        "mainG|mainL|mainStr|mainNum / realm2G|realm2L|realm2Str|realm2Num / srG|srStr"
    );
}

#[test]
fn lazy_fn_prototype_identity_and_freeze() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        // 1. Default lazy prototype identity & descriptor.
        function f1() {}
        const d1 = Object.getOwnPropertyDescriptor(f1, "prototype");
        const id1 = d1.value === f1.prototype && f1.prototype.constructor === f1
            && Object.getPrototypeOf(f1.prototype) === Object.prototype
            && d1.writable === true && d1.enumerable === false && d1.configurable === false;

        // 2. Object.freeze BEFORE reading f.prototype materializes and freezes it.
        function f2() {}
        Object.freeze(f2);
        const p2 = f2.prototype;
        let f2StrictErr = false;
        try { (function() { "use strict"; f2.prototype = 123; })(); }
        catch (e) { f2StrictErr = e instanceof TypeError; }
        const ok2 = p2 && p2.constructor === f2 && f2.prototype === p2 && f2StrictErr;

        // 3. Overwrite f.prototype BEFORE first read.
        function f3() {}
        f3.prototype = 42;
        const ok3 = f3.prototype === 42;

        // 4. delete f.prototype returns false (non-configurable).
        function f4() {}
        const del4 = delete f4.prototype;
        const ok4 = del4 === false && f4.prototype.constructor === f4;

        // 5. Slot-shift: delete f.length BEFORE reading f.prototype!
        function f5(a, b) {}
        const delLen = delete f5.length;
        const ok5 = delLen === true && f5.prototype.constructor === f5
            && Object.getOwnPropertyDescriptor(f5, "prototype").value === f5.prototype;

        // 6. defineProperty before read.
        function f6() {}
        Object.defineProperty(f6, "prototype", { value: 99, writable: false });
        const ok6 = f6.prototype === 99 && Object.getOwnPropertyDescriptor(f6, "prototype").writable === false;

        // 7. Arrow functions have no .prototype.
        const arrow = () => 1;
        const ok7 = !("prototype" in arrow) && arrow.prototype === undefined;

        [id1, ok2, ok3, ok4, ok5, ok6, ok7].join(",");
        "#,
    );
    assert_eq!(out, "true,true,true,true,true,true,true");
}

#[test]
fn sloppy_fn_arguments_with_saved_args_arena() {
    let mut rt = JsRuntime::new();
    let mut budget = rt.budget();
    budget.max_call_depth = 64;
    rt.set_budget(budget);

    let out = eval_str(
        &mut rt,
        r#"
        // 1. Sloppy Function.prototype.arguments across nested recursion.
        const trace = [];
        function rec(n) {
            trace.push(rec.arguments.length + ":" + rec.arguments[0]);
            if (n > 0) rec(n - 1, n * 10);
            trace.push("after:" + rec.arguments[0]);
        }
        rec(2);
        const outsideNull = rec.arguments === null;

        // 2. Strict proper tail call deeper than max_call_depth (64) — O(1) stack & saved_args!
        function ptc(n, acc) {
            "use strict";
            if (n === 0) return acc;
            return ptc(n - 1, acc + n);
        }
        const ptcSum = ptc(200, 0);

        // 3. Generator suspend/resume preserving arguments AND try/finally!
        let finRan = 0;
        function* gen(a, b) {
            try {
                yield arguments.length + ":" + arguments[0] + ":" + arguments[1];
                try {
                    yield arguments[2];
                } finally {
                    finRan += 1;
                }
                yield a + b;
            } finally {
                finRan += 10;
            }
        }
        const g = gen(3, 4, 5);
        const gVals = [g.next().value, g.next().value, g.next().value, g.next().done];

        [trace.join("|"), outsideNull, ptcSum, gVals.join("|"), finRan].join(" / ");
        "#,
    );
    assert_eq!(
        out,
        "1:2|2:1|2:0|after:0|after:1|after:2 / true / 20100 / 3:3:4|5|7|true / 11"
    );
    assert!(rt.vm.saved_args.is_empty(), "saved_args arena must be empty after eval");
    assert!(rt.vm.try_stack.is_empty(), "try_stack arena must be empty after eval");
}

#[test]
fn native_call_over_8_args() {
    let mut rt = JsRuntime::new();
    let sum_fn = rt.register_native_fn("sumAll", 0, |_, _, args| {
        let mut s = 0.0;
        for v in args {
            s += v.as_number().unwrap_or(0.0);
        }
        Ok(JsValue::number(s))
    });
    rt.set_global("sumAll", JsValue::from_obj(sum_fn));
    let out = eval_str(
        &mut rt,
        r#"
        const m8 = Math.max(1, 2, 3, 4, 5, 6, 7, 8);
        const m9 = Math.max(1, 2, 3, 4, 5, 6, 7, 8, 9);
        const m16 = Math.max(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16);
        const arr = [];
        const len20 = arr.push(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20);
        const custom12 = sumAll(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
        const spread15 = Math.max(...arr.slice(0, 15));
        [m8, m9, m16, len20, arr[0], arr[19], custom12, spread15].join(",");
        "#,
    );
    assert_eq!(out, "8,9,16,20,1,20,78,15");
}

#[test]
fn sync_out_stack_trace_lines() {
    let mut rt = JsRuntime::new();
    // Exact line numbers are verified against the source below!
    let src = "\
function leaf(o) {\n\
    let s = 0;\n\
    for (let i = 0; i < 5; i++) s += i;\n\
    return o.missingProp;\n\
}\n\
function mid(o) {\n\
    return leaf(o);\n\
}\n\
function topFn() {\n\
    return mid(null);\n\
}\n\
let trace1 = '';\n\
try {\n\
    topFn();\n\
} catch (e) {\n\
    trace1 = e.stack;\n\
}\n\
let trace2 = '';\n\
try {\n\
    (function() {\n\
        'use strict';\n\
        const x = Object.freeze({ a: 1 });\n\
        x.a = 2;\n\
    })();\n\
} catch (e) {\n\
    trace2 = e.stack;\n\
}\n\
trace1 + ' === ' + trace2;\n";
    let stack = eval_str(&mut rt, src);
    assert!(stack.contains("leaf") && stack.contains(":4"), "expected leaf at line 4 in:\n{stack}");
    assert!(stack.contains("mid") && stack.contains(":7"), "expected mid at line 7 in:\n{stack}");
    assert!(stack.contains("topFn") && stack.contains(":10"), "expected topFn at line 10 in:\n{stack}");
    assert!(stack.contains(":14"), "expected call site at line 14 in:\n{stack}");
    assert!(stack.contains(":23"), "expected frozen SetPropIC throw at line 23 in:\n{stack}");
}

#[test]
fn stress_gc_ic_and_closure_torture() {
    let mut rt = JsRuntime::new();
    rt.set_budget(JsBudget {
        ops_remaining: 5_000_000,
        max_call_depth: 512,
        max_heap_bytes: 64 << 20,
        max_regex_steps: 100_000,
    });
    rt.set_stress_gc(true);
    let out = eval_str(
        &mut rt,
        r#"
        function Point(x, y) { this.x = x; this.y = y; }
        Point.prototype.sum = function() { return this.x + this.y; };
        let total = 0;
        for (let i = 0; i < 40; i++) {
            const p = new Point(i, i + 1);
            const fn = (k) => p.sum() + k;
            total += fn(i);
        }
        String(total);
        "#,
    );
    assert_eq!(out, "2380");
}
