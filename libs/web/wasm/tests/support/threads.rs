use makepad_web_wasm::{
    compile, jit::WasmJitBackend, CompiledModule, ExternVal, Invocation, Limits, Step, TrapKind,
    Val, WasmError, WasmLimits, WasmStore,
};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

fn leb(out: &mut Vec<u8>, mut n: usize) {
    while n >= 128 { out.push(n as u8 | 128); n >>= 7; }
    out.push(n as u8);
}

// All functions have type () -> i32. Build the binary directly so the checks
// cover the production decoder and don't depend on the WAT proposal encoder.
pub fn binary(memory: &[u8], bodies: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    bytes.extend([1, 5, 1, 0x60, 0, 1, 0x7f]);
    if memory.first() == Some(&2) { bytes.extend(memory); }
    let n = u8::try_from(bodies.len()).unwrap();
    bytes.extend([3, n+1, n]);
    bytes.resize(bytes.len()+bodies.len(), 0);
    if memory.first() == Some(&5) { bytes.extend(memory); }
    let mut code = vec![n];
    for body in bodies {
        leb(&mut code, body.len()+2);
        code.push(0);
        code.extend(body);
        code.push(0x0b);
    }
    bytes.push(10);
    leb(&mut bytes, code.len());
    bytes.extend(code);
    bytes
}

fn instantiate(store: &mut WasmStore, module: Arc<CompiledModule>, imports: &[ExternVal]) {
    let id = store.instantiate(module, imports).unwrap();
    assert_eq!(id, 0);
    if store.jit_backend().is_some() {
        let inst = &store.instances[id];
        for i in 0..inst.funcs.len() {
            assert!(inst.jit_module().unwrap().has_func(i), "JIT declined atomic function {i}");
        }
    }
}

pub fn call(store: &mut WasmStore, i: usize) -> Result<i32, WasmError> {
    let mut invocation = Invocation::new(store, store.instances[0].funcs[i], &[])?;
    let mut fuel = 10_000;
    let Step::Done(values) = invocation.run(store, &mut fuel, |_| true)? else { panic!("host call"); };
    let [Val::I32(n)] = values[..] else { panic!("unexpected results {values:?}"); };
    Ok(n)
}

pub fn atomic_stress(backend: Option<Arc<dyn WasmJitBackend>>) {
    const WORKERS: usize = 4;
    const ROUNDS: usize = 1024;
    let wait = |wide: bool| {
        let mut bytes = vec![0x41, 8, if wide { 0x42 } else { 0x41 }, 0, 0x42];
        // Positive i64.const 500,000,000 ns (no worker is left blocked on failure).
        leb(&mut bytes, 500_000_000);
        bytes.extend([0xfe, 1 + u8::from(wide), 2 + u8::from(wide), 0]);
        bytes
    };
    let bytes = binary(&[2, 9, 1, 1, b'm', 1, b'b', 2, 3, 1, 2], &[
        vec![0x41,0, 0x41,1, 0xfe,0x1e,2,0],           // add
        vec![0x41,4, 0x41,0, 0x41,1, 0xfe,0x48,2,0],   // cmpxchg
        wait(false), wait(true),
        vec![0x41,8, 0x41,1, 0xfe,0,2,0],              // notify one
        vec![0x41,0, 0xfe,0x10,2,0],                   // load
    ]);
    let module = Arc::new(compile(&bytes, WasmLimits::default()).unwrap());
    let mut main = WasmStore::default();
    main.set_jit_backend(backend.clone());
    let addr = main.new_shared_memory(Limits { min: 1, max: Some(2) }).unwrap();
    instantiate(&mut main, module.clone(), &[ExternVal::Memory(addr)]);
    let barrier = Arc::new(Barrier::new(WORKERS + 1));
    let mut workers = vec![];
    for i in 0..WORKERS {
        let mut worker = WasmStore::default();
        worker.set_jit_backend(backend.clone());
        let local = worker.import_shared_memory(&main.memories[addr]).unwrap();
        instantiate(&mut worker, module.clone(), &[ExternVal::Memory(local)]);
        let ready = barrier.clone();
        workers.push(std::thread::spawn(move || {
            ready.wait();
            let status = call(&mut worker, 2 + i%2).unwrap();
            assert_eq!(status, 0, "waiter missed notification");
            let won = call(&mut worker, 1).unwrap() == 0;
            let mut observed = 0;
            for _ in 0..ROUNDS { observed += call(&mut worker, 0).unwrap() as u64; }
            (won, observed)
        }));
    }
    barrier.wait();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut wakes = 0;
    while wakes < WORKERS {
        let n = call(&mut main, 4).unwrap();
        assert!((0..=1).contains(&n));
        wakes += n as usize;
        assert!(Instant::now() < deadline, "only {wakes} waiters woke");
        if n == 0 { std::thread::yield_now(); }
    }
    let mut winners = 0;
    let mut sum = 0;
    for worker in workers {
        let (won, observed) = worker.join().unwrap();
        winners += usize::from(won);
        sum += observed;
    }
    let expected = (WORKERS * ROUNDS) as u64;
    assert_eq!(winners, 1);
    assert_eq!(sum, expected * (expected - 1) / 2);
    assert_eq!(call(&mut main, 5).unwrap(), expected as i32);
    assert_eq!(call(&mut main, 4).unwrap(), 0);
    eprintln!("atomic increments={expected} cmpxchg_winners={winners} wakes={wakes} lost_wakeups={}", WORKERS-wakes);
}

