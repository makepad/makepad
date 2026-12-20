#![forbid(unsafe_code)]
use makepad_web_wasm::*;
use std::sync::Arc;

fn uleb(mut n:usize) -> Vec<u8> {
    let mut out=vec![];
    while n>=128 { out.push(n as u8 | 128); n >>= 7; }
    out.push(n as u8); out
}
fn section(module:&mut Vec<u8>, id:u8, payload:&[u8]) {
    module.push(id); module.extend(uleb(payload.len())); module.extend(payload);
}
fn module(types:&[u8], funcs:&[u8], sections:&[(u8,&[u8])], bodies:&[Vec<u8>]) -> Vec<u8> {
    module_with_locals(types, funcs, sections, bodies, &[])
}
fn module_with_locals(types:&[u8], funcs:&[u8], sections:&[(u8,&[u8])], bodies:&[Vec<u8>], locals:&[&[u8]]) -> Vec<u8> {
    let mut m=b"\0asm\x01\0\0\0".to_vec();
    section(&mut m,1,types); section(&mut m,3,funcs);
    for &(id,data) in sections { section(&mut m,id,data); }
    let mut code=uleb(bodies.len());
    for (i, bytes) in bodies.iter().enumerate() {
        let decls = locals.get(i).copied().unwrap_or(&[0]);
        code.extend(uleb(bytes.len()+decls.len()+1)); code.extend(decls); code.extend(bytes); code.push(0x0b);
    }
    section(&mut m,10,&code); m
}
fn load(bytes:&[u8]) -> WasmStore {
    let m=compile(bytes,WasmLimits::default()).unwrap(); let mut s=WasmStore::default();
    s.instantiate(Arc::new(m),&[]).unwrap(); s
}
fn invoke(s:&mut WasmStore, i:usize, args:&[Val], budget:u64) -> Result<Vec<Val>,WasmError> {
    let mut call=Invocation::new(s,s.instances[0].funcs[i],args)?;
    let mut fuel=budget;
    match call.run(s,&mut fuel, |_|true)? { Step::Done(v)=>Ok(v), _=>panic!("unexpected import") }
}
const I:u8=0x7f;
use Val::I32;

#[test]
fn gc_reuses_only_swept_ids_and_rolls_back_recycled_and_fresh_slots() {
    let bytes = wast::wat_to_wasm(r#"(module
        (type $s (struct (field i32)))
        (func (param i32) (result (ref $s)) local.get 0 struct.new $s)
        (func (param (ref $s)) (result i32) local.get 0 struct.get $s 0))"#).unwrap();
    let mut store = load(&bytes);
    let live = invoke(&mut store, 0, &[I32(42)], 100).unwrap();
    let size = store.gc_stats().bytes;
    let dead = invoke(&mut store, 0, &[I32(17)], 100).unwrap();
    store.collect_garbage(&live);
    let bytes = wast::wat_to_wasm(r#"(module
        (type $s (struct (field i32)))
        (global (ref $s) (struct.new $s (i32.const 1)))
        (global (ref $s) (struct.new $s (i32.const 2)))
        (global (ref $s) (struct.new $s (i32.const 3))))"#).unwrap();
    store.limits.max_gc_bytes = size * 3;
    let module = compile(&bytes, store.limits).unwrap();
    assert_eq!(store.instantiate(Arc::new(module), &[]), Err(WasmError::Trap(TrapKind::BudgetExceeded)));
    assert_eq!((store.gc_stats().live, store.gc_stats().bytes), (1, size));
    for n in 0..100 {
        let recycled = invoke(&mut store, 0, &[I32(n)], 100).unwrap();
        assert_eq!(recycled, dead);
        assert_eq!(invoke(&mut store, 1, &recycled, 100).unwrap(), [I32(n)]);
        assert_eq!(invoke(&mut store, 1, &live, 100).unwrap(), [I32(42)]);
        store.collect_garbage(&live);
    }
    assert_eq!(store.gc_stats().collected, 101);
}

