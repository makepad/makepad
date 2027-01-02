#![forbid(unsafe_code)]
#[path = "../../wasm/tests/support/kernels.rs"]
mod kernels;
#[path = "../../wasm/tests/support/threads.rs"]
mod atomic;
use kernels::Kernel;
use makepad_web_wasm::{jit::WasmJitBackend, wast::wat_to_wasm, *};
use makepad_web_wasm_jit::{RelaxWasmJit, MAX_JIT_FRAME_BYTES};
use std::sync::Arc;

fn module(text: &str) -> Arc<CompiledModule> {
    Arc::new(compile(&wat_to_wasm(text).unwrap(), WasmLimits::default()).unwrap())
}
fn setup(text: &str) -> (WasmStore, Arc<RelaxWasmJit>) {
    let jit = Arc::new(RelaxWasmJit::new());
    let mut store = WasmStore::default();
    store.set_jit_backend(Some(jit.clone()));
    store.instantiate(module(text), &[]).unwrap();
    (store, jit)
}
fn call(store: &mut WasmStore, i: usize, args: &[Val], fuel: &mut u64) -> Result<Vec<Val>, WasmError> {
    let addr = store.instances[0].funcs[i];
    let mut inv = Invocation::new(store, addr, args)?;
    let Step::Done(values) = inv.run(store, fuel, |_| true)? else {
        panic!("unexpected host call");
    };
    Ok(values)
}
fn ran(jit: &RelaxWasmJit) {
    let s = jit.stats();
    assert!(s.compiled_funcs > 0 && s.jit_calls > 0, "native execution required: {s:?}");
}
fn kernel(which: Kernel) -> (WasmStore, Arc<RelaxWasmJit>) {
    let jit = Arc::new(RelaxWasmJit::new());
    let (mut native, input, expected) = kernels::setup(which, Some(jit.clone()));
    let (mut interp, _, _) = kernels::setup(which, None);
    let name = kernels::KERNELS.iter().find(|(k, _, _)| *k == which).unwrap().1;
    assert_eq!(kernels::run(&mut native, input), expected, "{name} native result");
    assert_eq!(kernels::run(&mut interp, input), expected);
    assert_eq!(native.memories[0].bytes, interp.memories[0].bytes);
    kernels::verify_memory(which, &native);
    ran(&jit);
    (native, jit)
}
#[test]
fn jit_fib_and_recursion_limit() {
    let (mut store, _) = kernel(Kernel::Fib);
    store.limits.max_call_depth = 4;
    assert_eq!(call(&mut store, 0, &[Val::I32(18)], &mut 1000), Err(TrapKind::CallStackExhausted.into()));
}
#[test]
fn jit_sieve_and_oob_trap() {
    kernel(Kernel::Sieve);
    let (mut s, jit) = setup("(module (memory 1) (func (param i32) (result i32) local.get 0 i32.load8_u offset=1))");
    assert_eq!(call(&mut s, 0, &[Val::I32(-1)], &mut 5), Err(TrapKind::MemoryOutOfBounds.into()));
    ran(&jit);
}
#[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
#[test]
fn guarded_memory_traps_before_and_after_growth_in_both_engines() {
    let m = module("(module (memory 0 2)
        (func (param i32 i32) local.get 0 local.get 1 i32.store)
        (func (param i32) (result i32) local.get 0 i32.load)
        (func (result i32) i32.const 1 memory.grow))");
    for native in [false, true] {
        let mut s = WasmStore::default();
        let jit = Arc::new(RelaxWasmJit::new());
        if native { s.set_jit_backend(Some(jit.clone())); }
        else { makepad_web_wasm_jit::enable_guard_pages(&mut s); }
        s.instantiate(m.clone(), &[]).unwrap();
        let trap = Err(TrapKind::MemoryOutOfBounds.into());
        assert_eq!(call(&mut s, 1, &[Val::I32(0)], &mut 32), trap);
        assert!(s.memories[0].is_guarded());
        for page in [0, 1] {
            assert_eq!(call(&mut s, 2, &[], &mut 32), Ok(vec![Val::I32(page)]));
            assert!(s.memories[0].is_guarded());
            let end = (page + 1) * PAGE_SIZE as i32;
            let last = Val::I32(end - 4);
            assert_eq!(call(&mut s, 1, &[last], &mut 32), Ok(vec![Val::I32(0)]));
            // Exercise the same end-of-memory checks after kernel promotion.
            for value in 1..=40 {
                let word = Val::I32(value);
                assert_eq!(call(&mut s, 0, &[last, word], &mut 32), Ok(vec![]));
                for bad in [end - 3, end, -1].map(Val::I32) {
                    assert_eq!(call(&mut s, 0, &[bad, Val::I32(-1)], &mut 32), trap);
                    assert_eq!(call(&mut s, 1, &[bad], &mut 32), trap);
                }
                assert_eq!(call(&mut s, 1, &[last], &mut 32), Ok(vec![word]));
            }
        }
        assert_eq!(call(&mut s, 1, &[Val::I32(PAGE_SIZE as i32 - 4)], &mut 32), Ok(vec![Val::I32(40)]));
        if native {
            ran(&jit);
            assert!(jit.stats().optimized_funcs >= 2);
            assert_eq!(jit.stats().interpreter_fallbacks, 0);
        } else {
            assert!(s.jit_backend().is_none());
        }
    }
}
#[test]
fn jit_retirement_defers_unmapping_until_native_returns() {
    let budget = relax_backend::exec::SLAB_SIZE;
    let jit = Arc::new(RelaxWasmJit::with_code_budget(budget));
    let mut store = WasmStore::default();
    store.set_jit_backend(Some(jit.clone()));
    store.instantiate(module("(module (memory 0 2)
        (func (result i32) i32.const 5)
        (func (result i32) i32.const 1 memory.grow drop call 0 i32.const 1 i32.add))"), &[]).unwrap();
    for _ in 0..40 { assert_eq!(call(&mut store, 0, &[], &mut 32), Ok(vec![Val::I32(5)])); }
    assert_eq!(jit.stats().optimized_funcs, 1);
    let module = store.instances[0].jit_module().unwrap().clone();
    let mut inv = Invocation::new(&store, store.instances[0].funcs[1], &[]).unwrap();
    let mut callbacks = 0;
    let result = inv.run(&mut store, &mut 32, |extra| {
        callbacks += 1;
        assert_eq!(extra, PAGE_SIZE);
        jit.set_code_budget(0);
        assert!(module.has_func(0));
        assert_eq!(jit.stats().live_code_mappings, 1);
        true
    });
    assert!(matches!(result, Ok(Step::Done(v)) if v == [Val::I32(6)]));
    assert_eq!(callbacks, 1);
    assert!(!module.has_func(0));
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(jit.stats().retired_code_mappings, 1);
    assert_eq!(call(&mut store, 0, &[], &mut 32), Ok(vec![Val::I32(5)]));
    let before = jit.stats().jit_calls;
    jit.set_code_budget(budget);
    assert_eq!(call(&mut store, 1, &[], &mut 32), Ok(vec![Val::I32(6)]));
    assert!(jit.stats().jit_calls > before);
    assert_eq!(jit.stats().live_code_mappings, 1);
    assert_eq!(jit.stats().code_mappings_created, 2);
}
#[test]
fn jit_atomic_operations() {
    let jit = Arc::new(RelaxWasmJit::new());
    atomic::atomic_operations(Some(jit.clone()));
    ran(&jit);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}
#[test]
fn jit_atomic_stress() {
    let jit = Arc::new(RelaxWasmJit::new());
    atomic::atomic_stress(Some(jit.clone()));
    ran(&jit);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}
#[test]
fn jit_shared_scalar_simd_bulk_and_growth_observe_one_backing() {
    let (mut store, jit) = setup("(module (memory 1 2 shared)
        (func (param i32 i32) (result i32)
            local.get 0 local.get 1 i32.store
            i32.const 16 local.get 0 v128.load v128.store
            i32.const 32 i32.const 16 i32.const 16 memory.copy
            i32.const 32 i32.load)
        (func (result i32) memory.size))");
    let mut peer = WasmStore::default();
    let addr = peer.import_shared_memory(&store.memories[0]).unwrap();
    for i in 0..40 {
        let word = Val::I32(i);
        assert_eq!(call(&mut store, 0, &[Val::I32(0), word], &mut 32), Ok(vec![word]));
        assert_eq!(call(&mut store, 1, &[], &mut 32), Ok(vec![Val::I32(1)]));
    }
    let arg = Val::I32(PAGE_SIZE as i32);
    assert_eq!(call(&mut store, 0, &[arg, Val::I32(1)], &mut 32), Err(TrapKind::MemoryOutOfBounds.into()));
    assert_eq!(peer.grow_memory(addr, 1, |_| true), Some(1));
    assert_eq!(call(&mut store, 1, &[], &mut 32), Ok(vec![Val::I32(2)]));
    assert_eq!(call(&mut store, 0, &[arg, Val::I32(123)], &mut 32), Ok(vec![Val::I32(123)]));
    ran(&jit);
    assert_eq!(jit.stats().optimized_funcs, 2);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}
#[test]
fn jit_matmul_16x16() {
    kernel(Kernel::Matrix);
}
#[test]
fn jit_simd_dot_1024() {
    kernel(Kernel::Dot);
}
#[test]
fn jit_div_zero_and_int_overflow_traps() {
    for t in ["i32", "i64"] {
        let (mut s, jit) = setup(&format!(
            "(module (func (param {t} {t}) (result {t}) local.get 0 local.get 1 {t}.div_s)
            (func (param {t} {t}) (result {t}) local.get 0 local.get 1 {t}.rem_s))"
        ));
        let [min, neg, zero] = if t == "i32" {
            [Val::I32(i32::MIN), Val::I32(-1), Val::I32(0)]
        } else {
            [Val::I64(i64::MIN), Val::I64(-1), Val::I64(0)]
        };
        for i in [0, 1] {
            assert_eq!(call(&mut s, i, &[min, zero], &mut 100), Err(TrapKind::IntDivideByZero.into()));
        }
        assert_eq!(call(&mut s, 0, &[min, neg], &mut 100), Err(TrapKind::IntOverflow.into()));
        assert_eq!(call(&mut s, 1, &[min, neg], &mut 100), Ok(vec![zero]));
        ran(&jit);
    }
}
#[test]
fn jit_float_nan_and_signed_zero_min_max() {
    let (mut s, jit) = setup(
        "(module (func (param f32 f32) (result i32) local.get 0 local.get 1 f32.min i32.reinterpret_f32)
        (func (param f64 f64) (result i64) local.get 0 local.get 1 f64.max i64.reinterpret_f64)
        (func (param f64) (result i32) local.get 0 i32.trunc_f64_s))",
    );
    for (x, y) in [(0., -0.), (-0., 0.)] {
        assert_eq!(call(&mut s, 0, &[Val::F32(x), Val::F32(y)], &mut 32), Ok(vec![Val::I32(i32::MIN)]));
        assert_eq!(call(&mut s, 1, &[Val::F64(x as f64), Val::F64(y as f64)], &mut 32), Ok(vec![Val::I64(0)]));
    }
    assert_eq!(
        call(&mut s, 0, &[Val::F32(f32::NAN), Val::F32(1.)], &mut 32),
        Ok(vec![Val::I32(f32::NAN.to_bits() as i32)])
    );
    assert_eq!(call(&mut s, 2, &[Val::F64(f64::NAN)], &mut 32), Err(TrapKind::InvalidConversionToInt.into()));
    assert_eq!(call(&mut s, 2, &[Val::F64(2147483648.)], &mut 32), Err(TrapKind::IntOverflow.into()));
    assert_eq!(call(&mut s, 2, &[Val::F64(-2147483648.5)], &mut 32), Ok(vec![Val::I32(i32::MIN)]));
    assert_eq!(call(&mut s, 2, &[Val::F64(-2147483649.)], &mut 32), Err(TrapKind::IntOverflow.into()));
    ran(&jit);
}
#[test]
fn jit_unsigned_trunc_and_copysign_bits() {
    let (mut s, jit) = setup(
        "(module (func (param f64) (result i64) local.get 0 i64.trunc_f64_u)
        (func (param f64) (result i64) local.get 0 i64.trunc_sat_f64_u)
        (func (param f64) (result i64) local.get 0 f64.const -0 f64.copysign i64.reinterpret_f64))",
    );
    assert_eq!(call(&mut s, 0, &[Val::F64(-0.75)], &mut 32), Ok(vec![Val::I64(0)]));
    for x in [-1., 2f64.powi(64)] {
        assert_eq!(call(&mut s, 0, &[Val::F64(x)], &mut 32), Err(TrapKind::IntOverflow.into()));
    }
    for (x, expected) in [(f64::NAN, 0), (f64::INFINITY, -1), (2f64.powi(63), i64::MIN)] {
        assert_eq!(call(&mut s, 1, &[Val::F64(x)], &mut 32), Ok(vec![Val::I64(expected)]));
    }
    let bits = 0x7ff0000000000001;
    assert_eq!(call(&mut s, 2, &[Val::F64(f64::from_bits(bits))], &mut 32), Ok(vec![Val::I64(bits as i64 | i64::MIN)]));
    ran(&jit);
}
#[test]
fn jit_simd_narrow_at_memory_end_and_fused_rounding() {
    let (mut s, jit) = setup(
        "(module (memory 1)
        (func (param i32 v128) (result i32)
            local.get 0 v128.load8x8_s
            v128.const i16x8 0 32767 32767 -32768 -32768 2 128 0 i16x8.add_sat_s
            v128.const i16x8 1 -2 3 -4 5 -6 7 -8 i8x16.narrow_i16x8_s local.get 1
            i8x16.shuffle 31 0 30 1 29 2 28 3 27 4 26 5 25 6 24 7 i8x16.bitmask)
        (func (param f64) (result v128)
            local.get 0 f64x2.splat v128.const f64x2 2 nan:0x1 local.get 0 f64x2.splat f64x2.relaxed_nmadd)
        (func (param v128) (result v128)
            local.get 0 v128.const i16x8 0 1 2 3 -32 -8 16 24
            i8x16.shuffle 8 9 24 25 10 11 26 27 12 13 28 29 14 15 30 31 i32.const 19 i16x8.shr_s))",
    );
    s.memories[0].bytes[65528..].copy_from_slice(&[128, 0, 1, 127, 255, 255, 1, 128]);
    let other = Val::V128(std::array::from_fn(|i| if i % 2 == 1 { 128 } else { 0 }));
    assert_eq!(call(&mut s, 0, &[Val::I32(65529), other], &mut 32), Err(TrapKind::MemoryOutOfBounds.into()));
    let fused = Val::V128(std::array::from_fn(|i| [-f64::MAX, f64::NAN][i / 8].to_le_bytes()[i % 8]));
    let zipped = Val::V128(std::array::from_fn(|i| [-4096i16, -4, -4096, -1, -4096, 2, -4096, 3][i / 2].to_le_bytes()[i % 2]));
    for _ in 0..64 {
        assert_eq!(call(&mut s, 0, &[Val::I32(65528), other], &mut 32), Ok(vec![Val::I32(0x9393)]));
        assert_eq!(call(&mut s, 1, &[Val::F64(f64::MAX)], &mut 32), Ok(vec![fused]));
        assert_eq!(call(&mut s, 2, &[other], &mut 32), Ok(vec![zipped]));
    }
    ran(&jit);
}
#[test]
fn jit_memory_grow_reloads_base_and_len() {
    let (mut s, jit) = setup(
        "(module (memory 1 3) (func i32.const 1 memory.grow drop)
        (func (result i32) i32.const 0 i32.load drop call 0 i32.const 65536 i32.const 123 i32.store
            i32.const 65536 i32.load))",
    );
    assert_eq!(call(&mut s, 1, &[], &mut 32), Ok(vec![Val::I32(123)]));
    assert_eq!(s.memories[0].bytes.len(), 2 * PAGE_SIZE);
    ran(&jit);
}
#[test]
fn jit_infinite_loop_fuel_trap() {
    let (mut s, jit) = setup("(module (func loop br 0 end) (func (result i32) i32.const 7))");
    for mut fuel in [0, 1, 2, 17] {
        assert_eq!(call(&mut s, 0, &[], &mut fuel), Err(TrapKind::BudgetExceeded.into()));
        assert_eq!(fuel, 0);
    }
    let mut fuel = 2;
    assert_eq!(call(&mut s, 1, &[], &mut fuel), Ok(vec![Val::I32(7)]));
    assert_eq!(fuel, 1);
    ran(&jit);
}
#[test]
fn jit_host_import_no_duplicate_side_effects() {
    let jit = Arc::new(RelaxWasmJit::new());
    let mut s = WasmStore::default();
    s.set_jit_backend(Some(jit.clone()));
    let host = s.add_host_func(FuncType::default(), 42);
    let m = module(
        "(module (import \"host\" \"call\" (func)) (global (mut i32) (i32.const 0))
        (func global.get 0 i32.const 1 i32.add global.set 0 call 0) (func call 1))",
    );
    s.instantiate(m, &[ExternVal::Func(host)]).unwrap();
    let mut inv = Invocation::new(&s, s.instances[0].funcs[2], &[]).unwrap();
    let mut fuel = 100;
    assert!(matches!(inv.run(&mut s, &mut fuel, |_| true), Ok(Step::Host { id: 42, .. })));
    inv.resume(&[]).unwrap();
    assert!(matches!(inv.run(&mut s, &mut fuel, |_| true), Ok(Step::Done(_))));
    assert_eq!(s.globals[0].value, Val::I32(1));
    assert!(jit.stats().jit_calls >= 2);

    // Host addresses can appear in an already linked table, including after native execution.
    let (mut late, jit) = setup(
        "(module (type (func)) (table 1 funcref) (elem (i32.const 0) func 0)
        (global (mut i32) (i32.const 0)) (func)
        (func global.get 0 i32.const 1 i32.add global.set 0 i32.const 0 call_indirect (type 0)))",
    );
    assert_eq!(call(&mut late, 1, &[], &mut 30), Ok(vec![]));
    let before = jit.stats().jit_calls;
    assert!(before > 0);
    let host = late.add_host_func(FuncType::default(), 99);
    late.tables[0].elements[0] = Val::FuncRef(Some(host));
    let mut inv = Invocation::new(&late, late.instances[0].funcs[1], &[]).unwrap();
    let mut fuel = 30;
    assert!(matches!(inv.run(&mut late, &mut fuel, |_| true), Ok(Step::Host { id: 99, .. })));
    inv.resume(&[]).unwrap();
    assert!(matches!(inv.run(&mut late, &mut fuel, |_| true), Ok(Step::Done(_))));
    assert_eq!(late.globals[0].value, Val::I32(2));
    assert!(jit.stats().jit_calls > before);
}
#[test]
fn jit_disabled_allocates_zero_code_pages() {
    let jit = Arc::new(RelaxWasmJit::new());
    let mut s = WasmStore::default();
    s.instantiate(module("(module (func (result i32) i32.const 5))"), &[]).unwrap();
    assert_eq!(call(&mut s, 0, &[], &mut 5), Ok(vec![Val::I32(5)]));
    assert!(s.jit_backend().is_none());
    assert!(s.instances[0].jit_module().is_none());
    s.set_jit_backend(Some(jit.clone()));
    assert_eq!(jit.stats().compiled_funcs, 0);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(call(&mut s, 0, &[], &mut 5), Ok(vec![Val::I32(5)]));
    assert!(jit.stats().live_code_mappings > 0);
    let calls_before_disable = jit.stats().jit_calls;
    assert!(calls_before_disable > 0);
    s.set_jit_backend(None);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(call(&mut s, 0, &[], &mut 5), Ok(vec![Val::I32(5)]));
    assert_eq!(jit.stats().jit_calls, calls_before_disable);
}
#[test]
fn jit_depth_limit_exact_no_overrun() {
    let m = module(
        "(module (global (mut i32) (i32.const 0)) (func (param i32)
        global.get 0 i32.const 1 i32.add global.set 0 local.get 0 if
        local.get 0 i32.const 1 i32.sub call 0 end))",
    );
    let jit = Arc::new(RelaxWasmJit::new());
    for enable in [false, true] {
        let mut s = WasmStore::default();
        s.limits.max_call_depth = 5;
        if enable {
            s.set_jit_backend(Some(jit.clone()));
        }
        s.instantiate(m.clone(), &[]).unwrap();
        assert_eq!(call(&mut s, 0, &[Val::I32(4)], &mut 1000), Ok(vec![]));
        s.globals[0].value = Val::I32(0);
        assert_eq!(call(&mut s, 0, &[Val::I32(5)], &mut 1000), Err(TrapKind::CallStackExhausted.into()));
        assert_eq!(s.globals[0].value, Val::I32(5));
    }
    ran(&jit);
}
#[test]
fn jit_value_stack_limit_and_borderline_fallback() {
    let (mut s, jit) = setup(
        "(module (func (param i32) (result i32) local.get 0 if
        i32.const 1 i32.const 2 i32.const 3 drop drop drop end i32.const 42)
        (func (param i32) (result i32) i32.const 1 local.get 0 call 0 i32.add))",
    );
    assert_eq!(call(&mut s, 1, &[Val::I32(0)], &mut 100), Ok(vec![Val::I32(43)]));
    s.limits.max_value_stack = 4;
    assert_eq!(call(&mut s, 1, &[Val::I32(0)], &mut 100), Ok(vec![Val::I32(43)]));
    assert_eq!(call(&mut s, 1, &[Val::I32(1)], &mut 100), Err(TrapKind::CallStackExhausted.into()));
    assert!(jit.stats().interpreter_fallbacks > 0);
    ran(&jit);

    // The host-capable caller retains one operand under the native call.
    let mut store = WasmStore::default();
    let jit = Arc::new(RelaxWasmJit::new());
    store.set_jit_backend(Some(jit.clone()));
    let host = store.add_host_func(FuncType::default(), 1);
    let m = module(
        r#"(module (import "host" "unused" (func))
        (func (param i32) (result i32) local.get 0 if
           i32.const 1 i32.const 2 i32.const 3 drop drop drop end i32.const 42)
        (func (param i32) (result i32) i32.const 0 if call 0 end
           i32.const 1 local.get 0 call 1 i32.add))"#,
    );
    store.instantiate(m, &[ExternVal::Func(host)]).unwrap();
    store.limits.max_value_stack = 6;
    assert_eq!(call(&mut store, 2, &[Val::I32(1)], &mut 100), Ok(vec![Val::I32(43)]));
    ran(&jit);
    store.limits.max_value_stack = 4;
    let before = jit.stats();
    assert_eq!(call(&mut store, 2, &[Val::I32(0)], &mut 100), Ok(vec![Val::I32(43)]));
    assert_eq!(call(&mut store, 2, &[Val::I32(1)], &mut 100), Err(TrapKind::CallStackExhausted.into()));
    // Two native entries plus the continuation of the successful fallback.
    assert_eq!(jit.stats().jit_calls, before.jit_calls + 3);
    assert_eq!(jit.stats().interpreter_fallbacks, before.interpreter_fallbacks + 2);
}
#[test]
fn jit_huge_locals_declined_safely() {
    let text = format!(
        "(module (func (result i32) (local {}) i32.const 99) (func (result i32) i32.const 7))",
        "v128 ".repeat(2000)
    );
    let (mut s, jit) = setup(&text);
    assert!(!s.instances[0].jit_module().unwrap().has_func(0));
    assert_eq!(call(&mut s, 0, &[], &mut 128), Ok(vec![Val::I32(99)]));
    assert_eq!(call(&mut s, 1, &[], &mut 128), Ok(vec![Val::I32(7)]));
    assert!(jit.stats().declined_funcs > 0);
    ran(&jit);
}

