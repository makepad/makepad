#![forbid(unsafe_code)]
#[path = "../../wasm/tests/support/kernels.rs"]
mod kernels;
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
    assert_eq!(jit.stats().jit_calls, 0);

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
    assert_eq!(jit.stats().jit_calls, before);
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

    // The host-capable caller stays in the interpreter and retains one operand under the call.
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
    assert_eq!(jit.stats().jit_calls, before.jit_calls);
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
    f.keep_frames = true;
    let x = f.vreg(Cls::I);
    f.params.push(x);
    f.rets.push(Cls::I);
    f.blocks[0].term = Term::Ret(vec![x]);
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
    spills.keep_frames = true;
    let ptr = spills.vreg(Cls::I);
    spills.params.push(ptr);
    let opaque = spills.vreg(Cls::I);
    spills.params.push(opaque);
    let mut vectors = vec![];
    for i in 0..64 {
        let v = spills.vreg(Cls::V128);
        spills.blocks[0].insts.push(Inst::VLoad(v, ptr, i * 16));
        vectors.push(v);
    }
    spills.blocks[0].insts.push(Inst::Call(Callee::Indirect(opaque), vec![ptr], vec![]));
    for (i, v) in vectors.into_iter().enumerate() {
        spills.blocks[0].insts.push(Inst::VStore(ptr, i as i32 * 16, v));
    }
    spills.blocks[0].term = Term::Ret(vec![]);
    let count = spills.blocks[0].insts.len();
    spills.blocks[0].pos.resize(count, 0);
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