#[test]
fn host_exceptions_validate_payload_types_and_keep_the_uncaught_graph_alive() {
    let bytes = wast::wat_to_wasm(r#"(module
        (type $record (struct (field i32)))
        (tag $event (export "event") (param (ref $record)))
        (func (export "raise") i32.const 77 struct.new $record throw $event)
        (func (export "read") (param (ref $record)) (result i32) local.get 0 struct.get $record 0))"#).unwrap();
    let mut store = load(&bytes);
    let tag = store.instances[0].export_tag("event").unwrap();
    for bad in [Val::ExternRef(None), Val::ExternRef(Some(1)), I32(7)] {
        assert_eq!(store.new_exception(tag.clone(), vec![bad]), Err(WasmError::Trap(TrapKind::HostException)));
    }
    let mut call = Invocation::new(&store, store.instances[0].funcs[0], &[]).unwrap();
    assert!(matches!(call.run(&mut store, &mut 100, |_| true), Err(WasmError::Trap(TrapKind::UncaughtException))));
    let mut roots = vec![];
    call.visit_references(|v| roots.push(v));
    store.collect_garbage(&roots);
    let (actual, values) = store.exception(call.uncaught().unwrap()).unwrap();
    assert!(Arc::ptr_eq(actual, &tag));
    let payload = values.to_vec();
    assert_eq!(invoke(&mut store, 1, &payload, 100).unwrap(), [I32(77)]);
    store.collect_garbage(&[]);
    assert_eq!(store.gc_stats().live, 0);
}

#[test]
fn wasm_core_arithmetic_control_memory_and_multivalue() {
    let types=[3,0x60,1,I,1,I,0x60,2,I,I,2,I,I,0x60,0,1,I];
    let funcs=[8,0,0,1,0,0,0,0,2];
    let fib=vec![0x20,0,0x41,2,0x49,4,I,0x20,0,5,0x20,0,0x41,1,0x6b,0x10,0,
        0x20,0,0x41,2,0x6b,0x10,0,0x6a,11];
    let switch=vec![2,0x40,2,0x40,2,0x40,0x20,0,14,2,0,1,2,11,0x41,10,15,11,0x41,20,15,11,0x41,30];
    let swap=vec![0x20,1,0x20,0,2,1,11];
    let indirect=vec![0x41,5,0x20,0,0x11,0,0];
    let mem=vec![0x20,0,0x41,42,0x36,2,0,0x20,0,0x28,2,0];
    let bytes=module(&types,&funcs,&[(4,&[1,0x70,0,2]),(5,&[1,1,1,2]),
        (9,&[1,0,0x41,0,11,2,0,2])],&[fib,switch,swap,indirect,mem,vec![0x20,0,0x40,0],
        vec![0x41,9,0x20,0,0x6d],vec![0x3f,0]]);
    let mut s=load(&bytes);
    assert_eq!(invoke(&mut s,0,&[I32(8)],2000).unwrap(),[I32(21)]);
    for (x,y) in [(0,10),(1,20),(9,30)] {assert_eq!(invoke(&mut s,1,&[I32(x)],50).unwrap(),[I32(y)]);}
    assert_eq!(invoke(&mut s,2,&[I32(7),I32(9)],50).unwrap(),[I32(9),I32(7)]);
    assert_eq!(invoke(&mut s,3,&[I32(0)],500).unwrap(),[I32(5)]);
    assert_eq!(invoke(&mut s,3,&[I32(1)],50),Err(WasmError::Trap(TrapKind::IndirectCallTypeMismatch)));
    assert_eq!(invoke(&mut s,4,&[I32(65533)],50),Err(WasmError::Trap(TrapKind::MemoryOutOfBounds)));
    assert_eq!(invoke(&mut s,4,&[I32(65532)],50).unwrap(),[I32(42)]);
    assert_eq!(invoke(&mut s,5,&[I32(1)],50).unwrap(),[I32(1)]);
    assert_eq!(invoke(&mut s,5,&[I32(1)],50).unwrap(),[I32(-1)]);
    assert_eq!(invoke(&mut s,7,&[],50).unwrap(),[I32(2)]);
    assert_eq!(invoke(&mut s,6,&[I32(0)],50),Err(WasmError::Trap(TrapKind::IntDivideByZero)));

    // Start the repository's compiled CoreMark module and stop at its first timer read.
    // This exercises a compiler-produced module without running a timed benchmark.
    let bytes = include_bytes!("../../../stitch/coremark/src/coremark-minimal.wasm");
    let coremark = Arc::new(compile(bytes, WasmLimits::default()).unwrap());
    let mut store = WasmStore::default();
    let clock = store.add_host_func(FuncType { params: vec![], results: vec![ValType::I64] }, 1);
    let id = store.instantiate(coremark, &[ExternVal::Func(clock)]).unwrap();
    let Some(ExternVal::Func(run)) = store.instances[id].export("run") else { panic!("missing CoreMark entry") };
    let mut call = Invocation::new(&store, run, &[]).unwrap();
    let mut fuel = 1_000_000;
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true).unwrap(), Step::Host { id: 1, .. }),
        "CoreMark reaches its clock import");
}

