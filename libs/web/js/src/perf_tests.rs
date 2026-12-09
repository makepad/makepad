//! Targeted unit tests for Slices 4 & 5: peephole optimizer, superinstructions,
//! TypedArray inline fast paths, JumpBack fuel, iterative Ropes, UTF-8 string
//! search, and dense Array fast paths + callback mutation deopts.

use crate::atom::AtomTable;
use crate::bytecode::{JsBudget, Op};
use crate::error::JsException;
use crate::gc::GcHeap;
use crate::{JsRuntime, JsValue};

fn eval_str(src: &str) -> String {
    let mut rt = JsRuntime::new();
    let v = rt.eval(src, "perf_test.js").unwrap_or_else(|e| panic!("eval failed: {}", rt.describe_exception(&e)));
    rt.to_rust_string(v).unwrap()
}

fn compile_first_fn_ops(src: &str) -> Vec<Op> {
    let mut atoms = AtomTable::new();
    let mut heap = GcHeap::new();
    // The ops of the first function as its eager compile makes them.
    heap.lazy_functions = false;
    let fname = heap.alloc_string("test.js".into());
    let (ast, root) = crate::parser::parse_script(src, &mut atoms).unwrap();
    let script = crate::compiler::compile_script(&ast, root, &atoms, &mut heap, fname).unwrap();
    let child = heap.func(script).children[0];
    heap.func(child).ops.to_vec()
}

#[test]
fn peephole_eval_order_lhs_mutated_in_rhs() {
    let src = r#"
        function test() {
            let x = 1;
            x += (x = 10, 5);
            let s = "a";
            s += (s = "WRONG", "b");
            const arr = [10, 20, 30];
            let sum = 0;
            for (let i = 0; i < arr.length; i++) {
                sum += arr[i];
            }
            return [x, s, sum].join(",");
        }
        test();
    "#;
    let ops = compile_first_fn_ops(src);
    assert!(ops.iter().any(|op| matches!(op, Op::AddLocalPop(_))), "expected AddLocalPop in {ops:?}");
    assert!(ops.iter().any(|op| matches!(op, Op::GetLocalElem(_, _))), "expected GetLocalElem in {ops:?}");
    assert_eq!(eval_str(src), "6,ab,60");
}

#[test]
fn peephole_inc_local_overflow_and_bigint() {
    let src = r#"
        function test() {
            let a = 2147483647;
            a++;
            let b = -2147483648;
            b--;
            let big = 1n;
            big++;
            big++;
            big--;
            let str = "5";
            str++;
            let obj = { valueOf() { return 41; } };
            obj++;
            let symThrew = false;
            let sym = Symbol("k");
            try { sym++; } catch (e) { symThrew = e instanceof TypeError && typeof sym === "symbol"; }
            const fns = [];
            for (let i = 0; i < 4; i++) {
                fns.push(() => i);
            }
            const captured = fns.map(f => f()).join("-");
            return [a, b, big.toString(), str, obj, symThrew, captured].join("|");
        }
        test();
    "#;
    let ops = compile_first_fn_ops(src);
    assert!(ops.iter().any(|op| matches!(op, Op::IncLocal(_))), "expected IncLocal in {ops:?}");
    assert!(ops.iter().any(|op| matches!(op, Op::DecLocal(_))), "expected DecLocal in {ops:?}");
    assert!(ops.iter().any(|op| matches!(op, Op::CloseUpvalue(_))), "captured for-let must keep CloseUpvalue");
    assert_eq!(eval_str(src), "2147483648|-2147483649|2|6|42|true|0-1-2-3");
}

#[test]
fn peephole_jump_into_middle_prevented() {
    // 1. Branch targets landing right before Pop / SetLocal / Add must not break
    //    semantics, and strict_ranges around class computed keys in sloppy mode
    //    must stay exact after peephole compaction.
    let src = r#"
        function test(flag) {
            let out = [];
            let v = flag ? 10 : 20;
            out.push(v);
            try {
                let k = 1;
                if (flag) { throw new Error("boom"); }
                k = k + 2;
                out.push(k);
            } catch (e) {
                out.push(e.message);
            } finally {
                out.push("fin");
            }
            // Sloppy enclosing function with strict_ranges inside class heritage & computed keys.
            let strictCaught = false;
            try {
                class C {
                    [(undeclared_in_class_key = 1)]() {}
                }
                void C;
            } catch (e) {
                strictCaught = e instanceof ReferenceError;
            }
            // Sloppy code right after class remains sloppy.
            sloppy_global_ok = 77;
            out.push(strictCaught);
            out.push(sloppy_global_ok);
            return out.join(",");
        }
        test(true) + ";" + test(false);
    "#;
    assert_eq!(eval_str(src), "10,boom,fin,true,77;20,3,fin,true,77");
}

