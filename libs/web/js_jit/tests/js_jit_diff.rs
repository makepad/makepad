#![forbid(unsafe_code)]
use makepad_js::conformance::{run_builtin_corpus, Test262Outcome, Test262RunConfig};
use makepad_js::jit::{FuncId, JsJitBackend, JsJitFunc};
use makepad_js::reg_bytecode::Opcode;
use makepad_js::{JsBudget, JsContext, JsException, JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::sync::{atomic::AtomicBool, Arc};

fn run_number(rt: &mut JsRuntime, source: &str) -> f64 {
    match rt.eval(source, "diff.js") {
        Ok(v) => v.as_number().expect("numeric result"),
        Err(e) => panic!("{}", rt.describe_exception(&e)),
    }
}

fn compare(source: &str, expected: f64) {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    let reference = run_number(&mut rt, source);
    assert_eq!(reference.to_bits(), expected.to_bits(), "reference checksum");
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(run_number(&mut rt, source).to_bits(), reference.to_bits());
    assert!(jit.stats().compiled_funcs > 0 && jit.stats().jit_calls > 0, "{:?}", jit.stats());
}

#[test]
fn shared_prototype_data_respects_the_receiver_kind() {
    compare(r#"
        function len(o) { return o.length; }
        function negativeZero(o) { return o["-0"]; }
        function method(o) { return o.read(); }
        let p = { length: 37, "-0": 41, read() { return 53; } };
        let a = [1, 2, 3], t = new Uint8Array(2);
        Object.setPrototypeOf(t, p);
        Object.setPrototypeOf(a, p);
        let count = 0;
        for (let i = 0; i < 80; i++) {
            if (len(t) === 37 && len(a) === 3 && negativeZero(a) === 41 &&
                negativeZero(t) === undefined && method(t) === 53 && method(a) === 53) count++;
        }
        count;
    "#, 80.0);
}

#[test]
fn instanceof_observes_replacement_hooks_and_prototype_ticks() {
    compare(r#"
        function C() {}
        function test(x) { return x instanceof C ? 1 : 0 }
        let x = new C(), n = 0;
        for (let i=0; i<40; ++i) n += test(x) + test(7);
        n += test(Object.create(x));
        C.prototype = {};
        n += test(x) * 100 + test(new C());
        C.prototype = 0;
        try { test(x) } catch (e) { if (e instanceof TypeError) ++n }
        C.prototype = {};
        Object.defineProperty(C, Symbol.hasInstance, { value: x => x === 7 });
        n += test(7) + test(x) * 100;
        function D() {}
        let proxy = new Proxy({}, {getPrototypeOf() { ++n; return D.prototype }});
        function matches(x) { return x instanceof D }
        if (matches(proxy)) ++n;
        if (matches(Object.create(proxy))) ++n;
        if (matches(new D())) ++n;
        D.prototype = new Proxy({}, {getPrototypeOf() { throw 1 }});
        if (matches(Object.create(D.prototype))) ++n;
        n;
    "#, 50.0);
    let steps = |enabled| {
        let mut rt = JsRuntime::new();
        if enabled { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        rt.eval("var other=new Proxy({},{}); function C() {} var x=Object.create(new C()), done=0; function test(){while(x instanceof C) ++done}", "init.js").unwrap();
        let test = rt.get_global("test").as_obj().unwrap();
        rt.set_budget(JsBudget { ops_remaining: 8203, ..rt.budget() });
        assert_eq!(rt.call_function(test, JsValue::UNDEFINED, &[], None), Err(JsException::BudgetExceeded));
        rt.get_global("done").as_int().unwrap()
    };
    let expected = steps(false);
    // True lazy pre-parsing compiles `test` on first call inside the budget (1 fuel).
    assert_eq!(expected, 2733);
    assert_eq!(steps(true), expected);
}

#[test]
fn code_pool_wx_and_epoch_reclamation() {
    use relax_backend::exec::SLAB_SIZE;

    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    let callback = rt.register_native_fn("reclaim", 0, |cx, _, _| {
        assert_eq!(cx.vm.jit_activation_depth(), 1);
        assert_eq!(cx.vm.heap.jit_mapped_bytes(), SLAB_SIZE);
        cx.collect_garbage();
        assert_eq!(cx.vm.jit_dispatch().iter().filter(|e| !e.fast_entry.is_null()).count(), 1);
        // Detach the last entry while its return address is on the stack.
        cx.vm.set_jit_backend(None);
        cx.collect_garbage();
        assert_eq!(cx.vm.jit_activation_depth(), 1);
        assert!(cx.vm.jit_dispatch().is_empty());
        assert_eq!(cx.vm.heap.jit_mapped_bytes(), SLAB_SIZE);

        // A second pool loses its only function to GC while this native
        // frame is still running. Neither slab may leave the epoch yet.
        let nested = Arc::new(RelaxJsJit::with_threshold(1));
        cx.vm.set_jit_backend(Some(nested.clone()));
        let global = cx.vm.global;
        let receiver = JsValue::from_obj(global);
        let key = cx.vm.atoms.lookup("temporary").unwrap();
        let temporary = cx.get_prop(global, key, receiver)?;
        assert_eq!(cx.call(temporary, JsValue::UNDEFINED, &[])?.as_int(), Some(7));
        assert_eq!(nested.stats().jit_calls, 1);
        assert!(cx.set_prop(global, key, JsValue::UNDEFINED, receiver)?);
        cx.collect_garbage();
        assert_eq!(cx.vm.jit_activation_depth(), 1);
        assert!(!cx.vm.heap.is_live_obj(temporary.as_obj().unwrap()));
        assert!(cx.vm.jit_dispatch().is_empty());
        assert_eq!(nested.stats().mapped_bytes, SLAB_SIZE as u64);
        assert_eq!(cx.vm.heap.jit_mapped_bytes(), 2 * SLAB_SIZE);
        Ok(JsValue::from_i32(41))
    });
    rt.set_global("reclaim", JsValue::from_obj(callback));
    let mut source = String::new();
    for i in 0..199 {
        source.push_str(&format!("function f{i}() {{return {i};}}
"));
    }
    source.push_str("function temporary() {return 7;} function drive() {return reclaim()+1;}");
    rt.eval(&source, "slabs.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    for i in 0..199 {
        let name = format!("f{i}");
        let func = rt.get_global(&name).as_obj().unwrap();
        assert_eq!(rt.call_function(func, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(i));
        rt.set_global(&name, JsValue::UNDEFINED);
    }
    let drive = rt.get_global("drive").as_obj().unwrap();
    assert_eq!(rt.call_function(drive, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(42));
    let stats = jit.stats();
    assert_eq!(stats.compiled_funcs, 200);
    assert_eq!(stats.code_mappings_created, 1);
    assert_eq!((stats.live_code_mappings, stats.mapped_bytes), (0, 0));
    rt.with_context(None, |cx| {
        assert_eq!(cx.vm.jit_activation_depth(), 0);
        assert_eq!(cx.vm.heap.jit_mapped_bytes(), 0);
        Ok(())
    }).unwrap();
}

#[test]
fn jit_resolve_obj_multi_page_gc_stress() {
    use makepad_js::jit::PAGE_SHIFT;
    use makepad_js::PropFlags;

    let mut rt = JsRuntime::new();
    rt.eval("function read(a,b) { return a.x * 17 + b.x; }", "pages.js").unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    let (a, b) = rt.with_context(None, |cx| {
        let key = cx.vm.atoms.intern("x");
        let a = cx.vm.new_object();
        assert_eq!(a.0 >> PAGE_SHIFT, 0);
        let b = loop {
            let id = cx.vm.new_object();
            if id.0 >> PAGE_SHIFT == 5 { break id; }
        };
        assert!(b.0 - a.0 > 16_384);
        cx.vm.define_value(a, key, JsValue::from_i32(19), PropFlags::DEFAULT);
        cx.vm.define_value(b, key, JsValue::from_i32(23), PropFlags::DEFAULT);
        let mark = cx.root_mark();
        let a = cx.root(JsValue::from_obj(a));
        let b = cx.root(JsValue::from_obj(b));
        let before = cx.vm.heap.stats().paged_bytes;
        cx.collect_garbage();
        let page = 1usize << PAGE_SHIFT;
        assert!(before - cx.vm.heap.stats().paged_bytes >= 4 * page * 64);
        assert!(cx.vm.jit_object_allocation_bits()[page / 64..5 * page / 64].iter().all(|&w| w == 0));
        cx.root_reset(mark);
        Ok((a, b))
    }).unwrap();
    rt.set_global("first", a);
    rt.set_global("last", b);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    rt.set_stress_gc(true);
    for _ in 0..8 {
        for (args, checksum) in [([a, b], 346), ([b, a], 410)] {
            let result = rt.call_function(read, JsValue::UNDEFINED, &args, None).unwrap();
            assert_eq!(result.as_int(), Some(checksum));
        }
        rt.collect_garbage(None);
    }
    assert_eq!(jit.stats().jit_calls, 16);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
}

#[test]
fn jit_disabled_allocates_zero_code_pages() {
    let mut rt = JsRuntime::new();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    assert!(rt.jit_backend().is_none());
    assert_eq!(rt.jit_table_bytes(), 0);
    let source = "function f(x) { return x + 1; } f(f(1))";
    assert_eq!(run_number(&mut rt, source), 3.0);
    rt.with_context(None, |cx| {
        assert!(cx.vm.jit_mono_ics(makepad_js::jit::FuncId(0)).is_empty());
        Ok(())
    })
    .unwrap();
    assert_eq!(rt.jit_table_bytes(), 0);
    assert_eq!(jit.stats().code_mappings_created, 0);
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(run_number(&mut rt, "f(2)"), 3.0);
    assert!(jit.stats().live_code_mappings > 0);
    let cloned = JsRuntime::from_template(&rt.capture_template().unwrap(), JsBudget::default());
    assert!(cloned.jit_backend().is_none());
    assert_eq!(cloned.jit_table_bytes(), 0);
    let created = jit.stats().code_mappings_created;
    rt.set_jit_backend(None);
    assert_eq!(rt.jit_table_bytes(), 0);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(run_number(&mut rt, "f(9)"), 10.0);
    assert_eq!(jit.stats().code_mappings_created, created);
    rt.set_jit_backend(Some(jit.clone()));
    run_number(&mut rt, "(function(x){return x*2})(4)");
    let before = jit.stats().live_code_mappings;
    rt.collect_garbage(None);
    assert!(jit.stats().live_code_mappings < before, "sweeping dead functions must unmap their code");

    // Exercise a backend that hands dispatch a different frame at PC zero
    // after a native callback has disabled it. Inspect the tables in that callee.
    struct Transfer;
    impl makepad_js::jit::JsJitBackend for Transfer {
        fn hot_threshold(&self) -> u32 {
            1
        }
        fn compile_func_with_budget(
            &self,
            _: makepad_js::jit::FuncId,
            _: &makepad_js::bytecode::FunctionBytecode,
            _: usize,
        ) -> Option<Arc<dyn makepad_js::jit::JsJitFunc>> {
            Some(Arc::new(Transfer))
        }
    }
    impl makepad_js::jit::JsJitFunc for Transfer {
        fn call(&self, cx: &mut JsContext<'_>, fi: usize, _: u32) -> Result<Option<JsValue>, JsException> {
            while cx.vm.frames.len() == fi + 1 {
                cx.jit_step(cx.vm.frames[fi].pc)?;
            }
            assert_eq!(cx.vm.frames[fi + 1].pc, 0);
            assert!(cx.vm.jit_backend().is_none());
            Ok(None)
        }
    }
    let mut rt = JsRuntime::new();
    let disable = rt.register_native_fn("disable", 0, |cx, _, _| {
        let installed = cx.vm.jit_table_bytes();
        cx.vm.set_jit_backend(None);
        let active_only = cx.vm.jit_table_bytes();
        assert!(active_only > 0 && active_only < installed, "only the executing mapping table remains");
        Ok(JsValue::UNDEFINED)
    });
    let inspect = rt.register_native_fn("inspect", 0, |cx, _, _| {
        assert!(cx.vm.jit_backend().is_none());
        assert_eq!(cx.vm.jit_table_bytes(), 0, "dispatch grew a table after disable");
        Ok(JsValue::from_i32(41))
    });
    rt.set_global("disable", JsValue::from_obj(disable));
    rt.set_global("inspect", JsValue::from_obj(inspect));
    rt.eval("function f(){ return inspect(); } function drive(){ disable(); return f()+1; }", "off.js").unwrap();
    let drive = rt.get_global("drive").as_obj().unwrap();
    rt.set_jit_backend(Some(Arc::new(Transfer)));
    assert_eq!(rt.call_function(drive, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(42));
    assert_eq!(rt.jit_table_bytes(), 0);
}

#[test]
fn compound_update_rechecks_the_buffer_after_rhs_call() {
    compare(
        r#"
        function update(a, i) {
            let moved;
            function take() {
                moved = a.buffer.transfer();
                return 4;
            }
            a[i] = 7;
            a[i]++;
            const value = a[i] += take();
            return value === 12 && a[i] === undefined && new a.constructor(moved)[i] === 8;
        }
        +(update(new Int32Array(2), 1) && update(new Float64Array(2), 1))
    "#,
        1.0,
    );
}

#[test]
fn compound_index_preserves_coercion_and_access_order() {
    compare(
        r#"
        function add(o, i) { return o[i] += 3; }
        let a = [1], t = new Int32Array([5]), calls = 0;
        let key = { toString() { calls++; return "0"; } };
        let o = { "-1": 4, "2147483647": 7 };
        let log = "";
        let p = new Proxy(a, {
            get(b, k) { log += typeof k + k; return b[k]; },
            set(b, k, v) { log += typeof k + k; b[k] = v; return true; }
        });
        let result = add(a, 0) === 4 && add(t, 0) === 8 && t[0]++ === 8 && t[0] === 9
            && add(o, -1) === 7 && add(o, 2147483647) === 10
            && add(a, key) === 7 && add(p, 0) === 10 && a[0] === 10;
        let caught = 0;
        try { add(null, key); } catch (e) { caught += e instanceof TypeError; }
        try { add(undefined, 0); } catch (e) { caught += e instanceof TypeError; }
        +(result && log === "string0string0" && calls === 1 && caught === 2)
    "#,
        1.0,
    );
}

struct SharedBackend(Arc<dyn JsJitFunc>);
impl JsJitBackend for SharedBackend {
    fn hot_threshold(&self) -> u32 { 2 }
    fn cached_func(&self, _: FuncId, _: &makepad_js::bytecode::FunctionBytecode) -> Option<Arc<dyn JsJitFunc>> {
        Some(self.0.clone())
    }
    fn compile_func_with_budget(
        &self, _: FuncId, _: &makepad_js::bytecode::FunctionBytecode, _: usize,
    ) -> Option<Arc<dyn JsJitFunc>> {
        panic!("the shared mapping is already cached")
    }
}

#[test]
fn jit_budget_declines_compilation_and_reclaims_tables() {
    let mut rt = JsRuntime::new();
    // Emit enough guarded property reads to span mapping units. A budget
    // sufficient for the first page must still be rejected before mapping.
    let reads = "o.x;".repeat(if cfg!(windows) { 512 } else { 128 });
    let source = format!("var input={{x:41}}; function f(o){{'use strict';{reads}return o.x+1;}} f(input)");
    rt.eval(&source, "budget.js").unwrap();
    let f = rt.get_global("f").as_obj().unwrap();
    let input = rt.get_global("input");
    let call = |rt: &mut JsRuntime| rt.call_function(f, JsValue::UNDEFINED, &[input], None);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    rt.collect_garbage(None);
    let with_code = rt.heap_stats().allocated_bytes;
    let tables = rt.jit_table_bytes();
    assert!(tables > 0 && jit.stats().live_code_mappings == 1);

    // Keep the compiled function rooted. A safepoint must see its mapping
    // when the embedder lowers the limit beneath the post-collection size.
    let budget = rt.budget();
    rt.set_budget(JsBudget { max_heap_bytes: with_code - 1, ..budget });
    rt.with_context(None, |cx| {
        assert_eq!(cx.vm.tick(), Err(JsException::BudgetExceeded), "built-in loop counts resident code");
        assert_eq!(cx.vm.check_alloc(1), Err(JsException::BudgetExceeded), "built-in allocation counts resident code");
        Ok(())
    })
    .unwrap();
    assert_eq!(call(&mut rt), Err(JsException::BudgetExceeded));
    rt.set_jit_backend(None);
    let ordinary = rt.heap_stats().allocated_bytes;
    assert!(with_code >= ordinary + tables + 4096);

    // First exhaust the allowance on tables alone, then miss the measured
    // size of this exact function by one byte. Neither may create a mapping.
    let before = jit.stats();
    for max_heap_bytes in [ordinary + tables, with_code - 1] {
        rt.set_budget(JsBudget { max_heap_bytes, ..budget });
        rt.set_jit_backend(Some(jit.clone()));
        assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
        assert_eq!(jit.stats().jit_calls, before.jit_calls);
        assert_eq!(jit.stats().code_mappings_created, before.code_mappings_created);
        assert_eq!(jit.stats().live_code_mappings, 0);
        rt.set_jit_backend(None);
    }
    rt.set_budget(budget);
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));

    // Detaching the backend inside a callback while an active native frame is
    // still running must keep that mapping's byte charge until it returns.
    fn detach_cb(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> Result<JsValue, JsException> {
        let with_active = cx.vm.heap.stats().allocated_bytes;
        let tables = cx.vm.jit_table_bytes();
        cx.vm.set_jit_backend(None);
        let while_detached = cx.vm.heap.stats().allocated_bytes;
        assert!(while_detached >= with_active.saturating_sub(tables));
        assert!(while_detached >= 4096);
        let inner = args[0];
        let saved = cx.vm.budget;
        cx.vm.budget.max_heap_bytes = while_detached + 512;
        let inner_jit = Arc::new(RelaxJsJit::with_threshold(1));
        cx.vm.set_jit_backend(Some(inner_jit.clone()));
        assert_eq!(cx.call(inner, JsValue::UNDEFINED, &[])?.as_int(), Some(7));
        assert_eq!(inner_jit.stats().code_mappings_created, 0, "tight budget must see detached charge");
        cx.vm.set_jit_backend(None);
        cx.vm.budget = saved;
        Ok(JsValue::from_i32(41))
    }
    let mut rt2 = JsRuntime::new();
    rt2.set_lazy_functions(false);
    let cb = rt2.register_native_fn("detachCb", 1, detach_cb);
    rt2.set_global("detachCb", JsValue::from_obj(cb));
    rt2.eval("function inner(){ return 7; } function outer(){ return detachCb(inner)+1; }", "detach.js").unwrap();
    let outer = rt2.get_global("outer").as_obj().unwrap();
    let detached_jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt2.set_jit_backend(Some(detached_jit.clone()));
    let before_outer = rt2.heap_stats().allocated_bytes;
    assert_eq!(rt2.call_function(outer, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(42));
    assert_eq!(detached_jit.stats().live_code_mappings, 0);
    assert_eq!(rt2.jit_table_bytes(), 0);
    assert!(rt2.heap_stats().allocated_bytes < before_outer + 4096);

    // Two calls make a function hot. The first call can therefore reserve its
    // slot while the mapping is active, before we close the budget completely.
    use makepad_js::{GcTracer, HostClassId, HostTraceHook};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const MAPPING_BYTES: usize = 16 * 1024;
    struct DummyFunc(Arc<AtomicUsize>);
    impl JsJitFunc for DummyFunc {
        fn estimated_bytes(&self) -> usize { MAPPING_BYTES }
        fn call(&self, cx: &mut JsContext<'_>, fi: usize, _: u32) -> Result<Option<JsValue>, JsException> {
            self.0.fetch_add(1, Relaxed);
            assert!(cx.vm.heap.stats().allocated_bytes <= cx.vm.budget.max_heap_bytes, "activation exceeded budget");
            while cx.vm.frames.len() == fi + 1 {
                let pc = cx.vm.frames[fi].pc;
                let op = cx.vm.heap.func(cx.vm.frames[fi].func).ops[pc as usize].opcode();
                if matches!(op, Opcode::Ret | Opcode::RetUndef) {
                    break;
                }
                cx.jit_step(pc)?;
            }
            Ok(None)
        }
    }

    struct CallCounter(Arc<AtomicUsize>);
    impl HostTraceHook for CallCounter {
        fn mark_host_roots(&mut self, _: &mut GcTracer<'_>) {}
        fn trace_host_object(&mut self, _: HostClassId, _: u64, _: &mut GcTracer<'_>) {}
        fn finalize_host_object(&mut self, _: HostClassId, _: u64) {}
        fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
    }
    fn code_charge(cx: &JsContext<'_>) -> usize {
        cx.vm.heap.stats().allocated_bytes - cx.vm.heap.allocated_bytes - cx.vm.jit_table_bytes()
    }

    fn reinstall_cb(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> Result<JsValue, JsException> {
        let calls = cx.host.as_mut().unwrap().as_any_mut().unwrap().downcast_mut::<CallCounter>().unwrap().0.clone();
        assert_eq!(calls.load(Relaxed), 1, "outer_shared entered DummyFunc");
        let backend = cx.vm.jit_backend().cloned().unwrap();
        cx.vm.set_jit_backend(None);
        assert_eq!(code_charge(cx), MAPPING_BYTES, "active outer frame retains the mapping");
        let active_table = cx.vm.jit_table_bytes();
        cx.vm.set_jit_backend(Some(backend));

        // Fetch the callee here so the native callback's arguments and the
        // outer JS frame do not root it after its global reference is cleared.
        let key = cx.vm.atoms.lookup("inner_shared").unwrap();
        let global = cx.vm.global;
        let receiver = JsValue::from_obj(global);
        let inner = cx.get_prop(global, key, receiver)?;
        let func = cx.vm.closure_func(inner.as_obj().unwrap()).expect("expected a JS closure");
        let bytecode = std::rc::Rc::downgrade(cx.vm.heap.func(func));
        assert_eq!(cx.call(inner, JsValue::UNDEFINED, &[])?.as_int(), Some(2));
        assert_eq!(calls.load(Relaxed), 1, "first inner call reserved its cold slot");

        let saved = cx.vm.budget;
        let full = cx.vm.heap.stats().allocated_bytes;
        cx.vm.budget.max_heap_bytes = full;
        assert_eq!(cx.call(inner, JsValue::UNDEFINED, &[])?.as_int(), Some(2));
        assert_eq!(calls.load(Relaxed), 2, "inner_shared entered DummyFunc at cache installation");
        assert_eq!(cx.vm.heap.stats().allocated_bytes, full);
        assert_eq!(cx.call(inner, JsValue::UNDEFINED, &[])?.as_int(), Some(2));
        assert_eq!(calls.load(Relaxed), 3, "installed inner_shared reentered DummyFunc at zero remaining budget");
        assert_eq!(cx.vm.heap.stats().allocated_bytes, full);
        cx.vm.budget = saved;

        assert!(cx.set_prop(global, key, JsValue::UNDEFINED, receiver)?);
        cx.collect_garbage();
        assert!(bytecode.upgrade().is_none(), "GC must sweep the reinstalled function");
        assert_eq!(cx.vm.jit_table_bytes(), active_table, "sweep released the inner dispatch slot");
        assert_eq!(code_charge(cx), MAPPING_BYTES, "sweeping the last slot must retain the executing mapping");
        Ok(JsValue::from_i32(1))
    }
    fn panic_cb(_: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> Result<JsValue, JsException> {
        panic!("unwind check");
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(SharedBackend(Arc::new(DummyFunc(calls.clone()))));
    let mut counter = CallCounter(calls.clone());
    let mut rt3 = JsRuntime::new();
    rt3.set_lazy_functions(false);
    let rcb = rt3.register_native_fn("reinstallCb", 0, reinstall_cb);
    let pcb = rt3.register_native_fn("panicCb", 0, panic_cb);
    rt3.set_global("reinstallCb", JsValue::from_obj(rcb));
    rt3.set_global("panicCb", JsValue::from_obj(pcb));
    rt3.eval(
        "function inner_shared(){ return 2; } function outer_shared(cb){ return cb ? cb() : 0; }",
        "shared.js",
    ).unwrap();
    let outer_s = rt3.get_global("outer_shared").as_obj().unwrap();
    rt3.collect_garbage(None);
    rt3.set_jit_backend(Some(shared));
    assert_eq!(rt3.call_function(outer_s, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(0));
    assert_eq!(
        rt3.call_function(outer_s, JsValue::UNDEFINED, &[JsValue::from_obj(rcb)], Some(&mut counter)).unwrap().as_int(),
        Some(1)
    );
    assert_eq!(rt3.jit_table_bytes(), 0, "last active invocation released both mapping vectors");
    rt3.with_context(None, |cx| { assert_eq!(code_charge(cx), 0); Ok(()) }).unwrap();

    // After the reinstall and collection, warm the outer function again and
    // verify the panic unwind also releases the active reference.
    assert_eq!(rt3.call_function(outer_s, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(0));
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = rt3.call_function(outer_s, JsValue::UNDEFINED, &[JsValue::from_obj(pcb)], None);
    }));
    assert!(panicked.is_err());
    assert_eq!(calls.load(Relaxed), 4, "the panic unwound through DummyFunc");
    rt3.set_jit_backend(None);
    assert_eq!(rt3.jit_table_bytes(), 0, "unwinding released the active mapping");
    rt3.with_context(None, |cx| { assert_eq!(code_charge(cx), 0); Ok(()) }).unwrap();
    rt.set_global("f", JsValue::UNDEFINED);
    rt.collect_garbage(None);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(rt.jit_table_bytes(), 0, "trailing slots and IC rows released by sweep");
}

#[test]
fn jit_i32_and_f64_arithmetic_overflow_and_nan_match_interpreter() {
    compare(
        r#"
        function shifts(x) {
            return +((-1 >>> 0) === 4294967295 && (-1 >>> 1) === 2147483647
                && ((-1.5) >>> 0) === 4294967295 && ((-1.5) >>> 1) === 2147483647
                && ((x | 0) >>> 0) === 4294967295);
        }
        shifts(-1)
    "#,
        1.0,
    );
    compare(
        r#"
        function check(x,y) {
            let z = x*y;
            return Object.is(z,-0) && Object.is(-x,-0) && 1/z === -Infinity
                && x/x !== x/x && !(x/x < y) && x/x != x/x
                && (2147483647-y) === 2147483649 && (-2147483648+y) === -2147483650
                && ((y >>> x) === 4294967294) && (y << 33) === -4
                && Object.is((-4) % y, -0) && (7 % 3) === 1 && (0.25 + y) === -1.75;
        }
        let passed = check(0,-2);
        let b=4n; b++; let s='a'; s += 2;
        +(passed && b === 5n && s === 'a2')
    "#,
        1.0,
    );
    compare(
        r#"
        function word(x,y) {return ((x|0) === y && (x^0) === y && (~x) === ~y && (x>>>0) === (y>>>0));}
        +(word(-4294967297.75,-1) && word(4294967297.75,1) && word(2**78 + 2**26,2**26)
            && word(2**84,0) && word(NaN,0) && word(-Infinity,0) && word(-0.75,0))
    "#,
        1.0,
    );
}

#[test]
fn jit_equality_branches_and_values_preserve_coercion() {
    compare(
        r#"
        function check(a,b,strict,loose) {
            let result = 0;
            if (a === b) result += 1;
            if (a !== b) result += 2;
            return result === (strict ? 1 : 2) && (a === b) === strict && (a !== b) !== strict
                && (a == b) === loose && (b != a) !== loose;
        }
        let calls = 0;
        const o = {valueOf(){ calls++; return 0; }}, s = Symbol();
        const ok = check(o,null,false,false) && check(undefined,o,false,false)
            && check(o,o,true,true) && check(o,{},false,false)
            && check(null,undefined,false,true) && check(0,null,false,false)
            && check(undefined,"",false,false) && check(false,0,false,true)
            && check(1,1.0,true,true) && check(-0,0,true,true) && check(NaN,NaN,false,false)
            && check(s,s,true,true) && check(s,Symbol(),false,false)
            && check("abc","ab"+"c",true,true) && check("3",3,false,true)
            && check("ab","ab\0",false,false) && check("abc\0","ab"+"c\0",true,true)
            && check(3n,1n+2n,true,true) && check(0n,false,false,true)
            && check(0n,null,false,false) && check(undefined,s,false,false)
            && calls === 0 && check(o,0,false,true) && calls === 2;
        +ok
    "#,
        1.0,
    );
}

#[test]
fn jit_strict_comparisons_keep_boxed_loop_values_and_exact_fuel() {
    let run = |jit: Option<&Arc<RelaxJsJit>>, fuel| {
        let mut rt = JsRuntime::new();
        rt.set_global("double", JsValue::from_f64(42.0));
        rt.eval(r#"
            const o = { valueOf(){ throw 1 } }, s = Symbol(), t = "text", big = 12345678901234567890n;
            const a = [null,o,o,s,s,NaN,-0,42,t,t,t,"\ud800","\ud800",big,big,big];
            const b = [undefined,o,{},s,Symbol(),NaN,0,double,t,t.slice(0,2)+"xt","test",
                       "\ud800","\ud801",big,big+0n,big+1n];
            function check() {
                let mask = 0;
                for (let i=0; i<10000; ++i) {
                    const j = i & 15, x = a[j], y = b[j];
                    const eq = x === y, ne = x !== y;
                    if (x === y) {
                        if (!eq || ne) return -1;
                        mask |= 1 << j;
                    }
                    if (x !== y && (!ne || eq)) return -2;
                }
                return mask;
            }
        "#, "compare.js").unwrap();
        let f = rt.get_global("check").as_obj().unwrap();
        if let Some(jit) = jit { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { ops_remaining: fuel, ..rt.budget() });
        let value = rt.call_function(f, JsValue::UNDEFINED, &[], None);
        (value, rt.last_ops_used())
    };
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    for fuel in [8201, 20000] {
        let expected = run(None, fuel);
        if fuel == 8201 { assert_eq!(expected, (Err(JsException::BudgetExceeded), fuel)); }
        else { assert_eq!(expected.0, Ok(JsValue::from_i32(0x6bca))); }
        assert_eq!(run(Some(&jit), fuel), expected);
    }
    let stats = jit.stats();
    assert!(stats.tier2_entries > 0 && stats.tier2_deopts == 0, "{stats:?}");
    assert_eq!((stats.live_code_mappings, stats.mapped_bytes), (0, 0));
}

#[test]
fn jit_nullish_equality_respects_html_dda() {
    let mut rt = JsRuntime::new();
    makepad_js::conformance::install_test262_host(&mut rt);
    let proxy = rt.with_context(None, |cx| Ok(cx.vm.alloc_html_dda_proxy(None, None))).unwrap();
    rt.set_global("proxy", JsValue::from_obj(proxy));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let value = run_number(&mut rt, r#"
        function check(o) {
            if (o === null || undefined === o) return false;
            return o == null && !(undefined != o) && o !== undefined && null !== o;
        }
        function truthy(o) { if (o) return !(!o); return false; }
        +(check($262.IsHTMLDDA) && check(proxy) && !check({})
            && !truthy($262.IsHTMLDDA) && !truthy(proxy) && truthy({})
            && truthy("text") && !truthy("") && truthy(2n) && !truthy(0n))
    "#);
    assert_eq!(value, 1.0);
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn jit_bitwise_immediates_match_numeric_and_throwing_conversions() {
    compare(
        r#"
        function mask(x) { return x & 255; }
        function flags(x) { return x | 16; }
        function throws(f, x) {
            try { f(x); } catch (e) { return e instanceof TypeError; }
            return false;
        }
        +(mask(257) === 1 && flags(3) === 19
            && mask(-4294967297.75) === 255 && flags(4294967297.75) === 17
            && mask(NaN) === 0 && flags(Infinity) === 16 && Object.is(mask(-0), 0)
            && throws(mask, 1n) && throws(flags, Symbol()))
    "#,
        1.0,
    );
}

#[test]
fn masked_sums_keep_overflow_and_other_predecessors() {
    compare(
        r#"
        function sum(a, b) { return (a + b) | 0; }
        function diff(a, b) { return (a - b) & 255; }
        function branch(c, x) { return (c ? x + 1 : x - 1) | 4; }
        let count = 0;
        let x = {valueOf() { count++; return 0.75; }};
        let threw = false;
        try { sum(1n, 2n); } catch (e) { threw = e instanceof TypeError; }
        +(sum(2147483647, 1) === -2147483648 && sum(-2147483648, -1) === 2147483647
          && diff(-2147483648, 1) === 255 && diff(2147483647, -2) === 1
          && branch(true, 2147483647) === -2147483644 && branch(false, 0) === -1
          && sum("3", 2) === 32 && sum(x, 0.75) === 1 && count === 1 && threw)
    "#,
        1.0,
    );
}

#[test]
fn jit_loops_fuel_budget_and_abort_handle() {
    fn run(enabled: bool, abort: bool) -> f64 {
        // A nonzero remainder also tests the boundary between the OSR backedge
        // paid by the interpreter and the first one charged by the native loop.
        let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 8203, ..Default::default() });
        let jit = Arc::new(RelaxJsJit::with_threshold(4));
        if enabled {
            rt.set_jit_backend(Some(jit.clone()));
        }
        rt.set_abort_flag(Some(Arc::new(AtomicBool::new(abort))));
        assert_eq!(rt.eval("var progress=0; while(true){ progress++; }", "fuel.js"), Err(JsException::BudgetExceeded));
        rt.set_abort_flag(None);
        let iterations = rt.get_global("progress").as_number().unwrap();
        if enabled {
            assert!(jit.stats().jit_calls > 0, "backedge OSR: {:?}", jit.stats());
        }
        iterations
    }
    let full = run(false, false);
    let aborted = run(false, true);
    assert!(aborted > 0.0 && aborted < full);
    assert_eq!(run(true, false), full);
    assert_eq!(run(true, true), aborted);
}

#[test]
fn jit_exceptions_and_try_catch_unwind_match_interpreter() {
    compare(
        r#"
        let effects=0;
        function fail(){ effects++; throw 7; }
        function caught(f) {
            try { return 100 + f(); }
            catch(e) { return e + effects; }
            finally { effects += 10; }
        }
        function tail(n) { 'use strict'; if(n===0)return 9; return tail(n-1); }
        function C(){ this.x=3; return 0; }
        caught(fail) + effects + tail(700) + new C().x
    "#,
        31.0,
    );
    for enabled in [false, true] {
        let mut rt = JsRuntime::new();
        if enabled {
            rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1))));
        }
        let err = rt.eval("function f(){throw 23;} f()", "throw.js").unwrap_err();
        assert_eq!(err, JsException::Thrown(JsValue::from_i32(23)));
        assert_eq!(run_number(&mut rt, "1+2"), 3.0, "subsequent entry");
    }
}

#[test]
fn jit_direct_calls_use_each_closure_receiver_and_arguments() {
    compare(r#"
        function make(delta) {
            return function (x) { return x + this.bias + delta + arguments[1]; };
        }
        const left = { bias: 1, step: make(2) };
        const right = { bias: 3, step: make(4) };
        const other = { bias: 5, step(x) { return x + this.bias; } };
        function missing(x, y) { return y === undefined ? x + 7 : -1; }
        function run() {
            let x = 0;
            for (let i=0; i<10; i++) {
                x = left.step(x, 10);
                x = right.step(x, 20);
                x = other.step(x);
                x = missing(x);
            }
            return x;
        }
        run()
    "#, 520.0);
    compare(r#"
        const token = {};
        function rec(n) {
            if (n === 0) throw token;
            try { return 1 + rec(n-1); }
            catch(e) { if(e !== token || n !== 1) throw e; return 1; }
        }
        rec(10)
    "#, 10.0);
}

#[test]
fn recursive_mapping_keeps_each_receiver_and_closure() {
    compare(r#"
        function make(k) {
            return function recur(n, next) {
                if (!n) return this.x + k;
                const child = next.f(n-1, this);
                return child + k + this.x + arguments[0];
            }
        }
        let a = {x: 2, f: make(5)}, b = {x: 3, f: make(9)};
        a.f(5,b)
    "#, 72.0);
    compare(r#"
        function C(n) {
            if (n) {
                this.x = 1 + C(n-1);
                if (new.target === C) this.x += 10;
            } else this.x = 4;
            return this.x;
        }
        new C(4).x
    "#, 18.0);
}

#[test]
fn recursive_entries_keep_the_js_depth_limit() {
    for native in [false, true] {
        let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 16, ..Default::default() });
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.eval("function f(n) { return n ? f(n-1)+1 : 0; }", "depth.js").unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("f").as_obj().unwrap();
        let mut call = |n| rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(n)], None);
        assert_eq!(call(15).unwrap().as_int(), Some(15));
        assert!(call(16).is_err());
        assert_eq!(call(15).unwrap().as_int(), Some(15));
        if native { assert!(jit.stats().jit_calls > 2); }
    }
}

#[test]
fn recursive_entries_refresh_property_caches_on_reinstall() {
    let mut rt = JsRuntime::new();
    let reset = rt.register_native_fn("reset", 2, |cx, _, args| {
        let func = cx.vm.closure_func(args[0].as_obj().unwrap()).unwrap();
        let mapping = cx.vm.jit_compiled_func(func).unwrap();
        assert!(!cx.vm.jit_mono_ics(func).is_empty());
        cx.vm.set_jit_backend(Some(Arc::new(SharedBackend(mapping.clone()))));
        assert!(cx.vm.jit_mono_ics(func).is_empty());
        // The second call installs the very same mapping with a new cache row.
        for _ in 0..2 {
            let value = cx.call(args[0], JsValue::UNDEFINED, &[args[1], JsValue::from_i32(-1)])?;
            assert_eq!(value.as_int(), Some(42));
        }
        assert!(Arc::ptr_eq(&mapping, &cx.vm.jit_compiled_func(func).unwrap()));
        assert!(!cx.vm.jit_mono_ics(func).is_empty());
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("reset", JsValue::from_obj(reset));
    rt.eval(r#"
        var item = {x: 42};
        function read(o, n) {
            if (n > 0) read(o, n-1);
            if (n === 0) reset(read, o);
            return o.x;
        }
    "#, "reinstall.js").unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    let item = rt.get_global("item");
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let value = rt.call_function(read, JsValue::UNDEFINED, &[item, JsValue::from_i32(2)], None).unwrap();
    assert_eq!(value.as_int(), Some(42));
    // The first entry and the callback's two; `read` enters itself directly.
    assert_eq!(jit.stats().jit_calls, 3);
    // Its three outer frames hold the old cache row, so the interpreter finishes them.
    assert_eq!(jit.stats().interpreter_fallbacks, 3);
}

#[test]
fn jit_nested_panic_after_detach_releases_all_code() {
    let mut rt = JsRuntime::new();
    let cb = rt.register_native_fn("detach", 0, |cx, _, _| {
        cx.collect_garbage();
        cx.vm.set_jit_backend(None);
        panic!("detached during direct recursion")
    });
    rt.set_global("detach", JsValue::from_obj(cb));
    rt.eval(r#"
        function leaf(n) { if (n < 0) return 7; if (n === 0) detach(); return 1 + leaf(n-1); }
        function outer() { return leaf(-1) + leaf(2); }
    "#, "detach.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let leaf = rt.get_global("leaf").as_obj().unwrap();
    let outer = rt.get_global("outer").as_obj().unwrap();
    assert_eq!(rt.call_function(leaf, JsValue::UNDEFINED, &[JsValue::from_i32(-1)], None).unwrap().as_int(), Some(7));
    let before = jit.stats().jit_calls;
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = rt.call_function(outer, JsValue::UNDEFINED, &[], None);
    })).unwrap_err();
    assert_eq!(err.downcast_ref::<&str>(), Some(&"detached during direct recursion"));
    // `outer`, and the first call of `leaf` from it. All later ones are direct.
    assert_eq!(jit.stats().jit_calls - before, 2);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(rt.jit_table_bytes(), 0);
}

#[test]
fn recursive_callees_evict_retained_code_before_detaching() {
    let mut rt = JsRuntime::new();
    let cb = rt.register_native_fn("detach", 0, |cx, _, _| {
        cx.collect_garbage();
        cx.vm.set_jit_backend(None);
        panic!("detached after eviction")
    });
    rt.set_global("detach", JsValue::from_obj(cb));
    rt.eval(r#"
        // Each target must enter a frame, even when arithmetic calls are inlined.
        var calls = 0;
        function a(n) { ++calls; return n+1 }
        function b(n) { ++calls; return n+2 }
        function c(n) { ++calls; return n+3 }
        function nest(n) {
            if (n < 0) return a(n) + b(n) + c(n);
            const x = n === 2 ? a(n) : n === 1 ? b(n) : c(n);
            if (!n) detach();
            return x + nest(n-1);
        }
    "#, "evict.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let nest = rt.get_global("nest").as_obj().unwrap();
    let call = |rt: &mut JsRuntime, n| rt.call_function(nest, JsValue::UNDEFINED, &[JsValue::from_i32(n)], None);
    assert_eq!(call(&mut rt, -1).unwrap().as_int(), Some(3));
    let before = jit.stats().jit_calls;
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = call(&mut rt, 2);
    })).unwrap_err();
    assert_eq!(err.downcast_ref::<&str>(), Some(&"detached after eviction"));
    // `nest`, the first calls of `a`, `b` and `c`, and of `nest` itself.
    assert_eq!(jit.stats().jit_calls - before, 5);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(rt.jit_table_bytes(), 0);
}

#[test]
fn ordinary_construction_observes_new_target_and_prototype_changes() {
    compare(r#"
        function Item(x) {
            if (new.target !== Item) throw 1;
            this.x = x;
            if (x === 3) return {x: 30};
            if (x === 4) throw this;
            return 0;
        }
        let count = 0;
        function make(x) { ++count; return new Item(x); }
        function test() {
            const a = make(1);
            const first = Item.prototype;
            Item.prototype = {id: 5};
            const b = make(2);
            if (Object.getPrototypeOf(a) !== first || Object.getPrototypeOf(b) !== Item.prototype) return 1;
            let total = a.x + b.x + b.id + make(3).x;
            try { make(4); } catch (e) { total += e.x; }
            Item.prototype = null;
            if (Object.getPrototypeOf(make(5)) !== Object.prototype || count !== 5) return 2;
            return total;
        }
        test()
    "#, 42.0);
    compare(r#"
        let calls = 0;
        function Value(x) { ++calls; this.x = x; }
        function build(C) { return new C(7); }
        build(Value); build(Value);
        const b = build(Value.bind(null, 8));
        const p = build(new Proxy(Value, {construct(t, args) { ++calls; return {x: args[0]}; }}));
        class D extends Value {}
        const d = build(D);
        try { build(() => 1); } catch(e) { if (e instanceof TypeError) ++calls; }
        b.x + p.x + d.x + calls
    "#, 28.0);
}

#[test]
fn linked_caller_preserves_derived_this_and_completion() {
    compare(r#"
        function Base(x) { this.x = x; this.target = new.target; }
        class Derived extends Base {
            constructor(n) {
                if (n < 0) return {x: 7};
                if (n === 0) return;
                super(n);
                if (n === 1) return n;
                if (n === 2) super(3);
            }
        }
        function build(C, n) { return new C(n); }
        build(Base, 1); build(Base, 2);
        const d = build(Derived, 4);
        let out = d.target === Derived && d instanceof Derived ? d.x : 0;
        out += build(Derived, -1).x;
        try { build(Derived, 0); } catch (e) { if (e instanceof ReferenceError) out += 10; }
        try { build(Derived, 1); } catch (e) { if (e instanceof TypeError) out += 100; }
        try { build(Derived, 2); } catch (e) { if (e instanceof ReferenceError) out += 1000; }
        out
    "#, 1121.0);
}

#[test]
fn constructor_tail_call_keeps_the_native_frame_padded() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        function first(x) { return x; }
        function C(f) {
            "use strict";
            this.x = f(42, 0, 0, 0);
            return f(7);
        }
        function run() { return new C(first).x; }
    "#, "ctor.js").unwrap();
    let run = rt.get_global("run").as_obj().unwrap();
    rt.set_jit_backend(Some(jit.clone()));
    let call = |rt: &mut JsRuntime| rt.call_function(run, JsValue::UNDEFINED, &[], None);
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    let before = jit.stats().jit_calls;
    rt.set_budget(JsBudget { ops_remaining: 4095, ..rt.budget() });
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    assert_eq!(jit.stats().jit_calls - before, 2, "both warm leaves complete inside the constructor");
}

#[test]
fn jit_leaf_reads_respect_frames_polls_and_receiver_changes() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    rt.eval(r#"
        const box = { value: 21, read() { return this.value; } };
        function twice() { return box.read() + box.read(); }
    "#, "leaf.js").unwrap();
    let twice = rt.get_global("twice").as_obj().unwrap();
    let call = |rt: &mut JsRuntime| rt.call_function(twice, JsValue::UNDEFINED, &[], None);
    let budget = JsBudget { ops_remaining: 4095, ..rt.budget() };
    rt.set_budget(budget);
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    let before = jit.stats().jit_calls;
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    assert_eq!(jit.stats().jit_calls - before, 1, "both warm reads complete inside the caller");
    rt.set_budget(JsBudget { ops_remaining: 2, ..budget });
    assert_eq!(call(&mut rt), Err(JsException::BudgetExceeded));
    rt.set_budget(JsBudget { max_call_depth: 1, ..budget });
    assert!(matches!(call(&mut rt), Err(JsException::Thrown(_))));
    rt.set_budget(budget);
    rt.set_stress_gc(true);
    let before = rt.heap_stats().gc_runs;
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(42));
    assert!(rt.heap_stats().gc_runs >= before + 3);
    rt.set_stress_gc(false);
    assert_eq!(run_number(&mut rt, r#"
        let calls = 0;
        Object.defineProperty(box, "value", { get() { calls++; return calls; } });
        twice() * 10 + calls
    "#), 32.0);
}

#[test]
fn arithmetic_leaves_keep_js_coercion_and_number_semantics() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        function increment(x) { return (x + 1) | 0; }
        function add(x,y) { return x + y; }
        function mul(x,y) { return x * y; }
        function sub(x,y) { return x - y; }
        function div(x,y) { return x / y; }
        function less(x) { return x - 1; }
        function run() { return increment(less(div(mul(add(6,2), 12), sub(6,2)))); }
    "#, "arithmetic.js").unwrap();
    let run = rt.get_global("run").as_obj().unwrap();
    rt.set_jit_backend(Some(jit.clone()));
    let call = |rt: &mut JsRuntime| rt.call_function(run, JsValue::UNDEFINED, &[], None);
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(24));
    let before = jit.stats().jit_calls;
    rt.set_budget(JsBudget { ops_remaining: 4095, ..rt.budget() });
    assert_eq!(call(&mut rt).unwrap().as_int(), Some(24));
    assert_eq!(jit.stats().jit_calls - before, 1, "warm numeric expressions stay in their caller");
    assert_eq!(run_number(&mut rt, r#"
        let called = 0;
        function offset(x) { return x - 0; }
        const obj = {valueOf() { ++called; return 3; }};
        const sentinel = {valueOf() { ++called; throw obj; }};
        function verify() {
            if (add("x", 2) !== "x2" || add(1n,2n) !== 3n || !Number.isNaN(sub(2))) return 0;
            if (add(2147483647, 1) !== 2147483648 || increment(2147483647) !== -2147483648) return 1;
            if (!Object.is(mul(-1, 0), -0) || div(1, -0) !== -Infinity || !Number.isNaN(div(0,0))) return 2;
            if (offset(4) !== 4 || !Object.is(offset(-0), -0) || less(obj) !== 2) return 3;
            try { increment(sentinel); } catch (e) { if (e === obj) return 40 + called; }
            return 4;
        }
        verify()
    "#), 42.0);
}

#[test]
fn jit_leaf_calls_only_read_plain_data() {
    compare(r#"
        function first(x) { return x; }
        function field(x) { return x.n; }
        function capture(k) { return function() { return k; }; }
        let a = capture(3), b = capture(5);
        let o = { n: 1, v: [2,3], size() { return this.v.length; }, at(i) { return this.v[i]; } };
        let ok = true;
        for (let i = 0; i < 10; i++) {
            ok = ok && first() === undefined && first(i, 9) === i && field(o) === 1
                && o.size() === 2 && o.at(i & 1) === 2 + (i & 1) && a() === 3 && b() === 5;
        }
        let seen = 0;
        Object.defineProperty(o.v, 0, {get() { seen++; return 17; }});
        let p = new Proxy(o,{ get(t,k) { seen++; return t[k] + 9; } });
        +(ok && o.at(0) === 17 && field(p) === 10 && seen === 2)
    "#, 1.0);
}

#[test]
fn jit_forwarding_methods_recheck_the_receiver_and_target() {
    compare(r#"
        function read() { return this.value; }
        function echo(x) { return x; }
        function forward() { return this.child.read(); }
        function pass(_, x) { return this.child.echo(x); }
        let proto = {read, echo}, child = Object.create(proto);
        child.value = 7;
        let w = {child, forward, pass}, ok = true;
        for (let i=0; i<20; ++i) {
            ok = ok && w.forward() === 7 && w.pass(42, i) === i && w.pass(42) === undefined;
        }
        child.value = 8;
        ok = ok && w.forward() === 8;
        proto.read = function() { return this.alt; };
        child.alt = 19;
        ok = ok && w.forward() === 19;
        let seen = 0;
        Object.defineProperty(proto, "echo", {get() {
            ++seen;
            if (pass.arguments[0] !== 41) throw "missing wrapper";
            return function(x) { return this.alt + x; };
        }});
        ok = ok && w.pass(41, 4) === 23 && seen === 1;
        w.child = new Proxy(child, {get(t,k) { ++seen; return t[k]; }});
        ok = ok && w.forward() === 19 && seen === 3;
        w.child = {child:{value:8, read}, read:forward};
        for (let i=0; i<10; ++i) ok = ok && w.forward() === 8;
        +ok
    "#, 1.0);
}

#[test]
fn jit_forwarding_methods_charge_both_entries() {
    let run = |enabled| {
        let mut rt = JsRuntime::with_budget(JsBudget { ops_remaining: 8203, max_call_depth: 12, ..Default::default() });
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if enabled { rt.set_jit_backend(Some(jit.clone())); }
        assert_eq!(rt.eval(r#"
            var progress = 0, depth = 0;
            let w = {child:{value:1, get(){return this.value}}, read(){return this.child.get()}};
            function deep() { depth += w.read(); return 1 + deep(); }
            for(let i=0; i<10; i++) w.read();
            try { deep(); } catch(e) { if (!(e instanceof RangeError)) throw e; }
            while(true) progress += w.read();
        "#, "forward.js"), Err(JsException::BudgetExceeded));
        let progress = rt.get_global("progress").as_number().unwrap();
        let depth = rt.get_global("depth").as_number().unwrap();
        assert!(progress > 1000.0 && depth > 0.0);
        if enabled {
            let calls = jit.stats().jit_calls;
            assert!(calls > 0 && calls < progress as u64);
        }
        (progress, depth)
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn jit_calls_limit_arguments_to_the_live_stack_prefix() {
    compare(r#"
        function second(a, b) { return b; }
        function sum(a, b, c) { return a + b + c; }
        function count() { return arguments.length; }
        let proxy = new Proxy(sum, {apply(_, receiver, args) { return args.length; }});
        function check() {
            let ok = sum(1, 2, 3) === 6;
            ok = ok && second(1) === undefined && second(1, 7, 9) === 7;
            ok = ok && second() === undefined && count(5) === 1 && proxy(5) === 1;
            return +ok;
        }
        let passed = 0;
        for (let i = 0; i < 20; ++i) passed += check();
        passed
    "#, 20.0);
}

#[test]
fn jit_leaf_miss_publishes_arguments_before_detachment() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(jit.clone()));
    let detach = rt.register_native_fn("detach", 0, |cx, _, _| {
        cx.vm.set_jit_backend(None);
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("detach", JsValue::from_obj(detach));
    let value = run_number(&mut rt, r#"
        function read(x) { return x.value; }
        function invoke(o) { return 1 + read(o, 10); }
        let o = {value: 7}, visits = 0;
        for (let i=0; i<10; i++) invoke(o);
        Object.defineProperty(o, "value", {get() {
            visits++;
            detach();
            return read.arguments[0] === this ? read.arguments[1] : 0;
        }});
        invoke(o) + visits
    "#);
    assert_eq!(value, 12.0);
    assert!(jit.stats().jit_calls > 0);
    assert_eq!(jit.stats().live_code_mappings, 0);
    assert_eq!(rt.jit_table_bytes(), 0);
}

#[test]
fn jit_inline_call_requires_the_active_realm() {
    let mut rt = JsRuntime::new();
    makepad_js::conformance::install_test262_host(&mut rt);
    rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1))));
    let probe = rt.register_native_fn("probe", 1, |cx, _, args| {
        // Try the JIT call helper on a warmed closure, preserving the caller's PC.
        let fi = cx.vm.frames.len() - 1;
        let pc = cx.vm.frames[fi].pc;
        let depth = cx.vm.stack.len();
        cx.vm.stack.extend_from_slice(&[args[0], JsValue::UNDEFINED]);
        let pushed = cx.jit_fast_inline_call(fi, pc, 0).is_some();
        if pushed { cx.jit_pop_fast_frame(JsValue::UNDEFINED); }
        cx.vm.stack.truncate(depth);
        Ok(JsValue::from_bool(pushed))
    });
    rt.set_global("probe", JsValue::from_obj(probe));
    let flags = run_number(&mut rt, r#"
        function localFn() { return this; }
        const other = $262.createRealm();
        const foreignFn = other.evalScript("(function() { return this; })");
        localFn(); foreignFn();
        Number(probe(localFn)) + 2 * Number(probe(foreignFn))
    "#);
    assert_eq!(flags, 1.0, "only the local closure can use direct frame setup");
}

#[test]
fn nested_realm_calls_restore_globals_receivers_and_exceptions() {
    for enabled in [false, true] {
        let mut rt = JsRuntime::new();
        makepad_js::conformance::install_test262_host(&mut rt);
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if enabled { rt.set_jit_backend(Some(jit.clone())); }
        let count = run_number(&mut rt, r#"
            const root = globalThis, token = {};
            function receiver() { return this; }
            function strictReceiver() { 'use strict'; return this; }
            function callback(item, fail) {
                if (receiver() !== root || strictReceiver() !== undefined || item !== token) throw 1;
                if (fail) throw token;
                return token;
            }
            const other = $262.createRealm();
            const callOther = other.evalScript(`
                const home = globalThis;
                function receiver() { return this; }
                function bridge(cb, item, mode) {
                    if (this !== home || receiver() !== home) throw 2;
                    if (mode === 2) throw new TypeError();
                    let got;
                    try { got = cb(item, mode !== 0); }
                    catch (e) { if (mode !== 1) throw e; got = e; }
                    return receiver() === home && got === item ? got : null;
                }
                bridge
            `);
            const obj = {f: receiver};
            function check() {
                if (callOther(callback, token, 0) !== token || callOther(callback, token, 1) !== token) return 0;
                let errors = 0;
                try { callOther(callback, token, 2); }
                catch (e) { if (e instanceof other.global.TypeError && !(e instanceof TypeError)) errors++; }
                try { callOther(callback, token, 3); }
                catch (e) { if (e === token) errors++; }
                return errors === 2 && receiver() === root && obj.f() === obj ? 1 : 0;
            }
            let n = 0;
            for (let i = 0; i < 8; i++) n += check();
            n
        "#);
        assert_eq!(count, 8.0, "JIT enabled: {enabled}");
        assert_eq!(rt.with_context(None, |cx| Ok(cx.vm.current_realm())).unwrap(), makepad_js::RealmId(0));
        if enabled { assert!(jit.stats().jit_calls > 0); }
    }
}

#[test]
fn jit_reentrant_getter_on_worker_stack() {
    // The VM's native recursion guard supports a 2 MiB worker. Exercise nested
    // Rust property helpers, including the JS call-depth exception and a later entry.
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 24, ..Default::default() });
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            rt.set_jit_backend(Some(jit.clone()));
            let result = run_number(
                &mut rt,
                r#"
            let left=6, obj={get x(){return --left===0 ? 17 : this.x;}};
            let finite=obj.x; left=40;
            try { obj.x; } catch(e) { if(e instanceof RangeError) finite++; }
            finite
        "#,
            );
            assert_eq!(result, 18.0);
            assert!(jit.stats().jit_calls > 1);
            assert_eq!(run_number(&mut rt, "6*7"), 42.0);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn jit_small_stack_resumes_calls_before_lazy_compilation() {
    // A runtime may give the requested worker a larger program stack. Hold live
    // host frames within one entry until a real helper reports the headroom exit.
    #[inline(never)]
    fn probe(
        cx: &mut JsContext<'_>,
        jit: &RelaxJsJit,
        quick: JsValue,
        drive: JsValue,
        lazy_get: JsValue,
    ) -> Result<(), JsException> {
        let host_frame = [0u8; 16 * 1024];
        std::hint::black_box(&host_frame);
        let before = jit.stats();
        assert_eq!(cx.call(quick, JsValue::UNDEFINED, &[])?.as_int(), Some(2));
        if jit.stats().helper_stack_bailouts == before.helper_stack_bailouts {
            assert!(jit.stats().jit_calls > before.jit_calls, "passed the native entry range without a helper exit");
            probe(cx, jit, quick, drive, lazy_get)?;
        } else {
            // First invocation of the lazy leaf and a lazy getter at this depth.
            // The side effects also catch skipping or replaying when dispatch resumes.
            let exits = jit.stats().helper_stack_bailouts;
            assert_eq!(cx.call(drive, JsValue::UNDEFINED, &[])?.as_int(), Some(167));
            assert!(jit.stats().helper_stack_bailouts > exits);
            let getter_exits = jit.stats().helper_stack_bailouts;
            assert_eq!(cx.call(lazy_get, JsValue::UNDEFINED, &[])?.as_int(), Some(12));
            assert!(jit.stats().helper_stack_bailouts > getter_exits);
        }
        std::hint::black_box(&host_frame);
        Ok(())
    }

    let stack_bytes = if cfg!(debug_assertions) { 640 * 1024 } else { 512 * 1024 };
    std::thread::Builder::new()
        .stack_size(stack_bytes)
        .spawn(|| {
            let mut rt = JsRuntime::with_budget(JsBudget { max_call_depth: 10_000, ..Default::default() });
            let jit = Arc::new(RelaxJsJit::with_threshold(1));
            rt.eval(
                r#"
            function known() { return 1; }
            function quick() { return 1+known(); }
            let visits=0;
            function leaf(n) { visits++; if(n===0)return 5; return 1+leaf(n-1); }
            function drive() { return 1+leaf(80)+visits; }
            let box = { get v() { return 10 + known(); } };
            function lazyGet() { return box.v + 1; }
        "#,
                "headroom.js",
            )
            .unwrap();
            let quick = rt.get_global("quick");
            let drive = rt.get_global("drive");
            let lazy_get = rt.get_global("lazyGet");
            rt.set_jit_backend(Some(jit.clone()));
            rt.with_context(None, |cx| probe(cx, &jit, quick, drive, lazy_get)).unwrap();
            assert_eq!(run_number(&mut rt, "6*7"), 42.0);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn jit_gc_during_helper_reloads_stack_and_preserves_roots() {
    fn collect(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> Result<JsValue, JsException> {
        // Copy to a distinct allocation while the old one is still alive.
        let mut moved = makepad_js::vm::Stack::default();
        moved.reserve_len(cx.vm.stack.capacity() + 1);
        moved.extend_from_slice(&cx.vm.stack);
        cx.vm.stack = moved;
        cx.collect_garbage();
        Ok(JsValue::from_i32(1))
    }
    for enabled in [false, true] {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if enabled {
            rt.set_jit_backend(Some(jit.clone()));
        }
        let f = rt.register_native_fn("moveAndCollect", 0, collect);
        rt.set_global("moveAndCollect", JsValue::from_obj(f));
        rt.set_stress_gc(true);
        assert_eq!(
            run_number(
                &mut rt,
                r#"
          function keep(o){ let k={x:5}; return [{v:o}, moveAndCollect(), k][0].v.x + k.x; }
          keep({x:37})
        "#
            ),
            42.0
        );
        if enabled {
            assert!(jit.stats().jit_calls >= 2);
        }
        let before = jit.stats().jit_calls;
        assert_eq!(
            run_number(
                &mut rt,
                r#"
          function mask(o){ return (o & 15) + (o | 16); }
          mask({x: 21, valueOf(){ moveAndCollect(); return this.x; }})
        "#
            ),
            26.0
        );
        if enabled {
            assert!(jit.stats().jit_calls > before);
        }
        let before = jit.stats().jit_calls;
        assert_eq!(
            run_number(
                &mut rt,
                r#"
          function readAfterTransfer(a, i, move) {
              a[i] = 21;
              let first = a[i] + a[i];
              let bytes = move(a.buffer);
              if (a[i] !== undefined || new Float64Array(bytes)[i] !== 21) return -1;
              return first;
          }
          readAfterTransfer(new Float64Array(2), 1, b => {
              let bytes = b.transfer();
              moveAndCollect();
              return bytes;
          })
        "#
            ),
            42.0
        );
        if enabled {
            assert!(jit.stats().jit_calls > before);
        }
    }
}

#[test]
fn jit_dense_index_views_follow_growth_holes_and_reentry() {
    compare(r#"
        function amend(a) {
            a.length = 1;
            for (let k = 1; k < 128; k++) a[k] = k + 5;
        }
        function probe(a, b) {
            let i = 0, j = 1, total = 0;
            for (let k = 0; k < 8; k++) {
                a[i] = a[i] + b[j];
                total += a[i];
            }
            if (total !== 116 || a[i] !== 25 || b[j] !== 3) return -1;
            a["2"] = 2;
            if (a[i] !== 25 || a["2"] !== 2) return -7;
            for (let k = 3; k < 96; k++) a[k] = k;
            if (a[i] !== 25 || a[j] !== 2) return -2;
            amend(a);
            if (a[j] !== 6) return -3;
            a[j] = 12;
            delete a[j];
            let seen = 0;
            Object.setPrototypeOf(a, { get 1() { seen++; return 42; }, set 1(v) { seen += v; } });
            if (a[j] !== 42) return -4;
            a[j] = 6;
            if (seen !== 7 || a[j] !== 42 || seen !== 8) return -5;
            let neg = -1, frac = 1.5, key = { valueOf() { return 0; }, toString() { return "2"; } };
            a[neg] = 9; a[frac] = 10;
            if (a[neg] !== 9 || a[frac] !== 10 || a[key] !== 7) return -6;
            Object.freeze(a);
            a[i] = 99;
            return a[i];
        }
        probe([1, 2], [4, 3])
    "#, 25.0);
}

#[test]
fn jit_indexed_views_guard_float_bits_and_buffer_aliases() {
    compare(r#"
        function probe(a, b, bytes, ints) {
            let i = 0, j = 1;
            for (let k = 0; k < 8; k++) a[i] = a[i] + 1;
            if (b[0] !== 8) return -1;
            a[i] = 2;
            a[i] = -0;
            if (!Object.is(b[i], -0)) return -2;
            b[i] = 1.25;
            if (a[i] !== 1.25) return -3;
            for (let k = 0; k < 8; k++) bytes[k] = 255;
            let first = a[i], second = a[i];
            if (first === first || second === second) return -4;
            a[j] = 2;
            a[j] = { valueOf() { return 9; } };
            if (a[j] !== 9 || b[j] !== undefined) return -5;
            ints[i] = 12;
            ints[j] = -2147483648;
            if (ints[i] !== 12 || ints[j] !== -2147483648) return -6;
            ints[j] = 4294967299.25;
            if (ints[j] !== 3) return -7;
            b[i] = 0;
            if (ints[i] !== 0 || ints[j] !== 0 || a[j] !== 9) return -8;
            return 1;
        }
        let buf = new ArrayBuffer(24);
        probe(new Float64Array(buf, 8, 2), new Float64Array(buf, 8, 1),
              new Uint8Array(buf, 8, 8), new Int32Array(buf, 8, 2))
    "#, 1.0);
}

#[test]
fn jit_property_and_array_ic_respects_prototypes_getters_and_proxies() {
    compare(
        r#"
        let seen=0;
        function read(o){return o.x;}
        function write(o,v){o.x=v;}
        let o={x:1}; let a=[4,5]; let total=0;
        for(let i=0;i<8;i++){write(o,i); total+=read(o)+a[i&1];}
        let p={get x(){seen++;return 3;}};
        delete o.x; Object.setPrototypeOf(o,p);
        total+=read(o);
        let proxy=new Proxy(o,{get(t,k){seen++;return 9;},set(t,k,v){seen+=v;return true;}});
        write(proxy,2); total+=read(proxy);
        Object.defineProperty(o,'x',{get(){seen++;return 6;}});
        total+read(o)+seen
    "#,
        87.0,
    );
}

#[test]
fn jit_test262_full_600_differential_hot_threshold_1() {
    let baseline = run_builtin_corpus(&Test262RunConfig::default());
    assert_eq!((baseline.total, baseline.passed), (600, 600));
    for threshold in [1, 32] {
        let jit = Arc::new(RelaxJsJit::with_threshold(threshold));
        let report = run_builtin_corpus(&Test262RunConfig { jit_backend: Some(jit.clone()), ..Default::default() });
        let failures: Vec<_> =
            report.results.iter().filter(|r| r.outcome != Test262Outcome::Pass).map(|r| (&r.id, &r.detail)).collect();
        assert_eq!((report.total, report.passed), (600, 600), "{failures:?}");
        assert!(baseline
            .results
            .iter()
            .map(|r| (&r.id, r.outcome))
            .eq(report.results.iter().map(|r| (&r.id, r.outcome))));
        let stats = jit.stats();
        println!("Test262 threshold {threshold}: {}/{} {stats:?}", report.passed, report.total);
        if threshold == 1 {
            assert!(stats.compiled_funcs > 100 && stats.jit_calls > 1000, "{stats:?}");
        }
        assert_eq!(stats.live_code_mappings, 0);
    }
}

#[test]
fn jit_overflow_slots_proto_methods_typed_array_and_calls_stay_in_jit() {
    let source = r#"
        let gMul = 2;
        function makeVec(a,b,c,d,e,f) {
            return { a:a, b:b, c:c, d:d, e:e, f:f, buf: new Float32Array([a, b, e, f]) };
        }
        let Proto = {
            sum(k) { return this.a + this.e + this.f + this.buf[2] * k + gMul; }
        };
        function stepObj(o, k) {
            o.f = o.f + 1;
            o.buf[2] = o.buf[2] + 0.5;
            return o.sum(k);
        }
        function outer(arr, o) {
            let acc = 0;
            for (let i = 0; i < 6; i++) {
                acc += arr[i & 1] + stepObj(o, i);
            }
            return acc;
        }
        let obj = makeVec(1, 2, 3, 4, 5, 6);
        Object.setPrototypeOf(obj, Proto);
        let arr = [10, 20];
        let total = outer(arr, obj);
        Proto.sum = function(k) { return this.e - k; };
        total += outer(arr, obj);
        function boom() { throw 7; }
        function catchCall() {
            try { boom(); return 1; } catch (e) { return e; }
        }
        function allocBurst(n) {
            let last = null;
            for (let i = 0; i < n; i++) last = { a: i, b: i + 1, c: 2, d: 3, e: 4, f: i + 5 };
            return last;
        }
        function callerAfterPageGrowth() {
            let o1 = { a: 1, b: 2, c: 3, d: 4, e: 5, f: 6 };
            let o2 = allocBurst(4500);
            return o1.f + o2.f;
        }
        function makeRealm() { new ShadowRealm(); return 3; }
        function realmCaller() { return makeRealm() + 4; }
        function stringProtoStrict() {
            "use strict";
            let a = [1];
            Object.setPrototypeOf(a, new String("xy"));
            try { a[1] = 9; return 0; } catch (e) { return e instanceof TypeError ? 11 : 0; }
        }
        function megaProtoAndTypedMethods() {
            let Base = { val: 3, bump(x) { return this.val + x; } };
            let shapes = [
                Object.setPrototypeOf({ p1: 1 }, Base),
                Object.setPrototypeOf({ p2: 1 }, Base),
                Object.setPrototypeOf({ p3: 1 }, Base),
                Object.setPrototypeOf({ p4: 1 }, Base),
                Object.setPrototypeOf({ p5: 1 }, Base),
                Object.setPrototypeOf({ p6: 1 }, Base),
            ];
            let s = 0;
            for (let i = 0; i < shapes.length; i++) s += shapes[i].bump(i);
            for (let i = 0; i < shapes.length; i++) s += shapes[i].bump(1);
            let f = new Float32Array([1, 2, 3, 4]);
            f.subarray(1, 3).set([7, 8]);
            let up = 0;
            let incUp = () => { up = up + 1; return up; };
            let { a: da } = { a: 5 };
            let dErr = 0;
            try { let { b: db } = null; } catch (e) { if (e instanceof TypeError) dErr = 1; }
            return s + f[1] + f[2] + incUp() + incUp() + da + dErr;
        }
        total + catchCall() + callerAfterPageGrowth() + realmCaller() + stringProtoStrict() + megaProtoAndTypedMethods()
    "#;
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut ref_rt = JsRuntime::new();
    let expected = run_number(&mut ref_rt, source);
    let mut jit_rt = JsRuntime::new();
    jit_rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(run_number(&mut jit_rt, source).to_bits(), expected.to_bits());
    let stats = jit.stats();
    assert!(stats.compiled_funcs >= 4 && stats.jit_calls >= 4, "{stats:?}");
}

#[test]
fn jit_math_misses_preserve_coercion_and_call_operands() {
    compare(r#"
        let effects = 0;
        const box = {valueOf() { effects++; return -6; }};
        const bad = {valueOf() { throw 9; }};
        function recurse(n) { return n ? n + recurse(n - 1) : 1; }
        function run() {
            let sum = Math.abs(box) + Math.max(box, 4) + Math.min(2, box);
            try { Math.max(3, bad); } catch (e) { sum += e; }
            return sum + recurse(4) + effects * 100;
        }
        run()
    "#, 324.0);
}

#[test]
fn jit_math_calls_tail_calls_and_typed_array_bounds_match_interpreter() {
    compare(
        r#"
        "use strict";
        function loop(n, acc) { if (n === 0) return acc; return loop(n - 1, acc + 1); }
        function mathy(k) {
            let m = 0;
            for (let i = 0; i < 40; i++) m += Math.floor(Math.sqrt(i)) + Math.max(i, k) + Math.abs(-i);
            return m;
        }
        function bounds() {
            const t = new Float32Array(4);
            let s = 0;
            for (let i = 0; i < 8; i++) {
                t[i] = i; s += t[i] === undefined ? 100 : t[i];
                t[0] = t[0] + 1; t[7] = 5; s += t[7] === undefined ? 1 : 0;
            }
            return s + t[0];
        }
        let total = loop(100000, 0) + mathy(10);
        Math.max = function (a, b) { return 1000; };
        total + mathy(10) + bounds()
        "#,
        143115.0,
    );
}

#[test]
fn operations_by_constants_that_change_nothing_stay_int32() {
    compare(r#"
        function left(x) { return (x << 0) + (x << 0.5) + (x << 32); }
        function right(x) { return (x >> 0) + (x >> 32) + (x >>> 0) + (x >>> 32.5); }
        function masks(x) { return (x | 0) + (x ^ 0) + (x & -1) + (x & 4294967295) + (x | null); }
        function sums(x) { return ((x + 0) | 0) + ((x - 0) & -1) + ((x + 1) | 0) + ((x - 1) & 4095); }
        let sum = 0;
        for (let x of [4294967295, -1, 2147483648, -2147483648, 2147483647, 1e10, -7.5, 0]) {
            for (let i = 0; i < 3; i++) sum = sum * 3 + left(x) + right(x) + masks(x) + sums(x);
        }
        sum;
    "#, 1.2067999788771663e+21);
}

#[test]
fn updates_keep_their_operand_order_when_registers_alias() {
    compare(r#"
        function assigned(x) { x = x++; return x; }
        function kept(x) { let y = x++ + x; return y * 10 + x; }
        function stepped(x) { let y = x-- - --x; return y * 100 + x; }
        function text(s) { let y = s++; return y * 10 + s; }
        function big(x) { let y = x++; return y === 5n && x === 6n ? 1 : 0; }
        function object(o) { let n = 0, x = { valueOf() { n++; return o; } }; let y = x--; return y * 100 + x * 10 + n; }
        function edge(x) { let y = x++; return y === 2147483647 && x === 2147483648 ? 1 : 0; }
        let sum = 0;
        for (let i = 0; i < 4; i++) {
            sum += assigned(i) + kept(i) + stepped(i + 0.5) + text("4") + big(5n) + object(7) + edge(2147483647);
        }
        sum;
    "#, 4208.0);
}

#[test]
fn fused_loops_step_past_int32_and_reread_their_bound() {
    compare(r#"
        function overflow() { let c = 0; for (let i = 2147483645; i < 2147483650; i++) c++; return c; }
        function fraction(n) { let c = 0; for (let i = 0.5; i <= n; i++) c++; return c; }
        function text(n) { let c = 0; for (let i = 0; i < n; i++) c += i; return c; }
        function down(n) { let c = 0; while (--n >= 0) c += n; return c * 10 + n; }
        function moving() {
            let n = 5, c = 0, i = { valueOf() { n = 2; return 0; } };
            for (; i < n; i++) c++;
            return c * 10 + i;
        }
        function shrinking(a) { let c = 0; for (let i = 0; i < a.length; i++) { a.pop(); c += i; } return c; }
        let sum = 0;
        for (let i = 0; i < 3; i++) {
            sum += overflow() + fraction(7.5) * 10 + text("6") * 100 + down(5) * 1000 + moving() * 1e6;
            sum += shrinking([1, 2, 3, 4, 5, 6]) + text(NaN) + text(undefined) + down(-1.5);
        }
        sum;
    "#, 66301756.5);
}

#[test]
fn immediates_past_the_frame_leave_registers_alive() {
    compare(r#"
        function f(o, k) {
            let n = 1000, s = 0;
            for (let i = 0; i < n; i++) s += o.g(i) * k;
            return s;
        }
        let o = { g(i) { return i & 15; } }, sum = 0;
        for (let k = 0; k < 4; k++) sum = sum * 3 + f(o, k);
        sum;
    "#, 134424.0);
}

#[test]
fn handlers_see_registers_as_the_failed_instruction_left_them() {
    compare(r#"
        function f(g, n) {
            let a = 1, b = 2.5, s = 0;
            for (let i = 0; i < n; i++) {
                try {
                    a = i;
                    b += a;
                    s += g(i);
                    b = -b;
                } catch (e) {
                    s += a * 100 + b + e;
                } finally {
                    s += i;
                }
            }
            return s;
        }
        function returned(g) { for (;;) { try { return g(1) + 0.5; } finally { g(2); } } }
        let calls = 0;
        let g = i => { calls++; if (i % 3 === 1 && calls % 2) throw i * 1000; return i; };
        function captured(n) {
            let x = 0, add = k => { x += k; };
            for (let i = 0; i < n; i++) { x = x * 2; add(i); }
            return x;
        }
        let sum = f(g, 20) + captured(10);
        for (let i = 0; i < 4; i++) { try { sum += returned(g); } catch (e) { sum += e; } }
        sum * 1000 + calls;
    "#, 38370528.0);
}

#[test]
fn wide_instructions_run_natively() {
    let locals = (0..300).map(|i| format!("v{i} = {}", i % 7)).collect::<Vec<_>>().join(", ");
    let source = format!(r#"
        function add(a, b) {{ return a + b; }}
        function wide(o, n) {{
            let {locals};
            for (let i = 0; i < n; i++) {{
                v299 = add(v299, i) | 0;
                o.x = v299;
                v298 = o.x + Math.max(i, v5) - v297;
                if (v298 > v296 && v298 !== v299) v295++;
            }}
            return v299 * 10000 + v298 * 10 + v295;
        }}
        wide({{ x: 1 }}, 30) + wide({{ x: 1 }}, 3);
    "#);
    compare(&source, 4484795.0);
}

#[test]
fn native_code_uses_the_interpreters_fuel() {
    let run = |body: &str, lazy: bool, ops: u64, jit: Option<&Arc<RelaxJsJit>>| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(lazy);
        if let Some(jit) = jit { rt.set_jit_backend(Some(jit.clone())); }
        rt.eval(body, "fuel.js").unwrap();
        let test = rt.get_global("test").as_obj().unwrap();
        rt.set_budget(JsBudget { ops_remaining: ops, ..rt.budget() });
        let result = rt.call_function(test, JsValue::UNDEFINED, &[], None);
        assert_eq!(result.is_err(), result == Err(JsException::BudgetExceeded));
        let used = rt.last_ops_used();
        assert!(used > 0 && (result.is_ok() || used == ops));
        (result.is_ok(), used, rt.get_global("done").as_number().unwrap())
    };
    for body in [
        "var done = 0; function test() { for (let i = 0; i < 5000; i++) done = i; }",
        "var done = 0; function test() { for (let i = 0.5; i <= 5000; i++) done = i; }",
        "var done = 0; function test() { let i = 5000; while (--i >= 0) done++; }",
        "var done = 0; function g(n) { return n ? g(n - 1) + 1 : 0; } function test() { for (let i = 0; i < 900; i++) done += g(3); }",
        "var done = 0; function id(x) { return x; } function test() { while (done < 3000) done = id(done) + 1; }",
        "'use strict'; var done = 0; function f(n) { if (n > 0) { done++; return f(n - 1); } return 0; } function test() { f(5000); }",
        "'use strict'; var done = 0; function f(n) { done++; return n ? g(n - 1) : 0; } function g(n) { return n ? f(n - 1) : 1; } function test() { while (done < 5000) f(7); }",
        "var done = 0; function C(x) { this.x = x; } function test() { for (let i = 0; i < 3000; i++) done += new C(1).x; }",
        "var done = 0; function f(n) { done += n; } function test() { for (let i = 0; i < 3000; i++) f.call(this, 1); }",
        "var done = 0; function f(a, b) { done += b; } function g() { f.apply(this, arguments); } function test() { for (let i = 0; i < 3000; i++) g(i, 1); }",
        "var done = 0; function test() { let a = []; while (done < 3000) { a.push(done++); if (a.length > 9) a.pop(); } }",
        "var done = 0; function test() { let s = 'abc'; while (done < 3000) done += (s.charAt(1) + typeof s === 'bstring') + (s.charCodeAt(0) === 97); }",
        "var done = 0; function C() {} function test() { let c = Object.create(new C()); while (done < 3000) done += c instanceof C ? 1 : 2; }",
    ] {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        for ops in [2, 4095, 4096, 4097, 5003, 100_000] {
            assert_eq!(run(body, false, ops, Some(&jit)), run(body, false, ops, None), "{ops} operations: {body}");
        }
        assert!(jit.stats().jit_calls > 0 && jit.stats().declined_funcs == 0, "{body}: {:?}", jit.stats());
    }
    // Compiling the target of a tail call can use up what was left for its entry.
    let body = "'use strict'; var done = 0; function g() { done++; return 1; } function test() { return g(); }";
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    for ops in 2..20 {
        assert_eq!(run(body, true, ops, Some(&jit)), run(body, true, ops, None), "{ops} operations");
    }
}

#[test]
fn calls_and_caches_follow_what_they_rely_on() {
    let source = include_str!("../../js/tests/fixtures/calls_and_caches.js");
    let run = |jit: Option<&Arc<RelaxJsJit>>| {
        let mut rt = JsRuntime::new();
        if let Some(jit) = jit { rt.set_jit_backend(Some(jit.clone())); }
        let failed = rt.eval(source, "calls.js").unwrap();
        (rt.to_rust_string(failed).unwrap(), rt.last_ops_used())
    };
    let expected = run(None);
    assert_eq!(expected.0, "");
    for threshold in [1, 9] {
        let jit = Arc::new(RelaxJsJit::with_threshold(threshold));
        assert_eq!(run(Some(&jit)), expected, "threshold {threshold}");
        assert!(jit.stats().compiled_funcs > 100, "{:?}", jit.stats());
    }
}

#[test]
fn collected_callees_leave_no_direct_entry() {
    fn collect(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> Result<JsValue, JsException> {
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    }
    let run = |enabled| {
        let mut rt = JsRuntime::new();
        if enabled { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let gc = rt.register_native_fn("gc", 0, collect);
        rt.set_global("gc", JsValue::from_obj(gc));
        let result = rt.eval(r#"
            function call(f, o) { return f.call(o, 1) + f(2) }
            function make(i) {
                let kept = { i };
                return i % 2 ? function (n) { return kept.i + n } : n => kept.i * n;
            }
            // Each function dies after its calls, and a later one can take its id.
            function turn(i) {
                let sum = 0;
                for (let n = 0; n < 4; n++) sum += call(make(i + n), { i });
                return sum;
            }
            // The objects of waiting frames are only in their registers.
            function nest(n, o) {
                if (!n) { gc(); return 0 }
                let mine = { n, a: [n, o] };
                return nest(n - 1, mine) + mine.n + mine.a[1].n;
            }
            let out = [];
            for (let i = 0; i < 30; i++) { out.push(turn(i), nest(5, { n: 1 })); if (i % 3 == 0) gc() }
            out.join();
        "#, "collected.js").unwrap();
        (rt.to_rust_string(result).unwrap(), rt.last_ops_used())
    };
    let (shown, fuel) = run(false);
    assert!(shown.starts_with("20,30,32,30,"), "{shown}");
    assert_eq!(run(true), (shown, fuel));
}

#[test]
fn regexp_calls_observe_overrides_conversions_and_last_index() {
    compare(r#"
        function run(re, s) {
            try { return re.exec(s) === null ? 1 : 2; }
            catch (e) { return e; }
        }
        let total = 0;
        for (let i=0; i<40; ++i) total += run(/^ab/, "cd");
        const re = /^ab/;
        re.lastIndex = {valueOf(){ throw 7 }};
        total += run(re, "cd");
        total += run(/^ab/, {toString(){return "ab"}});
        const global = /^ab/g;
        global.lastIndex = 1;
        total += run(global, "ab") + run(global, "ab");
        RegExp.prototype.exec = function(s) { if (s==="cd") throw 11; return null };
        total += run(/^ab/, "cd");
        total;
    "#, 63.0);
}

#[test]
fn dropped_exec_keeps_legacy_captures_budget_and_callback_identity() {
    use makepad_js::BudgetLimit;
    let template = JsRuntime::new().capture_template().unwrap();
    let mut fuel = Vec::new();
    for native in [false, true] {
        let mut rt = JsRuntime::from_template(&template, JsBudget::default());
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.eval(r#"
            var rx = /(a+)(b+)/, text = 'zaaabbz';
            function discard(r, s) { r.exec(s); }
        "#, "discard.js").unwrap();
        let f = rt.get_global("discard").as_obj().unwrap();
        let args = [rt.get_global("rx"), rt.get_global("text")];
        let run = |rt: &mut JsRuntime| rt.call_function(f, JsValue::UNDEFINED, &args, None);
        for _ in 0..4 { run(&mut rt).unwrap(); }
        let before = rt.heap_stats().allocated_bytes;
        let calls = jit.stats().jit_calls;
        assert_eq!(run(&mut rt), Ok(JsValue::UNDEFINED));
        fuel.push(rt.last_ops_used());
        assert_eq!(jit.stats().jit_calls, calls + u64::from(native));
        assert_eq!(rt.heap_stats().allocated_bytes, before);
        assert_eq!(rt.eval(r#"
            RegExp.input === text && RegExp.lastMatch === 'aaabb' && RegExp.$1 === 'aaa'
                && RegExp.lastParen === 'bb' && RegExp.leftContext === 'z' && RegExp.rightContext === 'z'
        "#, "statics.js").unwrap(), JsValue::TRUE);
        rt.set_budget(JsBudget { max_regex_steps: 1, ..rt.budget() });
        assert_eq!(run(&mut rt), Err(JsException::BudgetExceeded));
        assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::RegExpSteps));
        rt.set_budget(JsBudget::default());
        // The script still sees the same function object. Only the host
        // table changes for this last call in the isolated runtime.
        rt.with_context(None, |cx| {
            cx.vm.natives.fill(|_, _, _| Err(JsException::Thrown(JsValue::TRUE)));
            Ok(())
        }).unwrap();
        assert_eq!(run(&mut rt), Err(JsException::Thrown(JsValue::TRUE)));
    }
    assert_eq!(fuel[0], fuel[1]);
}

#[test]
fn dropped_exec_keeps_stateful_updates_and_live_results() {
    compare(r#"
        function drop(r, s) { r.exec(s); }
        function use(r, s) { const result = r.exec(s); return result[1]; }
        function read(r, s, o) { r.exec(s); return o.x; }
        let observe = { get x() { return read.arguments[3] + RegExp.$1; } };
        let re = /(b)/g, sticky = /(a)/y, total = 0;
        for (let i=0; i<20; ++i) {
            drop(re, 'ab'); total += re.lastIndex;
            drop(re, 'ab'); total += re.lastIndex;
            drop(sticky, 'ab'); total += sticky.lastIndex;
            drop(sticky, 'ab'); total += sticky.lastIndex;
            if (read(/(b)/, 'ab', observe, '!') !== '!b') throw 1;
            if (use(/(a)/, 'ab') !== 'a') throw 2;
        }
        let calls = 0;
        re.lastIndex = {valueOf(){ ++calls; return 0 }};
        drop(re, {toString(){ ++calls; return 'b' }});
        Object.freeze(sticky);
        try { drop(sticky, 'ab'); } catch (e) { if (e instanceof TypeError) ++calls; }
        RegExp.prototype.exec = () => { ++calls; };
        drop(re, 'ab');
        total + calls;
    "#, 64.0);
}