fn vector(body:&mut Vec<u8>, data:[u8;16]) { body.extend([0xfd,12]); body.extend(data); }
fn simd(body:&mut Vec<u8>, op:usize) { body.push(0xfd); body.extend(uleb(op)); }
#[test]
fn wasm_bulk_memory_sign_ext_trunc_sat_and_simd_v128() {
    let types=[5,0x60,3,I,I,I,0,0x60,1,I,1,I,0x60,1,0x7d,1,I,0x60,0,1,0x7b,0x60,0,1,I];
    let mut copy=vec![0x20,0,0x20,1,0x20,2]; let mut fill=copy.clone();
    copy.extend([0xfc,10,0,0]);fill.extend([0xfc,11,0]);
    let mut kernel=vec![];
    let floats=|xs:[f32;4]| -> [u8;16] {std::array::from_fn(|i| xs[i/4].to_le_bytes()[i%4])};
    vector(&mut kernel,floats([1.,2.,3.,4.]));vector(&mut kernel,floats([5.,6.,7.,8.]));
    simd(&mut kernel,0xe4);vector(&mut kernel,floats([1.,2.,3.,4.]));simd(&mut kernel,0xe6);
    let mut shuffled=vec![];vector(&mut shuffled,std::array::from_fn(|i|i as u8));
    vector(&mut shuffled,[1,99,2,3,4,5,6,7,8,9,10,11,12,13,14,15]);simd(&mut shuffled,14);
    vector(&mut shuffled,[2;16]);simd(&mut shuffled,0x9c);
    vector(&mut shuffled,[0xff;16]);vector(&mut shuffled,[0xff,0xff,0xff,0xff,0,0,0,0,0,0,0,0,0,0,0,0]);
    simd(&mut shuffled,0x52);
    let mut demote = vec![];
    let mut doubles = [0;16];
    doubles[..8].copy_from_slice(&0xfff8_1234_5678_9abcu64.to_le_bytes());
    doubles[8..].copy_from_slice(&(-2.5f64).to_le_bytes());
    vector(&mut demote, doubles);
    simd(&mut demote, 0x5e);
    let mut promote = vec![];
    vector(&mut promote, floats([f32::from_bits(0xffc01234), -2.5, 1., 2.]));
    simd(&mut promote, 0x5f);
    let bytes=module(&types,&[8,0,0,1,2,3,3,3,3],&[(5,&[1,0,1])],&[copy,fill,vec![0x20,0,0xc0],
        vec![0x20,0,0xfc,0],kernel,shuffled,demote,promote]);
    let mut s=load(&bytes); s.memories[0].bytes[..8].copy_from_slice(b"abcdefgh");
    invoke(&mut s,0,&[I32(2),I32(0),I32(6)],50).unwrap();
    assert_eq!(&s.memories[0].bytes[..8],b"ababcdef");
    invoke(&mut s,0,&[I32(0),I32(2),I32(6)],50).unwrap();
    assert_eq!(&s.memories[0].bytes[..8],b"abcdefef");
    invoke(&mut s,1,&[I32(2),I32(0x140),I32(3)],50).unwrap();
    assert_eq!(&s.memories[0].bytes[..8],b"ab@@@fef");
    assert_eq!(invoke(&mut s,2,&[I32(255)],50).unwrap(),[I32(-1)]);
    for (x,y) in [(f32::NAN,0),(f32::INFINITY,i32::MAX),(f32::NEG_INFINITY,i32::MIN)] {
        assert_eq!(invoke(&mut s,3,&[Val::F32(x)],50).unwrap(),[I32(y)]);
    }
    assert_eq!(invoke(&mut s,4,&[],50).unwrap(),[Val::V128(floats([6.,16.,30.,48.]))]);
    let mut expected=[255;16];expected[..4].copy_from_slice(&[2,0,0,0]);
    assert_eq!(invoke(&mut s,5,&[],50).unwrap(),[Val::V128(expected)]);
    assert_eq!(invoke(&mut s,6,&[],50).unwrap(), [Val::V128(floats([f32::NAN,-2.5,0.,0.]))]);
    doubles[..8].copy_from_slice(&f64::NAN.to_le_bytes());
    assert_eq!(invoke(&mut s,7,&[],50).unwrap(), [Val::V128(doubles)]);

    // Copy an externref across distinct tables, fill the old table, and grow the new one.
    let refs = [1, 0x60, 1, 0x6f, 3, 0x6f, I, I];
    let body = vec![
        0x41,0, 0x20,0, 0x26,0,                     // table[0][0] = argument
        0x41,1, 0x41,0, 0x41,1, 0xfc,14,1,0,        // table.copy 1 0
        0x41,0, 0xd0,0x6f, 0x41,1, 0xfc,17,0,       // table.fill 0 with null
        0x41,1, 0x25,1,                             // copied reference
        0x41,0, 0x25,0, 0xd1,                       // original entry is null
        0x20,0, 0x41,1, 0xfc,15,1,                  // old size
    ];
    let bytes = module(&refs, &[1,0], &[(4,&[2,0x6f,0,1,0x6f,1,2,3])], &[body]);
    let mut s = load(&bytes);
    let item = Val::ExternRef(Some(17));
    assert_eq!(invoke(&mut s,0,&[item],100).unwrap(), [item,I32(1),I32(2)]);
    assert_eq!(s.tables[1].elements, [Val::ExternRef(None),item,item]);

    // Passive data is readable once. An empty copy from a dropped segment still succeeds.
    let init = vec![0x41,2,0x41,0,0x20,0,0xfc,8,0,0,0xfc,9,0,0x41,2,0x2d,0,0];
    let mut bytes = module(&[1,0x60,1,I,1,I], &[1,0], &[(5,&[1,0,1]),(12,&[1])], &[init]);
    section(&mut bytes, 11, &[1,1,1,42]);
    let mut s = load(&bytes);
    assert_eq!(invoke(&mut s,0,&[I32(1)],50).unwrap(), [I32(42)]);
    assert_eq!(invoke(&mut s,0,&[I32(0)],50).unwrap(), [I32(42)]);
    assert_eq!(invoke(&mut s,0,&[I32(1)],50), Err(WasmError::Trap(TrapKind::MemoryOutOfBounds)));
}
#[test]
fn wasm_validator_rejects_malformed_and_fuel_stops_loop() {
    let make=|body|module(&[1,0x60,0,0],&[1,0],&[],&[body]);
    for body in [vec![0x41,0,0x42,1,0x6a,0x1a],vec![2,I,12,0,11,0x1a],vec![0x41,0xff,0xff,0xff,0xff,0x10,0x1a]] {
        assert!(matches!(compile(&make(body),WasmLimits::default()),Err(WasmError::CompileError(_))));
    }
    let mut truncated=b"\0asm\x01\0\0\0".to_vec();truncated.extend([1,0x80]);
    assert!(matches!(compile(&truncated,WasmLimits::default()),Err(WasmError::CompileError(_))));
    let mut s=load(&make(vec![3,0x40,12,0,11]));
    assert_eq!(invoke(&mut s,0,&[],20),Err(WasmError::Trap(TrapKind::BudgetExceeded)));
    let mut s=load(&make(vec![0x10,0]));
    let fuel = 3 * s.limits.max_call_depth as u64;
    assert_eq!(invoke(&mut s,0,&[],fuel),Err(WasmError::Trap(TrapKind::CallStackExhausted)));
}

