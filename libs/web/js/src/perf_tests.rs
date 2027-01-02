//! Targeted unit tests for Slices 4 & 5: peephole optimizer, superinstructions,
//! TypedArray inline fast paths, JumpBack fuel, iterative Ropes, UTF-8 string
//! search, and dense Array fast paths + callback mutation deopts.

use crate::atom::AtomTable;
use crate::bytecode::JsBudget;
use crate::reg_bytecode::{bit_imm, inc_dec, Insn, Opcode as O};
use crate::error::JsException;
use crate::gc::GcHeap;
use crate::{JsRuntime, JsValue};

fn eval_str(src: &str) -> String {
    let mut rt = JsRuntime::new();
    let v = rt.eval(src, "perf_test.js").unwrap_or_else(|e| panic!("eval failed: {}", rt.describe_exception(&e)));
    rt.to_rust_string(v).unwrap()
}

#[test]
fn host_names_share_only_exact_live_strings() {
    let mut rt = JsRuntime::new();
    let first = rt.vm.name_string("div");
    let bytes = rt.vm.heap.allocated_bytes;
    assert_eq!(rt.vm.name_string("div"), first);
    assert_eq!(rt.vm.heap.allocated_bytes, bytes);
    for name in ["dev", "div", "", "é", "custom-element-with-a-long-name"] {
        let value = rt.vm.name_string(name);
        assert_eq!(rt.to_rust_string(value).unwrap(), name);
    }
    rt.collect_garbage(None);
    assert!(rt.vm.heap.recent_names.iter().all(Option::is_none));
    let value = rt.vm.name_string("div");
    assert_eq!(rt.to_rust_string(value).unwrap(), "div");
}

#[test]
fn dense_includes_charges_through_the_first_match_or_end() {
    let mut rt = JsRuntime::new();
    let includes = rt.eval("var a = Array(65).fill(0); a[64] = NaN; a.includes", "search.js").unwrap();
    let a = rt.get_global("a");
    let nan = JsValue::from_f64(f64::NAN);
    let mut search = |v, fuel| rt.vm.jit_builtin_call(includes, a, &[v], fuel);
    assert_eq!(search(nan, 1), None);
    assert_eq!(search(nan, 2), Some((JsValue::TRUE, 2)));
    assert_eq!(search(JsValue::ZERO, 1), Some((JsValue::TRUE, 1)));
    assert_eq!(search(JsValue::TRUE, 2), Some((JsValue::FALSE, 2)));
    rt.eval("delete a[1]", "hole.js").unwrap();
    assert_eq!(rt.vm.jit_builtin_call(includes, a, &[nan], 2), None);
}