fn spill_module(n: usize) -> Arc<CompiledModule> {
    use std::fmt::Write;
    let mut text = format!("(module (memory 1) (func (param i32) (result i32) (local {}) ", "v128 ".repeat(n));
    for i in 0..n {
        write!(text, "i32.const {} v128.load local.set {} ", 16 * i, i + 1).unwrap();
    }
    text.push_str("local.get 0 if local.get 0 i32.const 1 i32.sub call 0 drop end ");
    for i in 0..n {
        write!(text, "i32.const {} local.get {} v128.store ", 16 * i, i + 1).unwrap();
    }
    text.push_str("local.get 0) (func (result i32) i32.const 9))");
    module(&text)
}
#[test]
fn bodies_another_thread_compiles_run_while_it_goes_on() {
    const COUNT: usize = 400;
    let funcs: String = (0..COUNT).map(|i| format!("(func (result i32) i32.const {i})")).collect();
    let (mut store, jit) = setup(&format!("(module {funcs})"));
    let module = store.instances[0].jit_module().unwrap().clone();
    std::thread::scope(|scope| {
        scope.spawn(move || assert!((0..COUNT).all(|i| module.has_func(i))));
        for i in (0..COUNT).chain((0..COUNT).rev()) {
            assert_eq!(call(&mut store, i, &[], &mut 32), Ok(vec![Val::I32(i as i32)]));
        }
    });
    ran(&jit);
}
#[test]
fn jit_host_stack_safety_small_worker_thread() {
    let m = spill_module(136);
    let jit = Arc::new(RelaxWasmJit::new());
    let mut store = WasmStore::default();
    store.limits.max_value_stack = 72_000; // 500 frames, independently of the physical stack ceiling
    store.set_jit_backend(Some(jit.clone()));
    store.instantiate(m.clone(), &[]).unwrap();
    assert!(store.instances[0].jit_module().unwrap().has_func(0));
    std::thread::Builder::new()
        .stack_size(384 * 1024)
        .spawn(move || {
            assert_eq!(call(&mut store, 0, &[Val::I32(499)], &mut 2_000_000), Ok(vec![Val::I32(499)]));
            assert!(jit.stats().interpreter_fallbacks > 0);
            ran(&jit);
        })
        .unwrap()
        .join()
        .unwrap();

    // Also test cold compilation on a 384 KiB worker thread without prewarming on the parent thread.
    let cold_jit = Arc::new(RelaxWasmJit::new());
    let mut cold_store = WasmStore::default();
    cold_store.limits.max_value_stack = 72_000;
    cold_store.set_jit_backend(Some(cold_jit.clone()));
    cold_store.instantiate(m, &[]).unwrap();
    std::thread::Builder::new()
        .stack_size(384 * 1024)
        .spawn(move || {
            assert_eq!(call(&mut cold_store, 0, &[Val::I32(499)], &mut 2_000_000), Ok(vec![Val::I32(499)]));
            assert!(cold_jit.stats().interpreter_fallbacks > 0);
            ran(&cold_jit);
        })
        .unwrap()
        .join()
        .unwrap();
}
#[test]
fn jit_host_free_call_indirect_runs_natively() {
    let (mut s, jit) = setup(
        "(module (type (func (param i32) (result i32))) (table 2 funcref) (elem (i32.const 0) func 0)
        (func (type 0) local.get 0 i32.const 10 i32.add)
        (func (param i32 i32) (result i32) local.get 0 local.get 1 call_indirect (type 0)))",
    );
    assert_eq!(call(&mut s, 1, &[Val::I32(32), Val::I32(0)], &mut 50), Ok(vec![Val::I32(42)]));
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
    ran(&jit);
    assert_eq!(call(&mut s, 1, &[Val::I32(32), Val::I32(1)], &mut 50), Err(TrapKind::UninitializedElement.into()));
    assert_eq!(call(&mut s, 1, &[Val::I32(32), Val::I32(5)], &mut 50), Err(TrapKind::UndefinedElement.into()));
}
#[test]
fn jit_indirect_compares_nested_types_across_instances() {
    let (mut s, jit) = setup(
        "(module (type (func (result i32))) (type (func (param (ref null 0))))
        (table 1 funcref) (func ref.null 0 i32.const 0 call_indirect (type 1)))",
    );
    for (result, expected) in [("i32", Ok(vec![])), ("i64", Err(TrapKind::IndirectCallTypeMismatch.into()))] {
        let target = module(&format!(
            "(module (type (func)) (type (func (result {result}))) (func (param (ref null 1))))"
        ));
        let owner = s.instantiate(target, &[]).unwrap();
        s.tables[0].elements[0] = Val::FuncRef(Some(s.instances[owner].funcs[0]));
        assert_eq!(call(&mut s, 0, &[], &mut 32), expected);
    }
    ran(&jit);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}