#[test]
fn memory64_limits_and_growth_do_not_narrow_to_u32() {
    let limits = WasmLimits::default();
    assert_eq!(limits.max_memory_pages, 65_536u64);
    let narrow = wast::wat_to_wasm("(module (memory 65536 65536))").unwrap();
    assert_eq!(compile(&narrow, limits).unwrap().memory_types()[0].min, 65_536);
    let invalid = wast::wat_to_wasm("(module (memory 0 65537))").unwrap();
    assert_eq!(compile_fault(&compile(&invalid, limits).unwrap_err()), Some(CompileFault::Invalid));

    let wide = wast::wat_to_wasm("(module (memory i64 1 0x1_0000_0000_0000)
        (func (param i64) (result i64) local.get 0 memory.grow))").unwrap();
    let mut store = load(&wide);
    let addr = store.instances[0].memories[0];
    assert_eq!(store.memories[addr].limits, AddressLimits { addr: ValType::I64, min: 1, max: Some(1 << 48) });
    store.limits.max_memory_pages = 1 << 48;
    let mut call = Invocation::new(&store, store.instances[0].funcs[0], &[Val::I64(1 << 32)]).unwrap();
    let mut attempted = None;
    let step = call.run(&mut store, &mut 100, |extra| { attempted = Some(extra); false }).unwrap();
    assert!(matches!(step, Step::Done(values) if values == [Val::I64(-1)]));
    assert_eq!(attempted, usize::try_from(1u64 << 48).ok(), "host sees the full growth or a host-size overflow");
    // At 2^47 pages the byte count exceeds isize::MAX even on a 64-bit host.
    // Vec::try_reserve_exact rejects the request without touching physical pages.
    let huge = AddressLimits { addr: ValType::I64, min: 1 << 47, max: None };
    assert!(matches!(store.new_memory(huge), Err(WasmError::LinkError(_))));
    assert_eq!(store.grow_memory(addr, (1u64 << 47) - 1, |_| true), None);
    assert_eq!(store.grow_memory(addr, u64::MAX, |_| panic!("overflow reached allocator")), None);
    assert_eq!(store.memories[addr].bytes.len(), PAGE_SIZE);
    assert_eq!(store.native_memory_bytes(), PAGE_SIZE);
}

