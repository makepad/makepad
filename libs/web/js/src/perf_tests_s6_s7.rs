//! Targeted unit tests for Slices 6 & 7:
//! - JSON.stringify fast-path prototype `toJSON` invalidation, index key order & accessors
//! - JSON.parse escapes, lone surrogates, `rawJSON` source spans, `-0`, reviver
//! - RegExp `StartHint` across `/m`, `/i`, `/y`, `/u`, `/v`, inline modifiers & astral/casefold
//! - `VmTemplate` complete realm/IC/global isolation
//! - Precomputed `FunctionBytecode::gc_atoms` under `stress_gc`

use crate::bytecode::JsBudget;
use crate::regexp::{compile, StartHint};
use crate::JsRuntime;

fn eval_str(src: &str) -> String {
    let mut rt = JsRuntime::new();
    let v = rt.eval(src, "s6_s7_test.js").unwrap_or_else(|e| panic!("eval failed: {}", rt.describe_exception(&e)));
    rt.to_rust_string(v).unwrap()
}

#[test]
fn json_stringify_tojson_on_proto_invalidates_fast_path() {
    let src = r#"
        const out = [];
        // Warm fast path first so json_no_tojson_epoch is cached!
        out.push(JSON.stringify({ a: 1, b: [2, 3] }));

        // Installing Object.prototype.toJSON must IMMEDIATELY bypass fast path.
        Object.prototype.toJSON = function () { return 1; };
        try {
            out.push(JSON.stringify({ a: 1 }));
            out.push(JSON.stringify({ nested: { x: 2 } }));
        } finally {
            delete Object.prototype.toJSON;
        }
        // Re-warm fast path after delete.
        out.push(JSON.stringify({ a: 1, b: [2, 3] }));

        // Installing Array.prototype.toJSON must IMMEDIATELY bypass fast path.
        Array.prototype.toJSON = function () { return 2; };
        try {
            out.push(JSON.stringify([10, 20]));
            out.push(JSON.stringify({ arr: [10, 20] }));
        } finally {
            delete Array.prototype.toJSON;
        }
        out.push(JSON.stringify([10, 20]));

        // Mid-stringify mutation of Object.prototype.toJSON from a child toJSON!
        try {
            const tricky = {
                first: {
                    toJSON() {
                        Object.prototype.toJSON = function () { return 99; };
                        return "ok";
                    }
                },
                second: { y: 2 },
            };
            out.push(JSON.stringify(tricky));
        } finally {
            delete Object.prototype.toJSON;
        }

        // Own non-enumerable toJSON must also bypass fast path.
        const ownHidden = { a: 1 };
        Object.defineProperty(ownHidden, "toJSON", { value() { return "hidden"; }, enumerable: false });
        out.push(JSON.stringify(ownHidden));

        out.join("|");
    "#;
    assert_eq!(
        eval_str(src),
        r#"{"a":1,"b":[2,3]}|1|1|{"a":1,"b":[2,3]}|2|{"arr":2}|[10,20]|{"first":"ok","second":99}|"hidden""#
    );
}

#[test]
fn json_stringify_index_order_and_accessors() {
    let src = r#"
        const out = [];
        // Index keys must serialize in ascending numeric order before string keys.
        const indexed = { "2": "b", "a": 1, "0": "a", "10": "c", "b": 2 };
        out.push(JSON.stringify(indexed));

        // Own getters must fire and observe mutations cleanly.
        let hits = 0;
        const withGetter = {
            a: 1,
            get b() { hits++; return 42; },
            c: 3,
        };
        out.push(JSON.stringify(withGetter), String(hits));

        // Child toJSON deleting sibling property & adding a new one must follow ECMA-262 snapshot.
        const mut = {
            a: {
                toJSON() {
                    delete mut.b;
                    mut.d = 4;
                    return 1;
                }
            },
            b: 2,
            c: 3,
        };
        out.push(JSON.stringify(mut));

        // Sparse array with prototype element.
        try {
            Array.prototype[1] = "proto";
            out.push(JSON.stringify([1, , 3]));
        } finally {
            delete Array.prototype[1];
        }

        // Fast integer & special float formatting + bulk-slice control escapes.
        out.push(JSON.stringify([0, -0, 2147483647, -2147483648, 1.25, NaN, Infinity, -Infinity]));
        out.push(JSON.stringify("plain_run\"quote\\slash\n\r\t\b\f\u0001end"));

        out.join("|");
    "#;
    assert_eq!(
        eval_str(src),
        r#"{"0":"a","2":"b","10":"c","a":1,"b":2}|{"a":1,"b":42,"c":3}|1|{"a":1,"c":3}|[1,"proto",3]|[0,0,2147483647,-2147483648,1.25,null,null,null]|"plain_run\"quote\\slash\n\r\t\b\f\u0001end""#
    );
}