#[test]
fn jit_typed_reference_edges_and_calls() {
    let (mut s, jit) = setup(
        "(module (type (func (result i32)))
        (func (type 0) i32.const 42)
        (func (param (ref null 0)) (result i32)
            block (result (ref 0))
                i32.const 77 local.get 0 br_on_non_null 0 return
            end call_ref 0)
        (func (param (ref null 0)) (result i32)
            block local.get 0 br_on_null 0 return_call_ref 0 end i32.const 88)
        (func (param (ref null 0)) (result i32) local.get 0 ref.as_non_null call_ref 0)
        (func (result i32) ref.null 0 call_ref 0))",
    );
    let f = Val::FuncRef(Some(s.instances[0].funcs[0]));
    let wrong = Val::FuncRef(Some(s.instances[0].funcs[1]));
    assert_eq!(call(&mut s, 1, &[wrong], &mut 32), Err(TrapKind::HostException.into()));
    for (i, on_null) in [(1, Ok(vec![Val::I32(77)])), (2, Ok(vec![Val::I32(88)])),
                         (3, Err(TrapKind::NullReference.into()))] {
        assert_eq!(call(&mut s, i, &[f], &mut 32), Ok(vec![Val::I32(42)]));
        assert_eq!(call(&mut s, i, &[Val::FuncRef(None)], &mut 32), on_null);
    }
    assert_eq!(call(&mut s, 4, &[], &mut 32), Err(TrapKind::NullFunction.into()));
    assert_eq!(jit.stats().compiled_funcs, 5);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);

    // A reference supplied after compilation can require a resumable host call.
    let host = s.add_host_func(FuncType { params: vec![], results: vec![ValType::I32] }, 15);
    let before = jit.stats().jit_calls;
    for i in [1, 2] {
        let mut inv = Invocation::new(&s, s.instances[0].funcs[i], &[Val::FuncRef(Some(host))]).unwrap();
        let mut fuel = 32;
        assert!(matches!(inv.run(&mut s, &mut fuel, |_| true), Ok(Step::Host { id: 15, .. })));
        inv.resume(&[Val::I32(12)]).unwrap();
        let Step::Done(values) = inv.run(&mut s, &mut fuel, |_| true).unwrap() else { panic!() };
        assert_eq!(values, [Val::I32(12)]);
    }
    assert!(jit.stats().jit_calls > before);
}
#[test]
fn late_throwing_target_unwinds_through_dynamic_caller() {
    let (mut s, jit) = setup("(module (type (func (result i32))) (table 1 funcref)
        (elem (i32.const 0) func 0)
        (func (type 0) i32.const 7)
        (func (export \"run\") (type 0) i32.const 0 call_indirect (type 0)))");
    assert_eq!(call(&mut s, 1, &[], &mut 32), Ok(vec![Val::I32(7)]));
    ran(&jit);
    let id = s.instantiate(module("(module (import \"m\" \"run\" (func (result i32)))
        (tag $e (param i32))
        (func (result i32) i32.const 9 throw $e)
        (func (result i32) (try_table (result i32) (catch $e 0) (call 0))))"),
        &[ExternVal::Func(s.instances[0].funcs[1])]).unwrap();
    s.tables[0].elements[0] = Val::FuncRef(Some(s.instances[id].funcs[1]));
    let mut inv = Invocation::new(&s, s.instances[id].funcs[2], &[]).unwrap();
    let Step::Done(values) = inv.run(&mut s, &mut 32, |_| true).unwrap() else { panic!() };
    assert_eq!(values, [Val::I32(9)]);
}
#[test]
fn jit_wide_indices_do_not_alias_zero() {
    let (mut s, jit) = setup(
        "(module (type (func)) (memory i64 1 2) (table i64 1 funcref)
        (elem (i64.const 0) func 0) (func)
        (func (param i64) (result i64) local.get 0 memory.grow)
        (func (param i64) (result i32) local.get 0 i32.load)
        (func (param i64) (result v128) local.get 0 v128.load)
        (func (param i64) (result funcref) local.get 0 table.get)
        (func (param i64) local.get 0 call_indirect (type 0)))",
    );
    let high = [Val::I64(1 << 32)];
    assert_eq!(call(&mut s, 1, &high, &mut 32), Ok(vec![Val::I64(-1)]));
    assert_eq!(call(&mut s, 1, &[Val::I64(1)], &mut 32), Ok(vec![Val::I64(1)]));
    for i in [2, 3] {
        assert_eq!(call(&mut s, i, &high, &mut 32), Err(TrapKind::MemoryOutOfBounds.into()));
    }
    assert_eq!(call(&mut s, 4, &high, &mut 32), Err(TrapKind::TableOutOfBounds.into()));
    assert_eq!(call(&mut s, 5, &high, &mut 32), Err(TrapKind::UndefinedElement.into()));
    assert_eq!(jit.stats().compiled_funcs, 5);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}
#[test]
fn jit_tail_call_self_and_mutual_constant_stack() {
    let (mut s,jit)=setup("(module (type (func (param i32) (result i32))) (table 1 funcref) (elem (i32.const 0) func 1)
      (func (type 0) local.get 0 if local.get 0 i32.const 1 i32.sub return_call 0 end i32.const 3)
      (func (type 0) local.get 0 if local.get 0 i32.const 1 i32.sub return_call 2 end i32.const 4)
      (func (type 0) local.get 0 if local.get 0 i32.const 1 i32.sub i32.const 0 return_call_indirect (type 0) end i32.const 4))");
    s.limits.max_call_depth = 16;
    std::thread::Builder::new()
        .stack_size(384 * 1024)
        .spawn(move || {
            assert_eq!(call(&mut s, 0, &[Val::I32(100_000)], &mut 100_002), Ok(vec![Val::I32(3)]));
            assert_eq!(call(&mut s, 1, &[Val::I32(50_000)], &mut 50_002), Ok(vec![Val::I32(4)]));
            ran(&jit);
        })
        .unwrap()
        .join()
        .unwrap();
}
#[test]
fn jit_emitted_frame_bytes_extraction_and_cap() {
    use relax_backend::{
        rir::*,
        standalone::{self, Alloc, Passes},
    };
    let mut f = Func::new("wasm_frame".into(), 0);
    f.block();
    f.set_keep_frames(true);
    let x = f.vreg(Cls::I);
    f.set_params([x]);
    f.set_rets([Cls::I]);
    f.blocks[0].term = Term::Ret1(x);
    let e = standalone::compile(&relax_session::Options::default(), &mut f, Passes::Kernel, Alloc::Thorough, &|_| None)
        .unwrap();
    let info = split_unwind_info(e.code.bytes()).host.unwrap();
    let raw = info.sp_off + 16 + info.staged.iter().map(|&(_, b)| b).max().unwrap_or(0);
    let small = makepad_web_wasm_jit::emitted_frame_bytes(&e).unwrap();
    assert_eq!(small, (raw + 15) & !15);
    assert!(small < MAX_JIT_FRAME_BYTES);
    // Keep distinct vector values live across an opaque call so both register allocators spill.
    let mut spills = Func::new("wasm_spilled_frame".into(), 0);
    spills.block();
    spills.set_keep_frames(true);
    let ptr = spills.vreg(Cls::I);
    spills.params.push(ptr.into());
    let opaque = spills.vreg(Cls::I);
    spills.params.push(opaque.into());
    let mut vectors = vec![];
    for i in 0..64 {
        let v = spills.vreg(Cls::V128);
        spills.blocks.at_mut(0).push(Inst::VLoad(v, ptr, i * 16), 0);
        vectors.push(v);
    }
    let clobber = spills.ops.call(Callee::Indirect(opaque), [ptr], []);
    spills.blocks.at_mut(0).push(clobber, 0);
    for (i, v) in vectors.into_iter().enumerate() {
        spills.blocks.at_mut(0).push(Inst::VStore(ptr, i as i32 * 16, v), 0);
    }
    spills.blocks[0].term = Term::Ret0;
    let spilled =
        standalone::compile(&relax_session::Options::default(), &mut spills, Passes::Blocks, Alloc::Thorough, &|_| {
            None
        })
        .unwrap();
    let info = split_unwind_info(spilled.code.bytes()).host.unwrap();
    let raw = info.sp_off + 16 + info.staged.iter().map(|&(_, b)| b).max().unwrap_or(0);
    let big = makepad_web_wasm_jit::emitted_frame_bytes(&spilled).unwrap();
    assert_eq!(big, (raw + 15) & !15);
    assert!(big > small, "live vectors must grow the extracted host frame");
    let jit = Arc::new(RelaxWasmJit::new());
    let m = spill_module(320);
    let jm = jit.compile_module(&m);
    assert!(!jm.has_func(0), "320 live vectors across recursion exceed one native frame page");
    let mut store = WasmStore::default();
    store.set_jit_backend(Some(jit.clone()));
    store.instantiate(m, &[]).unwrap();
    assert_eq!(call(&mut store, 1, &[], &mut 10), Ok(vec![Val::I32(9)]));
    ran(&jit);
}

#[test]
fn jit_call_into_gc_preserves_trap_and_mutation() {
    let (mut store, jit) = setup(r#"(module
      (type $a (array (mut i16)))
      (global $v (ref $a) (array.new_fixed $a 2 (i32.const 5) (i32.const 7)))
      (func $update (param i32) (result i32)
        global.get $v i32.const 0 global.get $v i32.const 0 array.get_u $a
        i32.const 1 i32.add array.set $a
        global.get $v local.get 0 array.get_u $a)
      (func (param i32) (result i32) local.get 0 call $update))"#);
    assert_eq!(call(&mut store, 1, &[Val::I32(2)], &mut 100), Err(TrapKind::ArrayOutOfBounds.into()));
    assert_eq!(call(&mut store, 1, &[Val::I32(0)], &mut 100), Ok(vec![Val::I32(7)]));
    ran(&jit);
    assert!(jit.stats().interpreter_fallbacks >= 2);
}

#[test]
fn jit_i31_is_unboxed_and_checks_null() {
    let (mut store, jit) = setup(r#"(module
        (func (param i32) (result i32 i32)
          local.get 0 ref.i31 i31.get_s local.get 0 ref.i31 i31.get_u)
        (func (result i32) ref.null i31 i31.get_s))"#);
    for n in [0, -1, i32::MIN, 0x4000_0000, 0x3fff_ffff] {
        assert_eq!(call(&mut store, 0, &[Val::I32(n)], &mut 32),
            Ok(vec![Val::I32(n << 1 >> 1), Val::I32(n & i32::MAX)]));
    }
    assert_eq!(call(&mut store, 1, &[], &mut 10), Err(TrapKind::NullI31.into()));
    ran(&jit);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}

#[test]
fn suspended_native_frames_keep_roots_and_rebind_after_growth() {
    let jit = Arc::new(RelaxWasmJit::new());
    let mut store = WasmStore::default();
    store.set_jit_backend(Some(jit.clone()));
    let host = store.add_host_func(FuncType { params: vec![ValType::I32], results: vec![ValType::I32] }, 8);
    let m = module(r#"(module (import "env" "host" (func (param i32) (result i32)))
        (memory 1 2) (global (mut i32) (i32.const 0))
        (func (result i32)
            i32.const 7 i32.const 42 call 0 i32.add global.get 0 i32.add
            i32.const 65536 i32.load i32.add memory.size i32.add)
        (func (param externref) (result externref i32)
            local.get 0 call 1))"#);
    store.instantiate(m, &[ExternVal::Func(host)]).unwrap();
    let root = Val::ExternRef(Some(15));
    for n in 0..40 {
        let mut inv = Invocation::new(&store, store.instances[0].funcs[2], &[root]).unwrap();
        let mut fuel = 30;
        let Step::Host { id, args, .. } = inv.run(&mut store, &mut fuel, |_| true).unwrap() else { panic!() };
        assert_eq!((id, args, fuel), (8, vec![Val::I32(42)], 27));
        assert_eq!(inv.frame_owners().collect::<Vec<_>>(), [0, 0]);
        let mut roots = vec![];
        inv.visit_references(|v| roots.push(v));
        assert_eq!(roots, [root, root]);
        if n == 0 { assert_eq!(store.grow_memory(0, 1, |_| true), Some(1)); }
        store.memories[0].bytes[65536] = 4;
        store.globals[0].value = Val::I32(n);
        inv.resume(&[Val::I32(6)]).unwrap();
        let Step::Done(values) = inv.run(&mut store, &mut fuel, |_| true).unwrap() else { panic!() };
        assert_eq!(values, [root, Val::I32(19 + n)]);
        assert_eq!(fuel, 27);
    }
    assert_eq!(jit.stats().optimized_funcs, 2);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}

#[test]
fn promoted_indirect_sites_observe_table_set_and_check_signature() {
    let (mut store, jit) = setup(r#"(module (type (func (result i32)))
        (table 1 funcref) (elem (i32.const 0) func 0) (elem declare func 1 2)
        (func (type 0) i32.const 6) (func (type 0) i32.const 7) (func)
        (func (param funcref) (result i32)
            i32.const 0 ref.func 0 table.set 0
            i32.const 0 call_indirect (type 0)
            i32.const 0 call_indirect (type 0) i32.add
            i32.const 0 local.get 0 table.set 0
            i32.const 0 call_indirect (type 0) i32.add))"#);
    let func = Val::FuncRef(Some(store.instances[0].funcs[1]));
    for _ in 0..40 {
        assert_eq!(call(&mut store, 3, &[func], &mut 32), Ok(vec![Val::I32(19)]));
    }
    let before = jit.stats();
    assert_eq!(before.optimized_funcs, 3);
    assert_eq!(call(&mut store, 3, &[func], &mut 32), Ok(vec![Val::I32(19)]));
    // Entry, first miss and post-mutation miss. The repeated target runs inline.
    assert_eq!(jit.stats().jit_calls - before.jit_calls, 3);
    let wrong = Val::FuncRef(Some(store.instances[0].funcs[2]));
    assert_eq!(call(&mut store, 3, &[wrong], &mut 32), Err(TrapKind::IndirectCallTypeMismatch.into()));
    assert_eq!(call(&mut store, 3, &[Val::FuncRef(None)], &mut 32), Err(TrapKind::UninitializedElement.into()));
}

#[test]
fn wide_call_scratch_and_large_kernel_promotion() {
    let (mut s, jit) = setup(&format!("(module
        (func (param {}) (result i64) local.get 64)
        (func (result i64) {} i64.const -1 call 0)
        (func (param i32) (result i32) local.get 0 {}))",
        "i64 ".repeat(65), "i64.const 0 ".repeat(64), "i32.const 1 i32.add ".repeat(1100)));
    for _ in 0..40 {
        assert_eq!(call(&mut s, 1, &[], &mut 32), Ok(vec![Val::I64(-1)]));
        assert_eq!(call(&mut s, 2, &[Val::I32(9)], &mut 32), Ok(vec![Val::I32(1109)]));
    }
    assert_eq!(jit.stats().optimized_funcs, 3);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}