#[test]
fn table_budget_covers_growth_rollback_and_release() {
    let bytes = wast::wat_to_wasm("(module (table 100001 funcref) (memory 1)
        (func (result i32) ref.null func i32.const 5 table.grow))").unwrap();
    let module = Arc::new(compile(&bytes, WasmLimits::default()).unwrap());
    let size = std::mem::size_of::<Val>();
    assert_eq!(module.initial_table_bytes(), 100_001 * size);
    let mut store = WasmStore::default();
    store.limits.max_memory_pages = 0;
    assert!(store.instantiate(module.clone(), &[]).is_err());
    assert_eq!(store.table_bytes(), 0, "rolled back");
    store.limits.max_memory_pages = 1;
    let id = store.instantiate(module, &[]).unwrap();
    let table = store.instances[id].tables[0];
    let mut call = Invocation::new(&store, store.instances[id].funcs[0], &[]).unwrap();
    let step = call.run(&mut store, &mut 100, |extra| { assert_eq!(extra, 5 * size); false }).unwrap();
    assert!(matches!(step, Step::Done(values) if values == [Val::I32(-1)]));
    assert_eq!(store.table_bytes(), 100_001 * size);
    assert_eq!(store.grow_table(table, 5, Val::FuncRef(None)), Some(100_001));
    assert_eq!(store.table_bytes(), 100_006 * size);
    store.release_instance(id);
    store.release_external(ExternVal::Table(table));
    assert_eq!(store.table_bytes(), 0);
}

