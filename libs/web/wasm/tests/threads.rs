#[path = "support/threads.rs"]
mod threads;
use makepad_web_wasm::{compile, wast::wat_to_wasm, ExternVal, Limits, WasmLimits, WasmStore, PAGE_SIZE};
use std::sync::Arc;
use threads::{binary, call};

#[test]
fn shared_memory_atomic_stress() { threads::atomic_stress(None); }

#[test]
fn atomic_widths_and_operations() { threads::atomic_operations(None); }

#[test]
fn reject_invalid_atomic_encodings_and_mismatched_imports() {
    let limits = WasmLimits::default();
    for body in [
        vec![0x41,0, 0xfe,0x10,1,0], // alignment must be natural
        vec![0x41,0, 0xfe,0x10,3,0],
        vec![0xfe,3,1, 0x41,0],
        vec![0xfe,4, 0x41,0],
        vec![0x41,0, 0xfe,0x10,0x42,1,0], // invalid index
        vec![0xd2,0xff,0xff,0xff,0xff,0x0f,0x1a,0x41,0], // invalid ref.func
    ] {
        assert!(compile(&binary(&[5,4,1,3,1,1], &[body]), limits).is_err());
    }
    assert!(compile(&binary(&[5,3,1,2,1], &[]), limits).is_err());
    let mut store = WasmStore::default();
    let only_fence = binary(&[], &[vec![0xfe,3,0,0x41,1]]);
    store.instantiate(Arc::new(compile(&only_fence, limits).unwrap()), &[]).unwrap();
    assert_eq!(call(&mut store, 0), Ok(1));
    let decl = Limits { min: 1, max: Some(2) };
    for (flags, addr) in [(3,store.new_memory(decl).unwrap()), (1,store.new_shared_memory(decl).unwrap())] {
        let module = binary(&[2,9,1,1,b'm',1,b'b',2,flags,1,2], &[]);
        assert!(store.instantiate(Arc::new(compile(&module, limits).unwrap()), &[ExternVal::Memory(addr)]).is_err());
    }
}

#[test]
fn shared_growth_simd_initialization_and_overlapping_copy() {
    let bytes = wat_to_wasm(r#"(module (memory 1 2 shared)
        (data (i32.const 0) "abc")
        (func (result i32)
            i32.const 8 i32.const 0 v128.load v128.store
            i32.const 0 i32.const 17 i32.const 8500 memory.fill
            i32.const 4096 i32.const 31 i32.store8
            i32.const 1 i32.const 0 i32.const 8499 memory.copy
            i32.const 4097 i32.load8_u)
        (func (result i32) memory.size)
        (func (result i32) i32.const 0 i32.load8_u))"#).unwrap();
    let mut store = WasmStore::default();
    store.instantiate(Arc::new(compile(&bytes, store.limits).unwrap()), &[]).unwrap();
    assert_eq!(call(&mut store, 2), Ok(i32::from(b'a')));
    assert_eq!(call(&mut store, 0), Ok(31));
    let mut other = WasmStore::default();
    let shared = other.import_shared_memory(&store.memories[0]).unwrap();
    let alias = other.import_shared_memory(&store.memories[0]).unwrap();
    assert_eq!(other.native_memory_bytes(), PAGE_SIZE);
    assert_eq!(other.grow_memory(shared, 1, |_| true), Some(1));
    assert_eq!(other.memory_usage().native_reserved_bytes, 2 * PAGE_SIZE);
    other.release_external(ExternVal::Memory(shared));
    assert_eq!(other.native_memory_bytes(), 2 * PAGE_SIZE);
    other.release_external(ExternVal::Memory(alias));
    assert_eq!(other.native_memory_bytes(), 0);
    assert_eq!(call(&mut store, 1), Ok(2));
    assert_eq!(store.native_memory_bytes(), 2 * PAGE_SIZE);
    assert_eq!(store.grow_memory(0, 1, |_| true), None);
    assert!(store.expose_memory(0).is_none());
}
