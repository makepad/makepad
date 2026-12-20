use makepad_web_wasm::{compile, wast::wat_to_wasm, ExternVal, Invocation, Step, Val, WasmStore};
use std::sync::Arc;

#[test]
fn suspended_host_call_retains_frames_and_continues_after_call() {
    let bytes = wat_to_wasm(r#"(module
        (import "m" "host" (func $host (result i32)))
        (func (param externref) (result i32) (local i32)
            local.get 0 call $host i32.const 5 i32.add local.set 1 drop local.get 1)
    )"#).unwrap();
    let mut store = WasmStore::default();
    let module = Arc::new(compile(&bytes, store.limits).unwrap());
    let host = store.add_host_func(module.func_type(0).unwrap().clone(), 9);
    let id = store.instantiate(module, &[ExternVal::Func(host)]).unwrap();
    let func = store.instances[id].funcs[1];
    let start = || Invocation::new(&store, func, &[Val::ExternRef(Some(3))]).unwrap();
    assert!(start().suspend().is_err());
    let mut call = start();
    let mut fuel = 100;
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Ok(Step::Host { id: 9, .. })));
    let suspended = call.suspend().unwrap();
    let mut refs = vec![];
    suspended.invocation().visit_references(|v| refs.push(v));
    assert!(refs.contains(&Val::ExternRef(Some(3))));
    assert_eq!(suspended.invocation().frame_owners().collect::<Vec<_>>(), vec![id]);
    let mut call = suspended.resume(&[Val::I32(37)]).unwrap();
    assert!(matches!(call.run(&mut store, &mut fuel, |_| true), Ok(Step::Done(v)) if v == [Val::I32(42)]));
    assert!(call.suspend().is_err());
}