#[test]
fn wasm_flat_stack_recursion_and_multi_value_returns() {
    // recurse(n) leaves n live in its caller while the callee returns (i32,i64).
    let types = [2,0x60,1,I,2,I,0x7e, 0x60,0,2,I,0x7e];
    let body = vec![
        0x20,0, 0x45, 4,1, 0x41,0, 0x42,37, 5,
        0x20,0, 0x20,0, 0x41,1, 0x6b, 0x10,0, 0x1a, 0x6a, 0x42,37, 11,
    ];
    let mut store = load(&module(&types, &[1,0], &[], &[body]));
    store.limits.max_call_depth = 8;
    assert_eq!(invoke(&mut store, 0, &[I32(7)], 500).unwrap(), [I32(28), Val::I64(37)]);
    store.limits.max_call_depth = 7;
    assert_eq!(invoke(&mut store, 0, &[I32(7)], 500), Err(WasmError::Trap(TrapKind::CallStackExhausted)));
    // One parameter plus two result operands at the leaf.
    store.limits.max_value_stack = 3;
    assert_eq!(invoke(&mut store, 0, &[I32(0)], 50).unwrap(), [I32(0), Val::I64(37)]);
    store.limits.max_value_stack = 2;
    assert_eq!(invoke(&mut store, 0, &[I32(0)], 50), Err(WasmError::Trap(TrapKind::CallStackExhausted)));
}

#[test]
fn wasm_v128_locals_and_branch_unwind_preserve_wide_stack() {
    let v = 0x7b;
    let types = [2,0x60,2,v,v,2,v,v, 0x60,0,2,v,v];
    let mut bodies = Vec::new();
    for branch in [vec![12,0], vec![0x41,1,13,0], vec![0x41,9,14,1,0,0]] {
        // A live caller vector precedes a callee's two vector parameters. The
        // callee swaps its locals and skips an unrelated vector under the results.
        let mut caller = vec![2,1, 0x20,0, 0x20,0, 0x20,1, 0x10,3];
        caller.extend(branch);
        caller.extend([0,11]); // br_if fallthrough is unreachable
        bodies.push(caller);
    }
    // Merge the zero-initialized declared local into a, then swap through that local.
    bodies.push(vec![0x20,0, 0x20,2, 0xfd,0x50, 0x21,2, 0x20,1, 0x21,0,
        0x20,2, 0x22,1, 0x1a, 0x20,0, 0x20,1]);
    let mut store = load(&module_with_locals(&types, &[4,0,0,0,0], &[], &bodies,
        &[&[0], &[0], &[0], &[1,1,v]]));
    let a = Val::V128([0xaa;16]);
    let b = Val::V128(std::array::from_fn(|i| i as u8));
    for func in 0..3 {
        assert_eq!(invoke(&mut store, func, &[a,b], 100).unwrap(), [b,a]);
    }
}