pub fn atomic_operations(backend: Option<Arc<dyn WasmJitBackend>>) {
    for wide in [false, true] {
        let addr = if wide { 0x42 } else { 0x41 };
        let mut bodies = vec![];
        // Each width goes through store, add, sub, and, or, xor, exchange,
        // successful cmpxchg, failed cmpxchg, load. Check *every* old value.
        for (lane, align) in [2,3,0,1,0,1,2].into_iter().enumerate() {
            let i64_value = matches!(lane, 1 | 4 | 5 | 6);
            let value = if i64_value { 0x42 } else { 0x41 };
            let mut body = vec![addr,0, value,5, 0xfe,0x17+lane as u8,align,8, 0xfe,3,0];
            for (base, rhs, expected) in [(0x1e,4,5), (0x25,3,9), (0x2c,5,6), (0x33,2,4),
                (0x3a,3,6), (0x41,1,5), (0x48,1,1), (0x48,1,7), (0x10,0,7)] {
                body.extend([addr,0]);
                if base != 0x10 { body.extend([value,rhs]); }
                if base == 0x48 { body.extend([value,7]); }
                body.extend([0xfe,base+lane as u8,align,8]);
                if i64_value { body.push(0xa7); }
                body.extend([0x41,expected, 0x47, 0x04,0x40, 0x00,0x0b]); // trap on mismatch
            }
            body.extend([0x41,1]);
            bodies.push(body);
        }
        bodies.extend([
            vec![addr,0, 0x41,1, 0x42,0, 0xfe,1,2,0], // mismatch
            vec![addr,0, 0x42,0, 0x42,0, 0xfe,2,3,0], // timed out
            vec![addr,1, 0xfe,0x10,2,0], // unaligned
            vec![addr,0x7f, 0xfe,0x10,2,1], // overflowing address
            vec![addr,0, 0x41,9, 0x36,2,0, addr,0, 0xfe,0x10,2,0], // ordinary store
            vec![addr,0, 0x28,2,0], // ordinary load
        ]);
        let bytes = binary(&[5,4,1,if wide { 7 } else { 3 },1,2], &bodies);
        let mut store = WasmStore::default();
        store.set_jit_backend(backend.clone());
        instantiate(&mut store, Arc::new(compile(&bytes, WasmLimits::default()).unwrap()), &[]);
        for i in 0..7 { assert_eq!(call(&mut store, i), Ok(1), "atomic lane {i}"); }
        assert_eq!(call(&mut store, 7), Ok(1));
        assert_eq!(call(&mut store, 8), Ok(2));
        for i in [9,10] { assert_eq!(call(&mut store, i), Err(WasmError::Trap(TrapKind::MemoryOutOfBounds))); }
        assert_eq!(call(&mut store, 11), Ok(9));
        assert_eq!(call(&mut store, 12), Ok(9));
    }
}