#[test]
fn shared_cells_trace_closed_values_and_cycles_across_minor_and_full_gc() {
    let mut rt = JsRuntime::new();
    rt.vm.heap.stress_minor_gc(true);
    rt.eval(r#"
        function make(value) {
            function read() { return value === read ? 1 : value.n; }
            return { read, set(v) { value = v || read; } };
        }
        var cell = make({n: 7});
    "#, "cells.js").unwrap();
    for (update, expected) in [("", 7), ("cell.set({n: 9})", 9), ("cell.set(null)", 1)] {
        rt.eval(update, "update.js").unwrap();
        rt.collect_garbage(None);
        assert_eq!(rt.eval("cell.read()", "read.js").unwrap().as_int(), Some(expected));
    }
    assert!(rt.vm.heap.minor_gc_runs() > 0);
}

/// The instructions of the first function as its eager compile makes them.
fn compile_first_fn_ops(src: &str) -> Vec<Insn> {
    let mut atoms = AtomTable::new();
    let mut heap = GcHeap::new();
    // The ops of the first function as its eager compile makes them.
    heap.lazy_functions = false;
    let fname = heap.alloc_string("test.js".into());
    let (ast, root) = crate::parser::parse_script_with_lazy(src, &mut atoms, false).unwrap();
    let script = crate::compiler::compile_script(&ast, root, &atoms, &mut heap, fname).unwrap();
    let child = heap.func(script).children[0];
    crate::reg_bytecode::insns(&heap.func(child).ops).map(|(_, insn)| insn).collect()
}

fn has(ops: &[Insn], op: O, a: u32, b: u32, c: u32) -> bool {
    ops.contains(&Insn { op, a, b, c })
}

#[test]
fn optional_chain_saves_receivers_only_for_calls() {
    let ops = compile_first_fn_ops("function read(o) { return o?.x?.y; }");
    assert_eq!(ops.iter().filter(|i| i.op == O::JmpNullish).count(), 2);
    // Both branches share one undefined result. Neither read initializes a receiver.
    assert_eq!(ops.iter().filter(|i| i.op == O::LoadSpecial).count(), 1);
    let src = r#"
        let n = 0;
        const o = { child: {
            x: 7, read() { return this.x; },
            make() { return function() { 'use strict'; return this === undefined; }; }
        }};
        [o?.child?.read?.(), (o?.child.read)(), o?.child['read']?.(),
         o.child.read?.(), o?.child.make()?.(), o?.missing?.[++n],
         o?.missing?.(++n), delete o?.missing?.[++n], n].join();
    "#;
    assert_eq!(eval_str(src), "7,7,7,7,true,,,true,0");
}

#[test]
fn scope_probes_linear_in_wrapper_size() {
    use crate::scope::SCOPE_PROBES;
    use std::fmt::Write;

    fn probes(n: usize) -> usize {
        let mut src = String::from("(function(_){var window=this;");
        for i in 0..n {
            write!(src, "var v{i}=function(a){{return _.x(a)+window.y+Math.max(a,v{})}};", (i + 1) % n).unwrap();
        }
        src.push_str("})({})");
        // The wrapper declares two identifiers. Each row has eleven,
        // counting the property names x, y and max.
        let identifier_tokens = 2 + 11 * n;
        SCOPE_PROBES.with(|p| p.set(0));
        compile_first_fn_ops(&src);
        let count = SCOPE_PROBES.with(|p| p.get());
        assert!(count > 0 && count <= 12 * identifier_tokens, "{n} names, {count} probes");
        count
    }

    let small = probes(2000);
    let large = probes(4000);
    assert!(large * 10 <= small * 23, "scope probes grew from {small} to {large}");
}

#[test]
fn scope_index_preserves_shadowing_and_reserved_parameter_slots() {
    use crate::atom::Atom;
    use crate::scope::{BindingKind, Resolved, ScopeChain};

    let mut chain = ScopeChain::default();
    let name = Atom::ARGUMENTS;
    chain.push_func();
    chain.push_scope(false);
    chain.reserve_slots(2);
    chain.declare(name, BindingKind::FuncName).unwrap();
    chain.push_scope(false);
    chain.declare_at(name, BindingKind::Param, 0);
    chain.declare_at(name, BindingKind::Param, 1);
    assert_eq!(chain.declared_here(name).unwrap().slot, 0);
    let temp = chain.alloc_temp().unwrap();
    chain.free_temp(temp);
    chain.push_scope(false);
    let slot = chain.declare(name, BindingKind::Let).unwrap();
    assert_eq!(slot, temp);
    assert!(chain.check_var_collision(name, 2));
    let hidden = chain.hide_from(2);
    assert!(!chain.check_var_collision(name, 2));
    assert!(matches!(chain.resolve(name), Ok(Resolved::Local { slot: 1, .. })));
    chain.push_func();
    chain.push_scope(false);
    assert!(matches!(chain.resolve(name), Ok(Resolved::Upvalue { index: 0, .. })));
    chain.declare(name, BindingKind::Var).unwrap();
    let (_, captures) = chain.pop_func();
    assert!(captures[0].is_local && captures[0].index == 1);
    chain.unhide(&hidden);
    assert!(matches!(chain.resolve(name), Ok(Resolved::Local { check_tdz: true, .. })));
    chain.mark_initialized(name);
    assert!(matches!(chain.resolve(name), Ok(Resolved::Local { check_tdz: false, .. })));
    assert!(!chain.pop_scope().locals[0].captured);
    let params = chain.pop_scope();
    assert!(!params.locals[0].captured && params.locals[1].captured);
    assert!(matches!(chain.resolve(name), Ok(Resolved::Local { kind: BindingKind::FuncName, .. })));
    let env = chain.alloc_temp().unwrap();
    chain.set_dynamic_env(env, false);
    let site = chain.snapshot_eval_bindings(true, false).unwrap();
    assert_eq!(site.envs[0].desc.index, env);
    assert!(chain.pop_scope().locals[1].captured);
}

#[test]
fn upvalue_limit_never_falls_back_to_global() {
    use crate::atom::Atom;
    use crate::scope::{BindingKind, Resolved, ScopeChain, TooManyUpvalues};

    let mut chain = ScopeChain::default();
    chain.push_func();
    chain.push_scope(false);
    chain.declare(Atom::THIS, BindingKind::Var).unwrap();
    chain.declare(Atom::ARGUMENTS, BindingKind::Var).unwrap();
    chain.push_func();
    // Seed all but one slot directly to exercise the boundary in linear time.
    let bindings: Vec<_> = (0..=u16::MAX).map(|i| (Atom(1000 + u32::from(i)), BindingKind::Var)).collect();
    chain.seed_module(&bindings[..bindings.len() - 2]).unwrap();
    let last = Resolved::Upvalue { index: u16::MAX - 1, kind: BindingKind::Var };
    assert_eq!(chain.resolve(Atom::THIS), Ok(last.clone()));
    assert_eq!(chain.resolve(Atom::ARGUMENTS), Err(TooManyUpvalues));
    assert_eq!(chain.resolve(Atom::THIS), Ok(last));
    assert_eq!(chain.resolve(Atom::EVAL), Ok(Resolved::Global));

    let mut atoms = AtomTable::new();
    let mut heap = GcHeap::new();
    let module = crate::parser::parse_module("", &mut atoms).unwrap();
    let mode = crate::compiler::CompileMode::Module(crate::module::ModuleId(0), &bindings);
    let file = heap.alloc_string("test.mjs".into());
    let err = crate::compiler::compile(&module.ast, module.root, &atoms, &mut heap, file, mode).unwrap_err();
    assert_eq!(err.message, "Too many upvalues in one function");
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
    // `sum += arr[i]`: the element read takes both locals in place and the
    // sum adds into its own register.
    assert!(
        ops.windows(2).any(|p| matches!(p, [Insn { op: O::GetElem, a: t, .. }, Insn { op: O::Add, a, b, c }] if a == b && c == t)),
        "expected GetElem into an in-place Add in {ops:?}"
    );
    assert_eq!(eval_str(src), "6,ab,60");
}

#[test]
fn bitwise_immediates_preserve_coercion_and_branch_targets() {
    let src = r#"
        function mask(x, flag) {
            return [x & 255, x | 16, x & (flag ? 3 : 7)].join(",");
        }
        let calls = 0;
        const obj = { valueOf() { calls++; return 4294967309.75; } };
        [mask(obj, true), calls, mask("13", false)].join(";");
    "#;
    let ops = compile_first_fn_ops(src);
    assert!(ops.iter().any(|i| i.op == O::BitAndK && i.b == 0), "`x & 255` takes its constant in place: {ops:?}");
    let or16 = bit_imm::pack(bit_imm::OR, 16) as u32;
    assert!(ops.iter().any(|i| i.op == O::BitImm && i.b == 0 && i.c == or16), "`x | 16` is an immediate: {ops:?}");
    assert!(ops.iter().any(|i| i.op == O::BitAnd), "a branch enters the final BitAnd: {ops:?}");
    assert_eq!(eval_str(src), "13,29,1;3;13,29,5");
}

#[test]
fn local_pair_loop_preserves_numeric_results_and_coercion_order() {
    let src = r#"
        function sum(a, b, n) {
            for (let i = 0; i < n; i++) a += b;
            return a;
        }
        let log = "";
        let limit = { valueOf() { log += "n"; return 2; } };
        let term = { valueOf() { log += "b"; return 3; } };
        let threw = false;
        try { sum(0, Symbol(), 1); } catch (e) { threw = e instanceof TypeError; }
        [sum(2147483647, 1, 2), sum(1.5, 0.25, 2), sum(3, 5, NaN),
         sum(1n, 2n, 2), sum("x", "y", 2), sum(0, term, limit), log, threw].join("|");
    "#;
    let ops = compile_first_fn_ops(src);
    // `i < n` compares the locals in place; `a += b` adds the parameters in place.
    assert!(ops.iter().any(|i| matches!(i.op, O::JmpFalseLt | O::IncJmpBackLt) && i.b == 2), "{ops:?}");
    assert!(has(&ops, O::Add, 0, 0, 1), "{ops:?}");
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let value = rt.eval(src, "local_pair.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "2147483649|2|3|5|xyy|6|nbnbn|true");
}

#[test]
fn local_pair_arithmetic_preserves_operands_and_coercion() {
    let src = r#"
        function pair(a, b) { return [a*b, a/b].join(","); }
        let log = "";
        const lhs = {valueOf() { log += "l"; return 6; }};
        const rhs = {valueOf() { log += "r"; return 2; }};
        let threw = false;
        try { pair(lhs, 1n); } catch (e) { threw = e instanceof TypeError; }
        function sign(a, b) { return 1/(a*b); }
        [pair(1073741824, 4), pair(1, 0), pair(9n, 2n), pair(lhs, rhs),
         sign(-4, 0), log, threw].join("|");
    "#;
    let ops = compile_first_fn_ops(src);
    assert!(ops.iter().any(|i| i.op == O::Mul && (i.b, i.c) == (0, 1)), "{ops:?}");
    assert!(ops.iter().any(|i| i.op == O::Div && (i.b, i.c) == (0, 1)), "{ops:?}");
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let value = rt.eval(src, "arithmetic.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "4294967296,268435456|0,Infinity|18,4|12,3|-Infinity|llrlr|true");
}

#[test]
fn numbers_are_int32_exactly_when_they_can_be() {
    let edge = i32::MAX as f64;
    for n in [0.0, 1.0, -1.0, 1048576.0, edge, -edge, -edge - 1.0] {
        assert_eq!(JsValue::number(n).as_int(), Some(n as i32));
    }
    let wide = [edge + 1.0, -edge - 2.0, 4294967296.0, 4294967297.0, 2251799813685248.0, 6755399441055744.0, 1e300];
    for n in wide.into_iter().chain([-0.0, 0.5, -1.5, 0.1, 5e-324, f64::INFINITY, f64::NEG_INFINITY]) {
        let v = JsValue::number(n);
        assert_eq!((v.as_int(), v.as_number().unwrap().to_bits()), (None, n.to_bits()));
    }
    for nan in [f64::NAN, -f64::NAN, f64::from_bits(0xFFFF_FFFF_FFFF_FFFF)] {
        assert_eq!(JsValue::number(nan).bits(), JsValue::NAN.bits());
    }
}

#[test]
fn local_pair_updates_keep_prefix_and_postfix_values() {
    let src = r#"
        function read(a, i) {
            return [a[++i], a[i++], i, a[--i], a[i--], i].join(",");
        }
        let calls = 0;
        const obj = {valueOf() { ++calls; return 0; }};
        const a = {1: "x", 2147483648: "y"};
        [read(a, 0), read(a, obj), calls, read(a, 2147483647), read(a, 0n)].join("|");
    "#;
    let ops = compile_first_fn_ops(src);
    // `a[++i]` steps the parameter in place and reads with it as the key;
    // `a[i++]` steps it too and reads with the old numeric value.
    let inc = inc_dec::INC as u32;
    assert!(
        ops.windows(2).any(|p| matches!(p, [Insn { op: O::IncDec, a: 1, b: 1, c }, Insn { op: O::GetElem, b: 0, c: 1, .. }] if *c == inc)),
        "{ops:?}"
    );
    let post_inc = inc_dec::POST_INC as u32;
    assert!(
        ops.windows(2).any(|p| matches!(p, [Insn { op: O::IncDec, a: old, b: 1, c }, Insn { op: O::GetElem, b: 0, c: key, .. }] if *c == post_inc && key == old)),
        "{ops:?}"
    );
    assert_eq!(eval_str(src), "x,x,2,x,x,0|x,x,2,x,x,0|1|y,y,2147483649,y,y,2147483647|x,x,2,x,x,0");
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
    let step = |c: u8| ops.iter().any(|i| i.op == O::IncDec && i.a == i.b && i.c == c as u32);
    assert!(step(inc_dec::INC), "expected an in-place increment in {ops:?}");
    assert!(step(inc_dec::DEC), "expected an in-place decrement in {ops:?}");
    assert!(ops.iter().any(|i| i.op == O::CloseUpval), "captured for-let must keep CloseUpval");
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
fn repeated_dictionary_member_reads() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const table = Object.create(null);
        for (let i = 0; i < 2048; ++i) table["entry" + i] = i;
        function sum(t) {
            let result = 0;
            for (let i = 0; i < 65536; ++i) {
                result += t.entry42 + t.entry1023 + t.entry1791;
            }
            return result;
        }
    "#, "dict.js").unwrap();
    let start = std::time::Instant::now();
    let result = rt.eval("sum(table)", "dict.js").unwrap();
    println!("196608 member reads: {:?}", start.elapsed());
    assert_eq!(result.as_number(), Some(2856. * 65536.));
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
fn repeated_dense_writes_with_unrelated_prototypes() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const other = Object.create(new Proxy({}, {}));
        Object.defineProperty(other, 2, {value: 99});
        function fill() {
            const a = [];
            for (let i = 0; i < 32768; ++i) {
                a.push(i);
                a[a.length] = i + 1;
                a.push(i + 2, i + 3);
            }
            return a.length + a[1] + a[3] + a[a.length - 1];
        }
    "#, "append.js").unwrap();
    let start = std::time::Instant::now();
    assert_eq!(rt.eval("fill()", "append.js").unwrap().as_int(), Some(163846));
    println!("131072 dense writes: {:?}", start.elapsed());
}

#[test]
fn repeated_tail_calls_share_the_frame() {
    let source = r#"
        function step(n, value) {
            "use strict";
            return n ? bump(n - 1, value + 1) : value;
        }
        function bump(n, value) {
            "use strict";
            return step(n, value + 2);
        }
        step(32768, 0)
    "#;
    assert!(compile_first_fn_ops(source).iter().any(|i| i.op == O::TailCall));
    let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 8, ..JsBudget::default() });
    let started = std::time::Instant::now();
    assert_eq!(rt.eval(source, "tail.js").unwrap().as_int(), Some(98304));
    println!("65536 tail calls: {:?}", started.elapsed());
    assert!(rt.vm.frames.is_empty() && rt.vm.stack.is_empty() && rt.vm.saved_args.is_empty());
}

#[test]
fn wide_closures_share_captures_after_return_and_collection() {
    use std::fmt::Write;
    let mut src = String::from("var keep = (function(){ let shared = 0;");
    for i in 0..512 { write!(src, "let local{i} = {i};").unwrap(); }
    src.push_str("return [");
    for i in 0..256 {
        let j = 511 - i;
        write!(src, "() => ++shared + local{j}++, () => ++shared + local{i}++,").unwrap();
    }
    src.push_str("]; })();");
    let mut rt = JsRuntime::new();
    rt.eval(&src, "capture.js").unwrap();
    assert!(rt.vm.open_upvalues.is_empty());
    rt.collect_garbage(None);
    for (i, result) in [(0, 512), (1, 2), (0, 515), (511, 259)] {
        assert_eq!(rt.eval(&format!("keep[{i}]()"), "capture.js").unwrap().as_int(), Some(result));
    }
}

#[test]
fn collector_keeps_closure_home_object_and_field_initializer() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var read = ({ __proto__: { value: 40 }, read() { return super.value; } }).read;
        var Add = class { value = read() + 2; base() { return this.value; } };
        var WithCaptures = (function(a, b) {
            return class extends Add {
                extra = b;
                constructor() { super(); this.value += a; }
                total() { return super.base() + this.extra + b; }
            };
        })(3, 5);
    "#, "closure.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(rt.eval("new Add().value", "closure.js").unwrap().as_int(), Some(42));
    assert_eq!(rt.eval("new WithCaptures().total()", "closure.js").unwrap().as_int(), Some(55));
}