#[test]
fn wasm_visit_references_finds_funcref_and_externref_in_locals_and_operands() {
    let types = [2, 0x60,0,0, 0x60,4,0x70,0x6f,0x70,0x6f,2,0x70,0x6f];
    let mut bytes = b"\0asm\x01\0\0\0".to_vec();
    section(&mut bytes, 1, &types);
    section(&mut bytes, 2, &[1,1,b'm',1,b'h',0,0]);
    section(&mut bytes, 3, &[2,1,0]);
    // The last two references survive only on the operand stack of a suspended caller.
    let caller = [0, 0x20,2, 0x20,3, 0xd0,0x70, 0x21,2, 0xd0,0x6f, 0x21,3, 0x10,2, 11];
    let mut code = vec![2,caller.len() as u8];
    code.extend(caller);
    code.extend([4,0,0x10,0,11]);
    section(&mut bytes, 10, &code);
    let mut store = WasmStore::default();
    let host = store.add_host_func(FuncType::default(), 7);
    let module = compile(&bytes, WasmLimits::default()).unwrap();
    let id = store.instantiate(Arc::new(module), &[ExternVal::Func(host)]).unwrap();
    let addr = store.instances[id].funcs[1];
    let args = [Val::FuncRef(Some(host)),Val::ExternRef(Some(41)),Val::FuncRef(Some(addr)),Val::ExternRef(Some(42))];
    let mut call = Invocation::new(&store, addr, &args).unwrap();
    let mut fuel = 50;
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true).unwrap(), Step::Host { id: 7, .. }));
    assert_eq!(fuel, 39, "fuel handed back at the host call");
    assert_eq!(call.frame_owners().count(), 2);
    let mut refs = vec![];
    call.visit_references(|v| refs.push(v));
    assert_eq!(refs, args);
    call.resume(&[]).unwrap();
    let Step::Done(results) = call.run(&mut store, &mut fuel, |_| true).unwrap() else { panic!("second host call") };
    assert_eq!(results, args[2..]);
    assert_eq!(fuel, 37, "both suspended frames returned");
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true).unwrap(), Step::Done(v) if v.is_empty()));
    assert_eq!(fuel, 37, "reading completion again consumes no fuel");
}

#[test]
fn wasm_fuel_budget_traps_deterministically_in_tight_loop() {
    let globals = [1,I,1,0x41,0,11];
    let increment = [0x23,0, 0x41,1, 0x6a, 0x24,0];
    let mut looping = vec![3,0x40];
    looping.extend(increment);
    looping.extend([12,0,11]);
    let mut store = load(&module(&[1,0x60,0,0], &[3,0,0,0], &[(6,&globals)],
        &[looping, increment.repeat(70), vec![0x41,5,0x1a,0]]));
    let mut fuel = 10;
    let mut call = Invocation::new(&store, store.instances[0].funcs[2], &[]).unwrap();
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Err(WasmError::Trap(TrapKind::Unreachable))));
    assert_eq!(fuel, 6, "bill the trapping instruction and its predecessors");
    for (func, budget, updates) in [(0,0,0), (0,1,0), (0,269,53), (0,270,54), (1,261,65)] {
        for _ in 0..2 {
            store.globals[0].value = I32(0);
            let mut fuel = budget;
            let mut call = Invocation::new(&store, store.instances[0].funcs[func], &[]).unwrap();
            assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Err(WasmError::Trap(TrapKind::BudgetExceeded))));
            assert_eq!(fuel, 0);
            assert_eq!(store.globals[0].value, I32(updates), "side effects at fuel {budget}");
        }
    }
}