#[test]
fn typed_array_fast_elem_detached_and_rab() {
    let mut rt = JsRuntime::new();
    let res = rt.eval(r#"
        function testTyped() {
            const i8 = new Int8Array(2); i8[0] = -129; i8[1] = 127;
            const u8 = new Uint8Array(2); u8[0] = 257; u8[1] = 255;
            const u8c = new Uint8ClampedArray(4); u8c[0] = -5; u8c[1] = 2.5; u8c[2] = 3.5; u8c[3] = NaN;
            const i16 = new Int16Array(2); i16[0] = -32768; i16[1] = 32767;
            const u16 = new Uint16Array(2); u16[0] = 65535; u16[1] = 65536;
            const i32 = new Int32Array(2); i32[0] = -2147483648; i32[1] = 2147483647;
            const u32 = new Uint32Array(2); u32[0] = 4294967295; u32[1] = 123;
            const f32 = new Float32Array(2); f32[0] = 1.5; f32[1] = NaN;
            const f64 = new Float64Array(3); f64[0] = -0; f64[1] = 3.25; f64[2] = NaN;
            const bi = new BigInt64Array(1); bi[0] = 9007199254740993n;
            const out = [
                i8[0], i8[1], u8[0], u8[1],
                u8c[0], u8c[1], u8c[2], u8c[3],
                i16[0], i16[1], u16[0], u16[1],
                i32[0], i32[1], u32[0], u32[1],
                f32[0], Number.isNaN(f32[1]),
                Object.is(f64[0], -0), f64[1], Number.isNaN(f64[2]),
                bi[0].toString(),
            ];

            // Resizable ArrayBuffer: fixed & length-tracking views, shrink OOB & regrow.
            const rab = new ArrayBuffer(16, { maxByteLength: 32 });
            const fixed = new Int32Array(rab, 0, 4);
            const track = new Int32Array(rab);
            fixed[3] = 99;
            out.push(track[3]);
            rab.resize(8);
            out.push(fixed[0] === undefined, track.length, track[1]);
            rab.resize(20);
            fixed[3] = 1234;
            out.push(fixed[3], track.length);

            // SharedArrayBuffer read/write.
            const sab = new SharedArrayBuffer(8);
            const sv = new Int32Array(sab);
            sv[0] = 42;
            sv[1] = -7;
            out.push(sv[0], sv[1]);

            // ImmutableArrayBuffer: reads succeed, strict writes throw TypeError.
            const ab = new ArrayBuffer(8);
            const tmp = new Uint8Array(ab);
            tmp[0] = 77;
            const imm = ab.transferToImmutable();
            const iv = new Uint8Array(imm);
            let immStrictThrew = false;
            (function() {
                "use strict";
                try { iv[0] = 1; } catch (e) { immStrictThrew = e instanceof TypeError; }
            })();
            iv[0] = 2; // sloppy: ignored
            out.push(iv[0], immStrictThrew);
            return out.join(",");
        }
        testTyped();
    "#, "typed.js").unwrap();
    assert_eq!(
        rt.to_rust_string(res).unwrap(),
        "127,127,1,255,0,2,4,0,-32768,32767,65535,0,-2147483648,2147483647,4294967295,123,1.5,true,true,3.25,true,9007199254740993,99,true,2,0,1234,5,42,-7,77,true"
    );

    // Detached ArrayBuffer read/write via host detach hook.
    rt.eval("globalThis.buf = new ArrayBuffer(16); globalThis.view = new Int32Array(buf); view[0] = 55;", "detach1.js").unwrap();
    let buf_id = rt.get_global("buf").as_obj().unwrap();
    assert!(rt.detach_array_buffer(buf_id));
    let after = rt.eval(r#"
        function checkDetached() {
            const r1 = view[0];
            view[0] = 99;
            const r2 = view[0];
            return String(r1) + "," + String(r2);
        }
        checkDetached();
    "#, "detach2.js").unwrap();
    assert_eq!(rt.to_rust_string(after).unwrap(), "undefined,undefined");
}

#[test]
fn jump_back_fuel_budget() {
    let ops = compile_first_fn_ops("function f() { for (let i = 0; i < 10; i++) {} }");
    assert!(ops.iter().any(|op| matches!(op, Op::JumpBack(_))), "expected JumpBack in {ops:?}");

    for loop_src in [
        "while (true) {}",
        "for (let i = 0; ; i++) {}",
        "for (;;) {}",
        "do {} while (true);",
        "function work() { for (let i=0; i<10; i++) {} } for (;;) { work(); }",
    ] {
        let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 50, ..JsBudget::default() });
        let err = rt.eval(loop_src, "fuel.js").expect_err("infinite loop must hit budget");
        assert!(matches!(err, JsException::BudgetExceeded), "expected BudgetExceeded for `{loop_src}`, got {err:?}");
        assert_eq!(rt.last_ops_used(), 50, "exact ops_remaining consumed for `{loop_src}`");
    }
    let mut rt = JsRuntime::new();
    let request = rt.register_native_fn("requestGC", 0, |cx, _, _| {
        let before = cx.vm.heap.gc_runs;
        cx.vm.heap.gc_needed = true;
        Ok(JsValue::from_f64(before as f64))
    });
    rt.set_global("requestGC", JsValue::from_obj(request));
    let observed = rt.register_native_fn("collections", 0, |cx, _, _| {
        Ok(JsValue::from_f64(cx.vm.heap.gc_runs as f64))
    });
    rt.set_global("collections", JsValue::from_obj(observed));
    let delta = rt.eval("let old = requestGC(); for (let i=0; i<1; i++) {} collections() - old", "request.js").unwrap();
    assert_eq!(delta.as_number(), Some(1.0), "the first back edge services a native callback's GC request");
}