#[test]
fn json_parse_escapes_surrogates_and_reviver() {
    let src = r#"
        const out = [];
        // Exact -0 and -0.0 preservation + int32 boundaries + large ints + decimals.
        const nz1 = JSON.parse("-0");
        const nz2 = JSON.parse("-0.0");
        const pz = JSON.parse("0");
        out.push(
            Object.is(nz1, -0),
            Object.is(nz2, -0),
            Object.is(pz, 0),
            JSON.parse("-2147483648") === -2147483648,
            JSON.parse("2147483647") === 2147483647,
            JSON.parse("2147483648") === 2147483648,
            JSON.parse("9007199254740991") === 9007199254740991,
            JSON.parse("9007199254740993") === 9007199254740992,
            JSON.parse("123.456") === 123.456,
            JSON.parse("-0.125") === -0.125,
            JSON.parse("1e5") === 100000,
        );

        // Escapes & lone surrogates + valid surrogate pair folding.
        const lone = JSON.parse('"a\\uD800b\\uDC00c"');
        const pair = JSON.parse('"\\uD83D\\uDCA9"');
        out.push(
            lone.length === 5,
            lone.charCodeAt(1) === 0xD800,
            lone.charCodeAt(3) === 0xDC00,
            !lone.isWellFormed(),
            pair === "💩",
            pair.isWellFormed(),
            JSON.parse('"\\b\\f\\n\\r\\t\\"\\\\\\/"') === '\b\f\n\r\t"\\/',
        );

        // Reviver + ES2026 rawJSON source spans.
        const spans = [];
        const revived = JSON.parse('{"big":9007199254740993,"neg":-0,"nested":[1,2]}', (k, v, ctx) => {
            if (ctx && "source" in ctx) spans.push(k + "=" + ctx.source);
            if (k === "big") return ctx.source;
            return v;
        });
        out.push(revived.big === "9007199254740993", Object.is(revived.neg, -0), spans.join(","));

        // Duplicate keys & homogeneous shape-transition prediction.
        const arr = JSON.parse('[{"a":1,"b":2},{"a":3,"b":4},{"a":5,"a":6,"b":7}]');
        out.push(arr[0].a, arr[1].b, arr[2].a, arr[2].b);

        out.join("|");
    "#;
    assert_eq!(
        eval_str(src),
        "true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|true|big=9007199254740993,neg=-0,0=1,1=2|1|4|6|7"
    );
}

#[test]
fn regexp_start_hint_multiline_sticky_unicode() {
    // Verify compile-time StartHint classification directly.
    assert!(matches!(compile("^foo", "").unwrap().start_hint, StartHint::AnchoredStart));
    assert!(matches!(compile("^foo", "m").unwrap().start_hint, StartHint::AsciiLiteral(_)));
    assert!(matches!(compile("(?-m:^foo)", "m").unwrap().start_hint, StartHint::AnchoredStart));
    assert!(matches!(compile(r"\boffset_[xy]\b", "g").unwrap().start_hint, StartHint::AsciiLiteral(_)));
    assert!(matches!(compile(r"\b[a-z_][a-z0-9_]*\b", "gi").unwrap().start_hint, StartHint::AsciiBitmap(_)));
    assert!(matches!(compile("a+b", "").unwrap().start_hint, StartHint::AsciiByte(b'a')));
    assert!(matches!(compile("a", "i").unwrap().start_hint, StartHint::AsciiByteICase(b'a')));

    // Verify exact runtime semantics across /m, /i, /y, /u, /v, inline modifiers & Unicode casefold.
    let src = r#"
        const out = [];
        // /m vs non-/m anchored ^
        out.push(/^foo/.test("bar\nfoo"), /^foo/m.test("bar\nfoo"));
        out.push(/(?m:^foo)/.test("bar\nfoo"), /(?-m:^foo)/m.test("bar\nfoo"));

        // /y sticky must not scan forward past lastIndex
        const sy = /foo/y;
        sy.lastIndex = 1;
        out.push(sy.test("xfoo"), sy.lastIndex, sy.test("xfoo"), sy.lastIndex);
        const sy2 = /^foo/y;
        sy2.lastIndex = 0;
        out.push(sy2.test("foo"));
        sy2.lastIndex = 1;
        out.push(sy2.test("afoo"));

        // /iu long-s (U+017F -> 's'/'S') and Kelvin sign (U+212A -> 'k'/'K') on ASCII input!
        out.push(/\u017f/iu.test("s"), /\u017f/iu.test("S"), /\u017f/i.test("s"));
        out.push(/\u212a/iu.test("k"), /\u212a/iu.test("K"), /\u212a/i.test("k"));
        out.push(/[\u017f]/iu.test("abcSdef"), /[\u212a]/iu.test("xyzK"));

        // /v set subtraction & intersection & string properties
        out.push(/[[a-z]--[aeiou]]/v.exec("aeioux")[0]);
        out.push(/[\q{ab|cd}]/v.exec("xxcdyy")[0]);

        // Quantified prefix /a+b/ must match "aab" (must NOT over-extend AsciiLiteral to "ab")
        out.push(/a+b/.exec("xxxaabyy")[0], /a+b/.exec("xxxaabyy").index);

        // Alternation StartHint bitmap
        out.push(/foo|bar/.exec("zzzbar")[0], /foo|bar/.exec("zzzbar").index);

        // Global replace & exec scratch reuse across nested / repeated calls
        const re = /\boffset_[xy]\b/g;
        out.push("a offset_x b offset_y c".replace(re, "pos"));

        out.join("|");
    "#;
    assert_eq!(
        eval_str(src),
        "false|true|true|false|true|4|false|0|true|false|true|true|false|true|true|false|true|true|x|cd|aab|3|bar|3|a pos b pos c"
    );
}