#[test]
fn wasm_fuel_follows_taken_branches_and_traps() {
    let mut store = load(&wast::wat_to_wasm(r#"(module
        (func (param i32 i32) (result i32)
            i32.const 1 local.set 0 local.get 1 local.get 0 br_if 0 unreachable)
    )"#).unwrap());
    // Entry, five instructions, and the implicit return. The branch skips the trap.
    let args = [I32(0), I32(42)];
    assert_eq!(invoke(&mut store, 0, &args, 6), Err(TrapKind::BudgetExceeded.into()));
    assert_eq!(invoke(&mut store, 0, &args, 7).unwrap(), [I32(42)]);

    // Two locals and only one operand fit. Entering the second get traps.
    store.limits.max_value_stack = 3;
    let mut call = Invocation::new(&store, store.instances[0].funcs[0], &args).unwrap();
    let mut fuel = 8;
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Err(WasmError::Trap(TrapKind::CallStackExhausted))));
    assert_eq!(fuel, 3);
}

#[test]
fn passive_data_drop_is_local_to_one_instance() {
    let bytes = wast::wat_to_wasm(r#"(module (memory 1) (data $d "x")
        (func (result i32) (memory.init $d (i32.const 0) (i32.const 0) (i32.const 1))
            (i32.load8_u (i32.const 0)))
        (func (data.drop $d)))"#).unwrap();
    let mut store = load(&bytes);
    let module = store.instances[0].module.clone();
    let second = store.instantiate(module, &[]).unwrap();
    assert_eq!(invoke(&mut store, 0, &[], 100).unwrap(), [I32(120)]);
    for _ in 0..2 { invoke(&mut store, 1, &[], 100).unwrap(); }
    assert_eq!(invoke(&mut store, 0, &[], 100), Err(TrapKind::MemoryOutOfBounds.into()));
    let mut call = Invocation::new(&store, store.instances[second].funcs[0], &[]).unwrap();
    assert!(matches!(call.run(&mut store, &mut 100, |_| true), Ok(Step::Done(values)) if values == [I32(120)]));
}

#[test]
fn wasm_bulk_bounds_trap_before_fuel_is_charged() {
    let bytes = wast::wat_to_wasm(r#"(module (memory 1) (table 4 funcref) (data $d "abcd") (elem $e func $f $f) (func $f)
      (func (param i32 i32) (memory.fill (local.get 0) (i32.const 7) (local.get 1)))
      (func (param i32 i32) (memory.copy (local.get 0) (i32.const 0) (local.get 1)))
      (func (param i32 i32) (memory.init $d (local.get 0) (i32.const 0) (local.get 1)))
      (func (param i32 i32) (table.fill (local.get 0) (ref.null func) (local.get 1)))
      (func (param i32 i32) (table.copy (local.get 0) (i32.const 0) (local.get 1)))
      (func (param i32 i32) (table.init $e (local.get 0) (i32.const 0) (local.get 1))))"#).unwrap();
    let mut s = load(&bytes);
    let (memory, table) = (WasmError::Trap(TrapKind::MemoryOutOfBounds), WasmError::Trap(TrapKind::TableOutOfBounds));
    for (func, len, trap) in [(1, 65536, &memory), (2, 65536, &memory), (3, 65536, &memory), (4, 4, &table), (5, 4, &table), (6, 4, &table)] {
        // A u32::MAX count would cost far more than the budget; the bounds check must come first.
        assert_eq!(invoke(&mut s, func, &[I32(0), I32(-1)], 100).as_ref(), Err(trap), "func {func}: count u32::MAX");
        assert_eq!(invoke(&mut s, func, &[I32(len + 1), I32(0)], 100).as_ref(), Err(trap), "func {func}: empty past the end");
        assert_eq!(invoke(&mut s, func, &[I32(len), I32(0)], 100), Ok(vec![]), "func {func}: empty at the end");
    }
    // In bounds, the operation is still metered: 64 KiB costs 1024 units.
    assert_eq!(invoke(&mut s, 1, &[I32(0), I32(65536)], 100), Err(WasmError::Trap(TrapKind::BudgetExceeded)));
    assert_eq!(invoke(&mut s, 1, &[I32(0), I32(65536)], 2000), Ok(vec![]));
}
