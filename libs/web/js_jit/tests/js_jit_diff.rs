#![forbid(unsafe_code)]
use makepad_js::conformance::{run_builtin_corpus, Test262Outcome, Test262RunConfig};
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
    use makepad_js::jit::{FuncId, JsJitBackend, JsJitFunc};
    use makepad_js::{GcTracer, HostClassId, HostTraceHook};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const MAPPING_BYTES: usize = 16 * 1024;
    struct SharedBackend(Arc<DummyFunc>);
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

    struct DummyFunc(Arc<AtomicUsize>);
    impl JsJitFunc for DummyFunc {
        fn estimated_bytes(&self) -> usize { MAPPING_BYTES }
        fn call(&self, cx: &mut JsContext<'_>, fi: usize, _: u32) -> Result<Option<JsValue>, JsException> {
            self.0.fetch_add(1, Relaxed);
            assert!(cx.vm.heap.stats().allocated_bytes <= cx.vm.budget.max_heap_bytes, "activation exceeded budget");
            while cx.vm.frames.len() == fi + 1 {
                let pc = cx.vm.frames[fi].pc;
                if matches!(
                    cx.vm.heap.func(cx.vm.frames[fi].func).ops.get(pc as usize),
                    Some(makepad_js::bytecode::Op::Return)
                ) {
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
        let mut moved = Vec::with_capacity(cx.vm.stack.capacity() + 1);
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
    }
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
