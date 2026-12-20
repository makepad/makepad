//! WASM_PERF=1 enables repeated samples and the full slab workload. Run the
//! release test binary with --nocapture --test-threads=1 to isolate the samples.
//! WASM_PERF_GUEST may point to a wasm32 build of support/dispatch_guest.rs.
#![forbid(unsafe_code)]
use makepad_web_wasm::{jit::jit_ir::Instr, wast::wat_to_wasm, *};
use makepad_web_wasm_jit::RelaxWasmJit;
use std::{fmt::Write, sync::Arc, time::Instant};

fn timed() -> bool { std::env::var_os("WASM_PERF").is_some() }

fn measure(name: &str, native: bool, repeats: u32, mut run: impl FnMut()) {
    let start = Instant::now();
    run();
    let first = start.elapsed().as_nanos();
    if !timed() { return; }
    // Let call-count tiering and any lazy compilation settle before the median.
    for _ in 0..128 { run(); }
    let mut samples = [0; 7];
    for sample in &mut samples {
        let start = Instant::now();
        for _ in 0..repeats { run(); }
        *sample = start.elapsed().as_nanos() / u128::from(repeats);
    }
    samples.sort_unstable();
    let mode = if native { "jit" } else { "interp" };
    println!("{name} {mode} first_ns={first} median_ns={} repeats={repeats}", samples[3]);
}

fn footprint(label: &str) {
    if !timed() { return; }
    if let (Ok(status), Ok(maps)) = (std::fs::read_to_string("/proc/self/status"), std::fs::read_to_string("/proc/self/maps")) {
        let kb = |key| status.lines().find(|line| line.starts_with(key))
            .and_then(|line| line.split_whitespace().nth(1)).unwrap_or("?");
        println!("{label} rss_kib={} peak_kib={} vmas={}", kb("VmRSS:"), kb("VmHWM:"), maps.lines().count());
    }
}

fn instantiate(bytes: &[u8], native: bool) -> (WasmStore, Arc<RelaxWasmJit>) {
    let m = Arc::new(compile(bytes, WasmLimits::default()).unwrap());
    let jit = Arc::new(RelaxWasmJit::new());
    let mut store = WasmStore::default();
    if native { store.set_jit_backend(Some(jit.clone())); }
    let imports: Vec<_> = m.imports().iter().map(|import| {
        assert_eq!(import.name, "seed");
        ExternVal::Func(store.add_host_func(FuncType { params: vec![ValType::I32], results: vec![] }, 1))
    }).collect();
    store.instantiate(m, &imports).unwrap();
    (store, jit)
}

fn export(store: &WasmStore, name: &str) -> FuncAddr {
    let Some(ExternVal::Func(addr)) = store.instances[0].export(name) else { panic!("missing {name}") };
    addr
}

fn check_call(store: &mut WasmStore, addr: FuncAddr, n: i32, expected: i32, stack_top: Option<i32>) {
    let mut inv = Invocation::new(store, addr, &[Val::I32(n)]).unwrap();
    let mut fuel = 1_000_000;
    if let Some(top) = stack_top {
        let Step::Host { id: 1, args, .. } = inv.run(store, &mut fuel, |_| true).unwrap() else { panic!("expected seed") };
        let [Val::I32(out)] = args[..] else { panic!("expected pointer") };
        let Val::I32(sp) = store.globals[0].value else { panic!("expected stack pointer") };
        assert!(sp <= out && out <= top - 4);
        store.memories[0].bytes[out as usize..][..4].copy_from_slice(&5u32.to_le_bytes());
        inv.resume(&[]).unwrap();
    }
    let Step::Done(results) = inv.run(store, &mut fuel, |_| true).unwrap() else { panic!("unexpected host call") };
    assert_eq!(results, [Val::I32(expected)]);
    if let Some(top) = stack_top { assert_eq!(store.globals[0].value, Val::I32(top)); }
}

// Keep the same host contract and dispatch loop available on machines without a wasm32 toolchain.
const DISPATCH: &str = r#"(module
    (type (func (param i32 i32) (result i32)))
    (import "env" "seed" (func (param i32)))
    (memory 1) (global $__stack_pointer (mut i32) (i32.const 65536))
    (table 2 funcref) (elem (i32.const 0) func 1 2)
    (func (type 0) local.get 0 i32.const 5 i32.rotl local.get 1 i32.xor)
    (func (type 0) local.get 0 i32.const 33 i32.mul local.get 1 i32.add)
    (func (export "run") (param i32) (result i32) (local i32)
        global.get 0 i32.const 16 i32.sub global.set 0
        global.get 0 call 0 global.get 0 i32.load local.set 1
        block loop
            local.get 0 i32.eqz br_if 1
            local.get 1 local.get 0 local.get 1 local.get 0 i32.xor i32.const 1 i32.and
            call_indirect (type 0) local.set 1
            local.get 0 i32.const 1 i32.sub local.set 0 br 0
        end end
        global.get 0 i32.const 16 i32.add global.set 0 local.get 1))"#;