#[test]
fn scalar_import_aliases_and_large_memory_offsets() {
    let jit = Arc::new(RelaxWasmJit::new());
    let mut store = WasmStore::default();
    store.set_jit_backend(Some(jit.clone()));
    let shared = store.new_global(GlobalType { value: ValType::I64, mutable: true }, Val::I64(0)).unwrap();
    let m = module(r#"(module
        (import "env" "a" (global (mut i64))) (import "env" "b" (global (mut i64)))
        (memory 1) (global f64 (f64.const -0.0)) (global (mut f64) (f64.const 0.0))
        (func (param i64) (result i64 i64)
            local.get 0 global.set 0 global.get 1
            global.get 2 global.set 3 global.get 3 i64.reinterpret_f64)
        (func (param i32) (result i32) local.get 0 i32.load offset=4294967295))"#);
    store.instantiate(m, &[ExternVal::Global(shared), ExternVal::Global(shared)]).unwrap();
    for n in 0..40 {
        let v = Val::I64(i64::MAX - n);
        assert_eq!(call(&mut store, 0, &[v], &mut 32), Ok(vec![v, Val::I64(i64::MIN)]));
        assert_eq!(store.globals[shared].value, v);
        assert_eq!(call(&mut store, 1, &[Val::I32(1)], &mut 32), Err(TrapKind::MemoryOutOfBounds.into()));
    }
    assert_eq!(jit.stats().optimized_funcs, 2);
}