#[test]
fn rope_deep_100k_no_stack_overflow() {
    let mut rt = JsRuntime::new();
    let v = rt.eval(r#"
        function build100k() {
            let s = "";
            for (let i = 0; i < 100000; i++) {
                s += (i & 1) === 0 ? "x" : "y";
            }
            const lenBefore = s.length;
            const head = s.slice(0, 8);
            const mid = s.slice(50000, 50008);
            const tail = s.slice(99992);
            const eq = s === "xy".repeat(50000);
            const idx = s.indexOf("xyxy", 75000);
            return [lenBefore, head, mid, tail, eq, idx].join("|");
        }
        globalThis.kept = (function() {
            let s = "";
            for (let i = 0; i < 2000; i++) s += "ab";
            return s;
        })();
        build100k();
    "#, "rope100k.js").unwrap();
    assert_eq!(rt.to_rust_string(v).unwrap(), "100000|xyxyxyxy|xyxyxyxy|xyxyxyxy|true|75000");

    // Verify GC traces unflattened ropes, then reclaims intermediate rope nodes once flattened.
    rt.collect_garbage(None);
    let before_flatten = rt.heap_stats().strings;
    let check = rt.eval("kept.slice(0, 4) + ':' + kept.length", "rope_gc.js").unwrap();
    assert_eq!(rt.to_rust_string(check).unwrap(), "abab:4000");
    rt.collect_garbage(None);
    let after_flatten = rt.heap_stats().strings;
    assert!(after_flatten + 1000 < before_flatten, "flattening should let GC reclaim rope nodes ({before_flatten} -> {after_flatten})");

    // Stress GC during rope construction.
    let mut stress = JsRuntime::new();
    stress.set_stress_gc(true);
    let sv = stress.eval(r#"
        function stressRope() {
            let s = "";
            for (let i = 0; i < 150; i++) s += "abc";
            return s.length + ":" + s.slice(0, 6) + ":" + (s === "abc".repeat(150));
        }
        stressRope();
    "#, "rope_stress.js").unwrap();
    assert_eq!(stress.to_rust_string(sv).unwrap(), "450:abcabc:true");
}

#[test]
fn rope_surrogate_pair_boundary() {
    let src = r#"
        const small = "\uD83D" + "\uDCA9";
        const longLeft = "a".repeat(40) + "\uD83D";
        const longRight = "\uDCA9" + "b".repeat(40);
        const longJoined = longLeft + longRight;
        const loneHi = "a".repeat(40) + "\uD83D" + "b".repeat(40);
        const revPair = "\uDCA9" + "\uD83D";
        [
            small === "💩",
            small.isWellFormed(),
            small.length,
            small.codePointAt(0) === 0x1F4A9,
            longJoined.isWellFormed(),
            longJoined.length,
            longJoined.indexOf("💩"),
            longJoined.codePointAt(40) === 0x1F4A9,
            loneHi.isWellFormed(),
            revPair.isWellFormed(),
        ].join(",");
    "#;
    assert_eq!(eval_str(src), "true,true,2,true,true,82,40,true,false,false");
}

#[test]
fn string_search_ascii_and_unicode_and_lone_surrogates() {
    let src = r#"
        const a = "alpha_beta_gamma_beta";
        const u = "héllo_日本語_βeta_日本語";
        const e = "a💩b💩c"; // UTF-16: [0:'a', 1:D83D, 2:DCA9, 3:'b', 4:D83D, 5:DCA9, 6:'c']
        const lone = "x\uD800y\uDC00z\uD800";
        [
            // ASCII
            a.indexOf("beta"), a.indexOf("beta", 7), a.lastIndexOf("beta"), a.lastIndexOf("beta", 10),
            a.includes("gamma"), a.startsWith("beta", 6), a.endsWith("beta", 10),
            "ABC123".toLowerCase(), "abc123".toLowerCase(), "ABC123".toUpperCase(),
            String.fromCharCode(65), String.fromCharCode(65, 66, 67),
            // BMP Unicode
            u.indexOf("日本語"), u.indexOf("日本語", 7), u.lastIndexOf("日本語"), u.lastIndexOf("日本語", 14),
            u.includes("βeta", 10), u.startsWith("日本語", 6), u.endsWith("日本語", 9),
            // Astral emoji & surrogate-pair boundary offsets
            e.indexOf("", 2), e.indexOf("b", 2), e.indexOf("💩", 1), e.indexOf("💩", 2),
            e.lastIndexOf("💩", 1), e.lastIndexOf("💩", 2), e.lastIndexOf("a", 2),
            e.startsWith("💩", 1), e.startsWith("💩", 2),
            e.endsWith("a", 2), e.endsWith("💩", 2), e.endsWith("💩", 3),
            e.slice(1, 2).charCodeAt(0) === 0xD83D,
            e.slice(1, 3) === "💩",
            // Lone surrogates
            lone.indexOf("\uD800"), lone.indexOf("\uD800", 2), lone.lastIndexOf("\uD800"),
            lone.includes("\uDC00"), lone.startsWith("\uD800", 1), lone.endsWith("\uDC00", 4),
        ].join(",");
    "#;
    assert_eq!(
        eval_str(src),
        "6,17,17,6,true,true,true,abc123,abc123,ABC123,A,ABC,6,15,15,6,true,true,true,2,3,1,4,1,1,0,true,false,false,false,true,true,true,1,5,5,true,true,true"
    );
}

#[test]
fn array_callback_mutation_deopt() {
    let src = r#"
        let res1, res2, res3, res4, res5;
        try {
            // 1. Delete upcoming element during map; proto getter must fire on the hole.
            let getterHits = 0;
            Object.defineProperty(Array.prototype, 2, {
                configurable: true,
                get() { getterHits++; return 200; },
            });
            const a1 = [10, 20, 30, 40];
            const m1 = a1.map((v, i, arr) => {
                if (i === 0) delete arr[2];
                if (i === 1) arr.length = 3; // truncates index 3 (no proto[3], so skipped)
                return v + 1;
            });
            res1 = [m1.length, m1[0], m1[1], m1[2], 3 in m1, getterHits].join(",");

            // 2. Mutate into dictionary accessor mid-filter.
            const a2 = [1, 2, 3, 4];
            const f2 = a2.filter((v, i, arr) => {
                if (i === 0) Object.defineProperty(arr, 1, { get() { return 99; }, configurable: true });
                return v > 10;
            });
            res2 = f2.join(":");

            // 3. Delete element mid-reduce & mid-reduceRight.
            const a3 = [1, 2, 3, 4];
            res3 = a3.reduce((acc, v, i, arr) => {
                if (i === 0) delete arr[3];
                return acc + v;
            }, 0);
            const a4 = [1, 2, 3, 4];
            res4 = a4.reduceRight((acc, v, i, arr) => {
                if (i === 3) delete arr[1];
                return acc + v;
            }, 0);

            // 4. find visits deleted holes (hitting proto getter at index 2).
            const a5 = [1, 2, 3];
            res5 = a5.find((v, i, arr) => {
                if (i === 0) delete arr[2];
                return v === 200;
            });
        } finally {
            delete Array.prototype[2];
        }
        [res1, res2, res3, res4, res5].join(",");
    "#;
    assert_eq!(eval_str(src), "4,11,21,201,false,1,99,6,8,200");
}

#[test]
fn array_dense_indexof_nan_negzero_holes() {
    let src = r#"
        const out = [
            [0, 1].indexOf(-0),
            [-0, 1].indexOf(0),
            [NaN, 1].indexOf(NaN),
            [NaN, 1].lastIndexOf(NaN),
            [NaN, 1].includes(NaN),
            [-0, 1].includes(0),
            [1, , 3].includes(undefined),
            [1, 2, 3].fill(9, 1, 3).join("-"),
            [1, 2].concat([3, 4], 5).join("-"),
            [10, 2, 1, -5, 0].sort().join(","),
            ["banana", "apple", "cherry"].sort().join(","),
            [1, 2, 3].toReversed().join(","),
            [1, 2, 3].with(1, 99).join(","),
        ];
        try {
            Array.prototype[1] = 42;
            const sparse = [1, , 3];
            out.push(
                sparse.indexOf(42),
                sparse.lastIndexOf(42),
                sparse.includes(42),
                sparse.includes(undefined),
                sparse.join("|"),
                sparse.toReversed().join("|"),
                sparse.with(0, 7).join("|"),
            );
        } finally {
            delete Array.prototype[1];
        }
        out.join(";");
    "#;
    assert_eq!(
        eval_str(src),
        "0;0;-1;-1;true;true;true;1-9-9;1-2-3-4-5;-5,0,1,10,2;apple,banana,cherry;3,2,1;1,99,3;1;1;true;false;1|42|3;3|42|1;7|42|3"
    );
    // Double check `JsValue::from_i32` smoke.
    let _ = JsValue::from_i32(0);
}

#[test]
fn js_typed_array_fast_flag_tracks_shared_resizable_immutable_buffers() {
    use crate::gc::{HAS_IMMUTABLE, HAS_RESIZABLE, HAS_SHARED};
    let mut rt = JsRuntime::new();
    assert_eq!(rt.vm.heap.buffer_flags, 0);
    for (script, flags) in [
        ("var shared = new SharedArrayBuffer(4);", HAS_SHARED),
        ("var resize = new ArrayBuffer(4, {maxByteLength: 8});", HAS_SHARED | HAS_RESIZABLE),
        ("var frozen = new ArrayBuffer(4).transferToImmutable();", HAS_SHARED | HAS_RESIZABLE | HAS_IMMUTABLE),
    ] {
        rt.eval(script, "buffers.js").unwrap();
        assert_eq!(rt.vm.heap.buffer_flags, flags);
    }
    let got = rt.eval("var view = new Uint8Array(frozen); view[0] = 9; view[0]", "view.js").unwrap();
    assert_eq!(got.as_number(), Some(0.0));
    rt.eval("shared = resize = null;", "release.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(rt.vm.heap.buffer_flags, HAS_IMMUTABLE);
    rt.eval("view = frozen = null;", "release.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(rt.vm.heap.buffer_flags, 0);
}

#[test]
fn js_new_array_preserves_vm_stack_capacity() {
    let mut rt = JsRuntime::new();
    rt.vm.stack.reserve(1024);
    let capacity = rt.vm.stack.capacity();
    let backing = rt.vm.stack.as_ptr();
    let value = rt.eval("function f(x) { return [[x,,x+1], []]; } f(4).join('|')", "literal.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "4,,5|");
    assert_eq!(rt.vm.stack.capacity(), capacity);
    assert_eq!(rt.vm.stack.as_ptr(), backing);
}