#[test]
fn host_dispatch() {
    let (label, bytes) = match std::env::var_os("WASM_PERF_GUEST") {
        Some(path) => ("rust", std::fs::read(path).unwrap()),
        None => ("wat", wat_to_wasm(DISPATCH).unwrap()),
    };
    const N: u32 = 1024;
    let expected = (1..=N).rev().fold(5u32, |x, i| {
        if (x ^ i) & 1 == 0 { x.rotate_left(5) ^ i } else { x.wrapping_mul(33).wrapping_add(i) }
    });
    for native in [false, true] {
        let (mut store, jit) = instantiate(&bytes, native);
        let m = store.instances[0].module.clone();
        assert_eq!(m.imported_funcs(), 1);
        assert!(m.defined_funcs().iter().flat_map(|f| f.code.iter()).any(|op| matches!(op, Instr::Indirect(..))));
        let addr = export(&store, "run");
        let Val::I32(top) = store.globals[0].value else { panic!("expected stack pointer") };
        if native { footprint("dispatch linked"); }
        measure(label, native, 32, || check_call(&mut store, addr, N as i32, expected as i32, Some(top)));
        measure("host_roundtrip", native, 2048, || check_call(&mut store, addr, 0, 5, Some(top)));
        if native {
            let stats = jit.stats();
            println!("{label} defined={} {stats:?}", m.defined_funcs().len());
            assert!(stats.jit_calls > 0);
            footprint("dispatch warm");
        }
    }
    // Isolate code generation from guest execution on a fresh instance.
    let (store, jit) = instantiate(&bytes, true);
    let module = store.instances[0].jit_module().unwrap();
    let start = Instant::now();
    for i in 0..store.instances[0].module.defined_funcs().len() {
        if store.jit_eligible(0, i) { assert!(module.has_func(i)); }
    }
    println!("{label} eligible_compile_ns={} compiled={}", start.elapsed().as_nanos(), jit.stats().compiled_funcs);
}

#[test]
fn hot_loops() {
    let bytes = wat_to_wasm(r#"(module
        (memory 1) (global (mut i32) (i32.const 65536)) (global i32 (i32.const 16))
        (func (export "entry") (param i32) (result i32) local.get 0)
        (func (export "memory") (param i32) (result i32) (local i32)
            loop
                local.get 0 local.get 0 i32.store offset=16
                local.get 1 local.get 0 i32.load offset=16 i32.add local.set 1
                local.get 0 i32.const 4 i32.sub local.tee 0 br_if 0
            end local.get 1)
        (func $rec (export "globals") (param i32) (result i32)
            local.get 0 if (result i32)
                global.get 0 global.get 1 i32.sub global.set 0
                local.get 0 i32.const 1 i32.sub call $rec
                global.get 0 global.get 1 i32.add global.set 0
            else global.get 0 end)
        (func (export "br_if") (param i32) (result i32) (local i32)
            block loop
                local.get 1 local.get 0 i32.eqz br_if 1
                local.get 0 i32.add local.set 1
                local.get 0 i32.const 1 i32.sub local.set 0 br 0
            end end local.get 1)
        (func (export "shuffle") (param i32) (result i32) (local v128)
            loop
                local.get 1 local.get 0 i8x16.splat
                i8x16.shuffle 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 local.set 1
                local.get 0 i32.const 1 i32.sub local.tee 0 br_if 0
            end local.get 1 i32x4.extract_lane 0)
        (func (export "f64") (param i32) (result i32) (local i32)
            loop
                local.get 1 local.get 0 f64.convert_i32_s f64.const 0.25 f64.mul
                f64.const -1 f64.copysign f64.trunc f64.const -128 f64.max
                i32.trunc_f64_s i32.add local.set 1
                local.get 0 i32.const 1 i32.sub local.tee 0 br_if 0
            end local.get 1))"#).unwrap();
    for native in [false, true] {
        let (mut store, jit) = instantiate(&bytes, native);
        // The taken edge discards the pending sum, so this must exercise BrIf.
        let (_, _, branch) = store.wasm_body(export(&store, "br_if")).unwrap();
        assert!(branch.code.iter().any(|op| matches!(op, Instr::BrIf(_))));
        for (name, n, expected, repeats) in [
            ("entry", 42, 42, 8192), ("memory", 4096, 4 * 512 * 1025, 128),
            ("globals", 64, 65536 - 64 * 16, 512), ("br_if", 1024, 512 * 1025, 128),
            ("shuffle", 1024, 0x0d0e0f10, 64), ("f64", 1024, (1i32..=1024).map(|i| -(i / 4).min(128)).sum(), 64),
        ] {
            let addr = export(&store, name);
            let before = jit.stats().jit_calls;
            measure(name, native, repeats, || check_call(&mut store, addr, n, expected, None));
            if native { assert!(jit.stats().jit_calls > before, "{name}"); }
        }
    }
}

#[test]
fn slab_lifetime() {
    let n = if timed() { 2048 } else { 8 };
    let mut wat = String::from("(module");
    for i in 0..n {
        write!(wat, " (func (param i32) (result i32) local.get 0 i32.const {i} i32.add)").unwrap();
    }
    wat.push(')');
    let (mut store, jit) = instantiate(&wat_to_wasm(&wat).unwrap(), true);
    let module = store.instances[0].jit_module().unwrap().clone();
    footprint("slabs linked");
    let start = Instant::now();
    for i in 0..n { assert!(module.has_func(i)); }
    let elapsed = start.elapsed().as_nanos();
    for i in 0..n {
        let addr = store.instances[0].funcs[i];
        check_call(&mut store, addr, 1, i as i32 + 1, None);
    }
    let stats = jit.stats();
    println!("slabs funcs={n} compile_ns={elapsed} {stats:?}");
    footprint("slabs compiled");
    assert_eq!(stats.compiled_funcs, n as u64);
    assert!(stats.live_code_mappings > 0);
    store.release_instance(0);
    assert_eq!(jit.stats().live_code_mappings, stats.live_code_mappings);
    drop(module);
    assert_eq!(jit.stats().live_code_mappings, 0);
    footprint("slabs released");
}