#[test]
fn tail_calls_close_captures_before_moving_the_arguments() {
    let source = r#"
        function send(n) {
            "use strict";
            const captured = n;
            return receive(n - 1, () => captured, 17);
        }
        function receive(n, read) {
            "use strict";
            if (!n) return read() + arguments[2];
            return send(n);
        }
        send(40)
    "#;
    let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 8, ..JsBudget::default() });
    for stress in [false, true] {
        rt.set_stress_gc(stress);
        assert_eq!(rt.eval(source, "tail.js").unwrap().as_int(), Some(18));
        assert!(rt.vm.frames.is_empty() && rt.vm.stack.is_empty());
        assert!(rt.vm.saved_args.is_empty() && rt.vm.open_upvalues.is_empty());
    }
    for stress in [false, true] {
        rt.set_stress_gc(stress);
        rt.set_budget(JsBudget { ops_remaining: 40, ..JsBudget::default() });
        assert_eq!(rt.eval(source, "tail.js"), Err(JsException::BudgetExceeded));
        assert_eq!(rt.eval("2+2", "tail.js").unwrap().as_int(), Some(4));
    }
}

#[test]
fn jump_back_fuel_budget() {
    let ops = compile_first_fn_ops("function f() { for (let i = 0; i < 10; i++) {} }");
    assert!(ops.iter().any(|i| matches!(i.op, O::JmpBack | O::IncJmpBackLt)), "expected a back edge in {ops:?}");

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
            a.startsWith("alpha"), u.startsWith("hé"), "💩".startsWith("\uD83D"),
            a.startsWith({toString() { return "beta"; }}),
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
        "true,true,true,false,6,17,17,6,true,true,true,abc123,abc123,ABC123,A,ABC,6,15,15,6,true,true,true,2,3,1,4,1,1,0,true,false,false,false,true,true,true,1,5,5,true,true,true"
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
fn array_like_search_observes_length_getters_and_reordered_properties() {
    let src = r#"
        const proto = {1: 'inherited'}, a = Object.create(proto);
        const target = {};
        let reads = 0;
        a[0] = NaN; a[1] = 'own'; a[2] = target;
        Object.defineProperty(a, 'length', {get() { return ++reads === 2 ? 1 : 3 }});
        const find = value => Array.prototype.indexOf.call(a, value);
        const out = [find(target), find(target), Array.prototype.includes.call(a, NaN)];
        delete a[1];
        out.push(find('inherited'), Array.prototype.lastIndexOf.call(a, target));
        Object.defineProperty(a, 1, {get() { delete a[2]; return 0 }});
        out.push(find(target), reads);
        out.join()
    "#;
    assert_eq!(eval_str(src), "2,-1,true,1,2,-1,6");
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
    rt.vm.stack.reserve_len(1024);
    let capacity = rt.vm.stack.capacity();
    let backing = rt.vm.stack.as_ptr();
    let value = rt.eval("function f(x) { return [[x,,x+1], []]; } f(4).join('|')", "literal.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "4,,5|");
    assert_eq!(rt.vm.stack.capacity(), capacity);
    assert_eq!(rt.vm.stack.as_ptr(), backing);
}

#[test]
fn three_typed_element_guards() {
    assert_eq!(eval_str(include_str!("../tests/fixtures/three_elements.js")), "true");
}

#[test]
fn three_numeric_call_guards() {
    assert_eq!(eval_str(include_str!("../tests/fixtures/three_math.js")), "true");
}

#[test]
fn math_fast_paths_match_their_declared_arities() {
    use crate::builtins::math::{numeric_call, numeric_name};
    let mut rt = JsRuntime::new();
    let operands = [JsValue::from_i32(1), JsValue::from_i32(2)];
    let unary = "abs floor ceil round trunc sign sqrt cbrt exp expm1 log log2 log10 log1p
        sin cos tan asin acos atan sinh cosh tanh asinh acosh atanh fround f16round clz32";
    for (arity, methods) in [(1, unary), (2, "atan2 pow imul max min")] {
        for name in methods.split_whitespace() {
            let f = rt.eval(&format!("Math.{name}"), "math.js").unwrap();
            assert_eq!(numeric_name(&rt.vm, f), Some(name));
            let len = rt.eval(&format!("Math.{name}.length"), "math.js").unwrap();
            assert_eq!(len.as_number(), Some(arity as f64), "{name}");
            assert!(numeric_call(&rt.vm, f, &operands[..arity]).is_some(), "{name}");
            assert!(numeric_call(&rt.vm, f, &operands[..arity - 1]).is_none(), "{name}");
        }
    }
}

#[test]
fn three_numeric_calls_require_the_registered_callback_and_realm() {
    use crate::builtins::math::numeric_call;
    use crate::object::ObjectKind;
    let mut rt = JsRuntime::new();
    let sqrt = rt.eval("Math.sqrt", "math.js").unwrap();
    let args = [JsValue::from_i32(9)];
    assert_eq!(numeric_call(&rt.vm, sqrt, &args).and_then(JsValue::as_number), Some(3.0));
    let home = rt.vm.current_realm;
    let (other, _) = rt.vm.create_realm_id();
    rt.vm.switch_realm(other);
    assert!(numeric_call(&rt.vm, sqrt, &args).is_none());
    rt.vm.switch_realm(home);
    let ObjectKind::NativeFn { func, .. } = rt.vm.heap.obj(sqrt.as_obj().unwrap()).kind else { unreachable!() };
    rt.vm.natives[func.0 as usize] = |_, _, _| Ok(JsValue::from_i32(73));
    assert!(numeric_call(&rt.vm, sqrt, &args).is_none());
    assert_eq!(rt.eval("Math.sqrt(9)", "replaced.js").unwrap().as_number(), Some(73.0));
}

#[test]
fn three_scene_shape_guards() {
    assert_eq!(eval_str(include_str!("../tests/fixtures/three_scene.js")), "true");
}

#[test]
fn calls_and_caches_follow_what_they_rely_on() {
    assert_eq!(eval_str(include_str!("../tests/fixtures/calls_and_caches.js")), "");
}

#[test]
fn repeated_array_iterator_steps() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const numbers = [2,3,5,7,11,13,17,19];
        function sum(values) {
            let n = 0;
            for (let i = 0; i < 8192; ++i) {
                for (const value of values) n += value;
            }
            return n;
        }
    "#, "iter.js").unwrap();
    let start = std::time::Instant::now();
    let result = rt.eval("sum(numbers)", "iter.js").unwrap();
    println!("65536 iterated elements: {:?}", start.elapsed());
    assert_eq!(result.as_number(), Some(630784.));
}

#[test]
fn computed_misses_still_consult_exotic_prototypes() {
    let mut rt = JsRuntime::new();
    let obj = rt.eval("({})", "missing.js").unwrap();
    let key = rt.vm.new_string("a name not interned by the parser");
    assert!(rt.vm.jit_fast_get_elem(obj, key).unwrap().is_undefined());
    assert_eq!(rt.vm.jit_fast_in(key, obj), Some(JsValue::FALSE));
    assert_eq!(eval_str(r#"
        const key = "dynamic" + 12345;
        let calls = 0;
        const p = new Proxy({}, {
            get(t, k) { ++calls; return k === key ? 17 : 0; },
            has(t, k) { ++calls; return k === key; }
        });
        const o = Object.create(p);
        [o[key], key in o, calls].join();
    "#), "17,true,2");
}

#[test]
fn ordinary_computed_paths_follow_live_slot_positions() {
    let mut rt = JsRuntime::new();
    let obj = rt.eval("({a:1, b:2, c:3, d:4, e:5, 0:6})", "keys.js").unwrap();
    let a = rt.vm.new_string("a");
    let e = rt.vm.new_string("e");
    assert!(rt.vm.plain_delete_elem(obj, a));
    assert_eq!(rt.vm.jit_fast_get_elem(obj, e).unwrap().as_int(), Some(5));
    assert!(rt.vm.jit_fast_set_elem(obj, e, JsValue::from_i32(8)));
    assert_eq!(rt.vm.jit_fast_get_elem(obj, e).unwrap().as_int(), Some(8));
    assert_eq!(rt.vm.jit_fast_get_elem(obj, JsValue::from_i32(0)).unwrap().as_int(), Some(6));
    let key = rt.vm.new_string("uninterned temporary");
    assert!(rt.vm.plain_delete_elem(obj, key));
    assert!(rt.vm.atoms.lookup("uninterned temporary").is_none());
    let locked = rt.eval("Object.freeze({a:2})", "frozen.js").unwrap();
    let a = rt.vm.new_string("a");
    assert!(!rt.vm.plain_delete_elem(locked, a));
    assert!(!rt.vm.jit_fast_set_elem(locked, a, JsValue::TRUE));
    assert_eq!(rt.vm.jit_fast_get_elem(locked, a).unwrap().as_int(), Some(2));
}

#[test]
fn computed_add_respects_prototypes_and_extensibility() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var writable = {__proto__: {x: 2}, a:1, b:2, c:3, d:4};
        var setter = Object.create({set x(v) { throw v; }});
        var fixed = Object.create(Object.freeze({x:1}));
        var sealed = Object.preventExtensions({});
        var trapped = Object.create(new Proxy({}, {set() { throw 1; }}));
        var proto = {}, child = Object.create(proto);
    "#, "store.js").unwrap();
    let x = rt.vm.new_string("x");
    for name in ["setter", "fixed", "sealed", "trapped", "proto"] {
        let v = rt.get_global(name);
        assert!(!rt.vm.jit_fast_set_elem(v, x, JsValue::TRUE), "{name}");
    }
    let obj = rt.get_global("writable");
    assert!(rt.vm.jit_fast_set_elem(obj, x, JsValue::TRUE));
    assert_eq!(rt.vm.jit_fast_get_elem(obj, x), Some(JsValue::TRUE));
    assert_eq!(rt.eval("Object.keys(writable).join('') === 'abcdx' && Object.getPrototypeOf(writable).x === 2", "check.js").unwrap(), JsValue::TRUE);
}

#[test]
fn short_intrinsics_guard_receiver_and_arguments() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var m = new Map([[NaN, 41], [0, undefined]]), s = new Set([0]);
        var get = m.get, has = m.has, create = Object.create;
        var lower = String.prototype.toLowerCase, sample = "ABCDE";
    "#, "intrinsics.js").unwrap();
    let (m, s) = (rt.get_global("m"), rt.get_global("s"));
    let (get, has, create) = (rt.get_global("get"), rt.get_global("has"), rt.get_global("create"));
    let (lower, sample) = (rt.get_global("lower"), rt.get_global("sample"));
    let vm = &mut rt.vm;
    assert_eq!(vm.jit_call_in_place(get, m, &[JsValue::number(f64::NAN)]).unwrap().as_int(), Some(41));
    assert_eq!(vm.jit_call_in_place(has, m, &[JsValue::number(-0.0)]), Some(JsValue::TRUE));
    assert_eq!(vm.jit_call_in_place(has, s, &[JsValue::from_i32(0)]), None);
    assert_eq!(vm.jit_call_in_place(create, m, &[JsValue::NULL, m]), None);
    let obj = vm.jit_call_in_place(create, m, &[m]).unwrap().as_obj().unwrap();
    assert_eq!(vm.object_proto(obj), m.as_obj());
    let text = vm.jit_call_in_place(lower, sample, &[]).unwrap().as_str_id().unwrap();
    assert_eq!(vm.str_of(text), "abcde");
    assert!(vm.jit_call_in_place(lower, m, &[]).is_none());
}

#[test]
fn internal_iteration_preserves_live_state_and_observable_calls() {
    assert_eq!(eval_str(r#"
        const a = [1, 2], it = a.values(), seen = [];
        for (const v of it) {
            seen.push(v);
            if (v === 1) {
                a.push(3, 4);
                seen.push(it.next().value);
                it.next = () => ({ done: true });
            } else a.length = 1;
        }
        delete it.next;
        a.push(5);
        seen.push(it.next().done, it.next() !== it.next());
        let b = [8,,10], proto = Object.create(Array.prototype), calls = 0;
        Object.defineProperty(proto, 1, {get() { ++calls; return this[0] + 1; }});
        Object.setPrototypeOf(b, proto);
        seen.push(...b, calls);
        const custom = [0,1].values(), next = custom.next;
        custom.next = function() { ++calls; return next.call(this); };
        for (const k of custom) seen.push(k);
        seen.push(calls);
        const borrowed = {0: 7, length: 1, [Symbol.iterator]: Array.prototype.values};
        const iteratorProto = Object.getPrototypeOf(it);
        iteratorProto.return = function() { seen.push(this.next().done); return {}; };
        for (const x of borrowed) { seen.push(x); break; }
        seen.join();
    "#), "1,2,3,true,true,8,9,10,1,0,1,4,7,true");
}

#[test]
fn internal_array_steps_leave_no_result_objects() {
    let mut rt = JsRuntime::new();
    let iter = rt.eval("[4, 9].values()", "iter.js").unwrap();
    let mut cx = crate::JsContext::new(&mut rt.vm, None);
    let next = cx.get_v(iter, crate::atom::Atom::NEXT).unwrap();
    let record = crate::builtins::iterator::IteratorRecord { object: iter, next };
    cx.vm.native_depth = crate::vm::MAX_NATIVE_DEPTH;
    assert!(matches!(record.step(&mut cx), Err(JsException::Thrown(_))));
    cx.vm.native_depth = 0;
    cx.vm.fuel = 0;
    assert!(matches!(record.step(&mut cx), Err(JsException::BudgetExceeded)));
    cx.vm.fuel = 3;
    let before = cx.vm.heap.allocated_since_gc();
    assert_eq!(record.step(&mut cx).unwrap().unwrap().as_number(), Some(4.));
    assert_eq!(record.step(&mut cx).unwrap().unwrap().as_number(), Some(9.));
    assert!(record.step(&mut cx).unwrap().is_none());
    assert_eq!(cx.vm.fuel, 0);
    assert_eq!(cx.vm.heap.allocated_since_gc(), before);
}

#[test]
fn repeated_symbol_and_sparse_index_lookups() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const key = Symbol("state");
        const slots = [1,,3], base = { [key]: 5 }, child = Object.create(base);
        slots[key] = 0;
        function sum(state, values, index, field) {
            let n = 0;
            for (let i = 0; i < 65536; ++i) {
                values[field] = i & 7;
                n += values[field] + state[field] + (values[index] === undefined);
            }
            return n;
        }
    "#, "keys.js").unwrap();
    let start = std::time::Instant::now();
    let result = rt.eval("sum(child, slots, 1, key)", "keys.js").unwrap();
    println!("65536 dynamic key iterations: {:?}", start.elapsed());
    assert_eq!(result.as_number(), Some(622592.));
}

#[test]
fn repeated_chained_member_reads() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const rows = [], items = [3], view = new Uint8Array([0,5]), push = Array.prototype.push;
        for (let i = 0; i < 8; ++i) {
            rows.push({["shape" + i]: true, items, view, label: "abc", weight: i});
        }
        function sum(rows) {
            let n = 0;
            for (let i = 0; i < 65536; ++i) {
                const r = rows[i & 7];
                n += r.items[0] + r.view[1] + r.weight + r.label.length + (r.items.push === push);
            }
            return n;
        }
    "#, "members.js").unwrap();
    let start = std::time::Instant::now();
    let result = rt.eval("sum(rows)", "members.js").unwrap();
    println!("65536 chained member iterations: {:?}", start.elapsed());
    assert_eq!(result.as_number(), Some(1015808.));
}

#[test]
fn chained_method_resumes_once_with_its_receiver() {
    let mut rt = JsRuntime::new();
    rt.vm.heap.stress_minor_gc(true);
    let ok = rt.eval(r#"
        const items = [function () { return this === items; }], row = {items};
        let reads = 0, calls = 0;
        function take(r) { return r.items[0](); }
        for (let i = 0; i < 20; ++i) if (!take(row)) throw Error("dense receiver");
        Object.defineProperty(items, "0", {
            configurable: true, get() {
                if (this !== items) throw Error("getter receiver");
                if (++reads === 2) throw 42;
                return function () { ++calls; return this === items; };
            }
        });
        let value = take(row), thrown;
        try { take(row); } catch (e) { thrown = e; }
        value && thrown === 42 && reads === 2 && calls === 1;
    "#, "receiver.js").unwrap();
    assert_eq!(ok.as_bool(), Some(true));
}

#[test]
fn old_array_keeps_the_object_written_to_its_symbol_slot() {
    let mut rt = JsRuntime::new();
    rt.eval("const a = [], k = Symbol(), o = {x:null}, x = 'x'; a[k] = null;", "write.js").unwrap();
    rt.vm.heap.stress_minor_gc(true);
    rt.collect_garbage(None);
    rt.eval("a[k] = {value: 42}; o[x] = {value: 17}; 0", "write.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(rt.eval("a[k].value", "read.js").unwrap().as_number(), Some(42.));
    assert_eq!(rt.eval("o.x.value", "read.js").unwrap().as_number(), Some(17.));
}

#[test]
fn computed_properties_observe_holes_accessors_and_proxy_receivers() {
    assert_eq!(eval_str(r#"
        'use strict';
        const k = Symbol("k"), other = Symbol("k");
        function get(o, i) { return o[i]; }
        function put(o, i, v) { o[i] = v; }
        let calls = 0, seen = [];
        const proto = [0, 7], a = [1,,3];
        proto[k] = 5;
        Object.setPrototypeOf(a, proto);
        seen.push(get(a, 1), get(a, k), get(a, other));
        put(a, k, 9);
        seen.push(get(a, k), get(proto, k));
        delete a[k];
        Object.defineProperty(proto, k, {
            get() { ++calls; return this[0]; },
            set(v) { ++calls; this[0] = v; }
        });
        put(a, k, 13);
        seen.push(get(a, k));
        Object.defineProperty(a, 1, { get() { ++calls; return 4; } });
        seen.push(get(a, 1));
        Object.defineProperty(a, k, { value: 11 });
        try { put(a, k, 22); } catch (e) { seen.push(e instanceof TypeError); }
        seen.push(get(a, k));
        const p = new Proxy({}, { get(o, key, receiver) { ++calls; return receiver === a && key === other; } });
        Object.setPrototypeOf(a, p);
        seen.push(get(a, other), calls);
        seen.join();
    "#), "7,5,,9,5,13,4,true,11,true,4");
}

#[test]
fn indexed_access_keeps_coercion_and_receiver_side_effects_once() {
    assert_eq!(eval_str(r#"
        function put(a, i, v) { a[i] = v; return a[i] + 1; }
        let a = new Uint16Array(new ArrayBuffer(16), 4, 3);
        let sum = 0, calls = 0;
        for (let i = 0; i < 300; ++i) sum += put(a, i % 3, i);
        let read = put(a, 2, {valueOf() { ++calls; return 65540; }});
        let detached = put(a, 2, {valueOf() { ++calls; a.buffer.transfer(); return 1; }});
        let proxy = new Proxy({}, {
            set(o, i, v) { ++calls; o[i] = v; return true; },
            get(o, i) { ++calls; return o[i]; }
        });
        [sum, read, detached, put(proxy, 2, 6), calls].join(",");
    "#), "45150,5,NaN,7,4");
}

#[test]
fn for_of_ticks_before_advancing_the_saved_iterator() {
    for stress in [false, true] {
        let mut rt = JsRuntime::new();
        rt.set_stress_gc(stress);
        rt.eval("var it = [4, 9, 16].values()", "steps.js").unwrap();
        rt.set_budget(JsBudget { ops_remaining: 3, ..JsBudget::default() });
        assert_eq!(rt.eval("for (const x of it) {}", "steps.js"), Err(JsException::BudgetExceeded));
        assert_eq!(rt.last_budget_limit(), Some(crate::BudgetLimit::Operations));
        rt.set_budget(JsBudget::default());
        assert_eq!(rt.eval("it.next().value", "steps.js").unwrap().as_int(), Some(9));
    }
}

#[test]
fn iterator_reentry_keeps_the_saved_method_and_handler() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let value = rt.eval(r#"
        function grow(n) { return n ? grow(n-1) + 1 : 0; }
        function run() {
            let i = 0, sum = 0, log = "", o = {p: 0};
            const source = {
                [Symbol.iterator]() { return this; },
                next() {
                    const k = ++i;
                    this.next = () => { throw 99; };
                    return {
                        get done() { log += "d"; return false; },
                        get value() {
                            log += "v";
                            o = {p: k + 4};
                            if (k === 2) throw 7;
                            return {x: grow(128)};
                        }
                    };
                }
            };
            try { for (const v of source) sum += v.x + o.p; }
            catch (e) { log += e; }
            return [sum, o.p, log, i].join();
        }
        run() === "133,6,dvdv7,2";
    "#, "iterator.js").unwrap();
    assert_eq!(value, JsValue::TRUE);
}

#[test]
fn plain_predicates_preserve_proxy_checks_coercion_and_same_value() {
    assert_eq!(eval_str(r#"
        const a = [], p = Proxy.revocable(a, {}), q = new Proxy(p.proxy, {});
        let reads = 0;
        const obj = { valueOf() { ++reads; return 3; } };
        function array(x) { return Array.isArray(x); }
        function finite(x) { return [Number.isFinite(x), isFinite(x)]; }
        function equal(x, y) { return Object.is(x, y); }
        for (let i = 0; i < 32; ++i) {
            if (!array(a) || !equal(i, i) || !finite(i)[1]) throw "warmup";
        }
        const checks = [array(q), array({}), Array.isArray(), equal(NaN, NaN), equal(0, -0),
            equal("s"+"t", "st"), equal(obj, obj), Object.is(), Object.is(obj), finite(obj), reads,
            finite(NaN), finite(-Infinity), Number.isFinite(), isFinite()];
        p.revoke();
        try { array(q); } catch (e) { checks.push(e instanceof TypeError); }
        try { isFinite(2n); } catch (e) { checks.push(e instanceof TypeError); }
        Array.isArray = x => x.id;
        checks.push(array({id: 42}));
        checks.join()
    "#), "true,false,false,true,false,true,true,true,false,false,true,1,false,false,false,false,false,false,true,true,42");
}

#[test]
fn derived_constructors_keep_super_and_field_initialization_order() {
    assert_eq!(eval_str(r#"
        let baseCalls = 0, fieldCalls = 0;
        class A { constructor() { ++baseCalls; this.n = 2; } }
        class B extends A { constructor() { super(); } }
        class C extends B {
            extra = (++fieldCalls, this.n * 3);
            constructor(again) {
                super();
                if (again) super();
            }
        }
        let first = new C(false), error;
        try { new C(true); } catch (e) { error = e.name; }
        class Other { constructor() { this.n = 9; } }
        Object.setPrototypeOf(B, Other);
        let last = new C(false);
        [first.extra, error, last.extra, baseCalls, fieldCalls].join();
    "#), "6,ReferenceError,27,3,3");
}

#[test]
fn predicate_fallbacks_keep_native_identity_and_realm() {
    use crate::object::ObjectKind;
    let mut rt = JsRuntime::new();
    crate::conformance::install_test262_host(&mut rt);
    let throws = rt.eval(r#"
        const other = $262.createRealm().global;
        const p = Proxy.revocable([], {});
        const array = other.Array.isArray;
        const finite = other.isFinite;
        let ok = array(p.proxy) && finite(1);
        p.revoke();
        let count = 0;
        try { array(p.proxy); } catch (e) { if (e instanceof other.TypeError) ++count; }
        try { finite(1n); } catch (e) { if (e instanceof other.TypeError) ++count; }
        ok && count === 2;
    "#, "realms.js").unwrap();
    assert_eq!(throws, JsValue::TRUE);

    let array = rt.eval("Array.isArray", "array.js").unwrap();
    let ObjectKind::NativeFn { func, .. } = rt.vm.heap.obj(array.as_obj().unwrap()).kind else { unreachable!() };
    assert_eq!(rt.vm.jit_call_in_place(array, JsValue::UNDEFINED, &[]), Some(JsValue::FALSE));
    rt.vm.natives[func.0 as usize] = |_, _, _| Ok(JsValue::from_i32(73));
    assert!(rt.vm.jit_call_in_place(array, JsValue::UNDEFINED, &[]).is_none());
    assert_eq!(rt.eval("Array.isArray([])", "array.js").unwrap().as_int(), Some(73));
}

#[test]
fn moved_arguments_observe_order_and_call_boundaries() {
    assert_eq!(eval_str(r#"
        const events = [];
        function f(a,b,c,d,e) {
            if (a === 0) throw new RangeError();
            return [this.id, a,b,c,d,e,arguments.length].join();
        }
        const obj = {id: 42, f};
        function call(x,y,z) { return obj.f(x,y,z,x,y) + "!"; }
        for (let i=0; i<32; ++i) if (call(2,3,4) !== "42,2,3,4,2,3,5!") throw 1;
        try { call(0,8,7); } catch (e) { events.push(e.name); }
        Object.defineProperty(obj,"f",{get() {events.push("get");return f;}});
        events.push(call(5,6,7));
        obj.id = 19;
        events.push(call(7,6,5));
        events.join("|")
    "#), "RangeError|get|42,5,6,7,5,6,5!|get|19,7,6,5,7,6,5!");
}

#[test]
fn repeated_builtin_predicates() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        const a = [], b = {};
        function check(n) {
            let hits = 0;
            for (let i = 0; i < n; ++i) {
                if (Array.isArray(i & 1 ? a : b)) ++hits;
                if (isFinite(i)) ++hits;
                if (Number.isFinite(i)) ++hits;
                if (Object.is(i, i)) ++hits;
            }
            return hits;
        }
    "#, "predicates.js").unwrap();
    let start = std::time::Instant::now();
    assert_eq!(rt.eval("check(32768)", "predicates.js").unwrap().as_int(), Some(114688));
    println!("131072 predicate calls: {:?}", start.elapsed());
}

#[test]
fn three_element_dispatch_checks_the_backing_buffer() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var ordinary = new Float32Array(2);
        var shared = new Uint16Array(new SharedArrayBuffer(4));
        var tracking = new Uint8Array(new ArrayBuffer(4, {maxByteLength: 8}));
        var locked = new Uint8Array(new ArrayBuffer(4).transferToImmutable());
    "#, "views.js").unwrap();
    rt.collect_garbage(None);
    let at = JsValue::from_i32(1);
    let num = JsValue::from_f64(1.25);
    for name in ["shared", "tracking", "locked"] {
        let v = rt.get_global(name);
        assert!(rt.vm.jit_fast_get_elem(v, at).is_none());
        assert!(!rt.vm.jit_fast_set_elem(v, at, num));
    }
    let v = rt.get_global("ordinary");
    assert!(rt.vm.jit_fast_set_elem(v, at, num));
    assert_eq!(rt.vm.jit_fast_get_elem(v, at).and_then(JsValue::as_number), Some(1.25));
    let past = JsValue::from_i32(2);
    assert!(rt.vm.jit_fast_get_elem(v, past).is_some_and(|r| r.is_undefined()));
    assert!(rt.vm.jit_fast_set_elem(v, past, num));
    assert_eq!(eval_str("var t = new Float32Array(2); t[5] = 1; String(t[5]) + t.length + Object.keys(t)"), "undefined20,1");
    rt.eval("ordinary.buffer.transfer()", "transfer.js").unwrap();
    assert!(rt.vm.jit_fast_get_elem(v, at).is_none());
    assert!(!rt.vm.jit_fast_set_elem(v, at, num));
}

#[test]
fn budget_names_the_limit_that_ended_a_script() {
    use crate::error::BudgetLimit;
    use std::time::{Duration, Instant};
    let spin = "for (;;) {}";
    let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 10_000, ..JsBudget::default() });
    assert_eq!(rt.eval(spin, "budget.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Operations));
    // A finished entry clears the record of the last one.
    assert_eq!(rt.eval("1 + 1", "budget.js"), Ok(JsValue::from_i32(2)));
    assert_eq!(rt.last_budget_limit(), None);

    // Time, not operations, ends a turn that may run as many operations as it likes.
    let limit = Duration::from_millis(30);
    rt.set_budget(JsBudget { ops_remaining: u64::MAX / 4, max_run_time: Some(limit), ..JsBudget::default() });
    let start = Instant::now();
    assert_eq!(rt.eval(spin, "budget.js"), Err(JsException::BudgetExceeded));
    assert!(start.elapsed() >= limit && start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::RunTime));
    // Each entry from the host gets the whole allowance again.
    assert_eq!(rt.eval("let n = 0; for (let i = 0; i < 1000; i++) n += i; n", "budget.js"), Ok(JsValue::from_i32(499500)));
    // An endless promise chain is one checkpoint, and the run time ends it too.
    rt.eval("(function again() { Promise.resolve().then(again); })()", "budget.js").unwrap();
    let start = Instant::now();
    assert_eq!(rt.run_microtasks_bounded(usize::MAX, None, |_, _| Ok(())), Err(JsException::BudgetExceeded));
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::RunTime));
    rt.clear_microtasks();

    rt.set_budget(JsBudget { ops_remaining: u64::MAX / 4, max_heap_bytes: 4 << 20, ..JsBudget::default() });
    let bomb = "const a = []; for (;;) a.push(new Array(100000).fill(1));";
    assert_eq!(rt.eval(bomb, "budget.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Heap));

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    rt.set_abort_flag(Some(stop));
    assert_eq!(rt.eval(spin, "budget.js"), Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Stopped));
}

#[test]
fn constant_index_members_use_element_storage() {
    assert!(compile_first_fn_ops("function f(a) { a[1] = a[0]; }").iter().any(|i| i.op == O::SetPropIC));
    assert_eq!(
        eval_str(r#"
            "use strict";
            Array.prototype[3] = "proto";
            const a = [1, 2, , ], t = new Float64Array(2), out = [];
            for (let i = 0; i < 3; i++) {
                a[0] = a[0] + a[1]; t[1] = t[1] + 0.5; t[5] = 9;
                out.push(a[0], a[2], a[3], t[1], t[5]);
            }
            const frozen = Object.freeze([7]);
            try { frozen[0] = 8; } catch (e) { out.push(e.constructor.name, frozen[0]); }
            out.push((function () { return arguments[1]; })(4, 5), ({ 0: "own" })[0]);
            delete Array.prototype[3];
            out.join()
        "#),
        "3,,proto,0.5,,5,,proto,1,,7,,proto,1.5,,TypeError,7,5,own"
    );
}

#[test]
fn parse_stats_count_nested_compilation_once() {
    let mut rt = JsRuntime::new();
    let before = rt.parse_stats();
    let body = "(a){return [a, a + 1, a + 2, a + 3, a + 4, a + 5].join(',')}";
    rt.eval(&format!("function f{body}"), "stats.js").unwrap();
    let load = rt.parse_stats().since(before);
    assert_eq!((load.funcs_compiled, load.stubs_made, load.lazy_compiles), (1, 1, 0));
    let before = rt.parse_stats();
    rt.eval("f(1); f(2)", "call.js").unwrap();
    let calls = rt.parse_stats().since(before);
    assert_eq!((calls.funcs_compiled, calls.stubs_made, calls.lazy_compiles), (2, 0, 1));
    assert_eq!(calls.lazy_reparsed_bytes, body.len() as u64);
    let before = rt.parse_stats();
    rt.eval("eval('1'); Function('return 2')()", "eval.js").unwrap();
    rt.compile_module("export const value = 3", "mod.js").unwrap();
    let nested = rt.parse_stats().since(before);
    assert_eq!((nested.funcs_compiled, nested.lazy_compiles), (4, 0));
    let before = rt.parse_stats();
    assert!(rt.eval("var ;", "invalid.js").is_err());
    let failed = rt.parse_stats().since(before);
    assert_eq!((failed.funcs_compiled, failed.compile_ns), (0, 0));
}

#[test]
fn declaration_indexes_keep_source_order_and_duplicate_rules() {
    let vars: Vec<_> = (0..24).rev().map(|n| format!("v{n}")).collect();
    let src = format!("var v23,v23,{},v12,v0;", vars.join(","));
    let mut atoms = AtomTable::new();
    let (ast, root) = crate::parser::parse_script(&src, &mut atoms).unwrap();
    let names: Vec<_> = vars.iter().map(|n| atoms.intern(n)).collect();
    assert_eq!(ast.func(root).parsed().2, names);
    assert_eq!(eval_str("function f(){return 1} function f(){return 2} f()"), "2");
    for invalid in [
        format!("{src} let v23;"), "function f(){} let f;".into(), "let f; function f(){}".into(),
        "(a,b,c,d,e,f,g,a)=>1".into(), "(a,b,c,d,e,f,g,h,a)=>1".into(),
    ] {
        let mut rt = JsRuntime::new();
        let err = rt.eval(&invalid, "duplicate.js").unwrap_err();
        assert_eq!(rt.exception_error_name(&err).as_deref(), Some("SyntaxError"), "{invalid}");
    }
}

#[test]
fn dense_holes_preserve_length_and_observe_prototype_setters() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var a=new Array(7);
        Object.defineProperty(a, "length", {writable:false});
    "#, "dense.js").unwrap();
    let a = rt.get_global("a");
    let store = |rt: &mut JsRuntime, i| rt.vm.jit_fast_set_elem(a, JsValue::from_i32(i), JsValue::from_i32(42));
    assert!(store(&mut rt, 5));
    assert!(store(&mut rt, 1));
    assert!(!store(&mut rt, 7));
    assert_eq!(rt.eval("a.length+a[1]+a[5]", "dense.js").unwrap().as_int(), Some(91));
    rt.eval(r#"
        Object.defineProperty(Array.prototype, 3, {set(x){this.saved=x}, configurable:true});
    "#, "dense.js").unwrap();
    assert!(!store(&mut rt, 3));
    assert_eq!(rt.eval("a[3]=9; delete Array.prototype[3]; a.saved", "dense.js").unwrap().as_int(), Some(9));
}