#[test]
fn vm_template_complete_isolation() {
    // Capture a custom template with a preloaded helper function (and warm its ICs!).
    let mut base = JsRuntime::new();
    base.eval(
        r#"
        function readX(o) { return o.x; }
        globalThis.sharedVal = 10;
        // Warm ICs on readX before capturing template.
        for (let i = 0; i < 10; i++) readX({ x: i });
        "#,
        "tmpl_init.js",
    )
    .expect("base init");
    let tmpl = base.capture_template().expect("capture_template must succeed on idle VM");

    let mut rt_a = JsRuntime::from_template(&tmpl, JsBudget::default());
    let mut rt_b = JsRuntime::from_template(&tmpl, JsBudget::default());

    // Atom allocations can request a safepoint only on their own heap.
    for rt in [&base, &rt_a, &rt_b] {
        assert!(std::rc::Rc::ptr_eq(&rt.vm.atoms.safepoint_threshold, &rt.vm.heap.safepoint_threshold));
    }
    let a = &rt_a.vm.heap.safepoint_threshold;
    assert!(!std::rc::Rc::ptr_eq(a, &base.vm.heap.safepoint_threshold));
    assert!(!std::rc::Rc::ptr_eq(a, &rt_b.vm.heap.safepoint_threshold));

    // Mutate Object.prototype, Array.prototype, globals, shapes, and ICs heavily in Runtime A!
    let a_out = rt_a
        .eval(
            r#"
            Object.prototype.polluted = "A";
            Object.prototype.toJSON = () => "hijacked";
            Array.prototype.extra = 999;
            globalThis.sharedVal = 9999;
            globalThis.onlyInA = true;
            // Drive readX polymorphic + megamorphic in Runtime A.
            const shapes = [
                { a: 1, x: 10 }, { b: 2, x: 20 }, { c: 3, x: 30 },
                { d: 4, x: 40 }, { e: 5, x: 50 }, { f: 6, x: 60 },
            ];
            let s = 0;
            for (const o of shapes) s += readX(o);
            [Object.prototype.polluted, Array.prototype.extra, sharedVal, s, JSON.stringify({})].join("|");
            "#,
            "rt_a.js",
        )
        .expect("rt_a eval");
    assert_eq!(rt_a.to_rust_string(a_out).unwrap(), r#"A|999|9999|210|"hijacked""#);

    // Runtime B cloned from the exact same template MUST see completely pristine state!
    let b_out = rt_b
        .eval(
            r#"
            [
                "polluted" in Object.prototype,
                "toJSON" in Object.prototype,
                "extra" in Array.prototype,
                sharedVal,
                typeof onlyInA,
                readX({ x: 77 }),
                JSON.stringify({ k: 1 }),
            ].join("|");
            "#,
            "rt_b.js",
        )
        .expect("rt_b eval");
    assert_eq!(rt_b.to_rust_string(b_out).unwrap(), r#"false|false|false|10|undefined|77|{"k":1}"#);

    // Also verify default JsRuntime::new() template isolation across runtimes.
    let mut d1 = JsRuntime::new();
    let mut d2 = JsRuntime::new();
    d1.eval("Object.prototype.x = 123; Math.sin = () => -1;", "d1.js").unwrap();
    let d2_check = d2.eval("('x' in Object.prototype) + ',' + (Math.sin(0) === 0)", "d2.js").unwrap();
    assert_eq!(d2.to_rust_string(d2_check).unwrap(), "false,true");
}

#[test]
fn gc_atoms_preserves_all_bytecode_atoms() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let v = rt
        .eval(
            r#"
            function dynamicWork(n) {
                let sum = 0;
                const sym = Symbol("unique_gc_sym");
                class Box {
                    #secret = 7;
                    constructor(v) { this.custom_prop_alpha = v; this[sym] = v * 2; }
                    read() { return this.#secret + this.custom_prop_alpha + this[sym]; }
                }
                for (let i = 0; i < n; i++) {
                    const b = new Box(i);
                    const obj = { dyn_field_beta: b.read(), dyn_field_gamma: i };
                    // Exercise eval_sites, dynamic_vars (with), private keys, and ICs under stress_gc.
                    with (obj) {
                        sum += dyn_field_beta + dyn_field_gamma;
                    }
                    if (i === 5) {
                        sum += eval("dyn_local_eval_val = 100");
                    }
                }
                return sum + dyn_local_eval_val;
            }
            dynamicWork(12);
            "#,
            "gc_atoms.js",
        )
        .unwrap_or_else(|e| panic!("eval failed: {}", rt.describe_exception(&e)));
    // sum over i=0..12 of (7 + 3*i + i) = 12*7 + 4*(11*12/2) = 84 + 264 = 348; + 100 (eval) + 100 = 548
    assert_eq!(v.as_int(), Some(548));
}
