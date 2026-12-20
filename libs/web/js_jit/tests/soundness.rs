#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::cell::Cell;
use std::sync::Arc;

#[test]
fn old_containers_retain_new_native_stores() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var obj = {a:null,b:0,c:0,d:0,e:0,z:null}, list = [null], globalItem;
        var env = (function(){ let cell; return [v=>cell=v, ()=>cell]; })();
        function write(i) {
            obj.a = {i:i};
            obj.z = {i:i+1};
            list[0] = {i:i+2};
            env[0]({i:i+3});
            globalItem = {i:i+4};
        }
        function read(i) {
            return obj.a.i===i && obj.z.i===i+1 && list[0].i===i+2 &&
                env[1]().i===i+3 && globalItem.i===i+4;
        }
    "#, "barriers.js").unwrap();
    let write = rt.get_global("write").as_obj().unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    rt.call_function(write, JsValue::UNDEFINED, &[JsValue::ZERO], None).unwrap();
    rt.with_context(None, |cx| {
        cx.vm.heap.stress_minor_gc(true);
        cx.collect_garbage();
        Ok(())
    }).unwrap();
    let mut survivors = 0;
    for i in 1..=64 {
        let args = [JsValue::from_i32(i)];
        let before = jit.stats().jit_calls;
        rt.call_function(write, JsValue::UNDEFINED, &args, None).unwrap();
        assert!(jit.stats().jit_calls > before);
        rt.with_context(None, |cx| {
            let heap = &cx.vm.heap;
            let before = heap.minor_gc_runs();
            cx.collect_garbage();
            assert!(cx.vm.heap.minor_gc_runs() > before);
            assert_eq!(cx.vm.heap.remembered_words(), 0);
            Ok(())
        }).unwrap();
        assert_eq!(rt.call_function(read, JsValue::UNDEFINED, &args, None).unwrap(), JsValue::TRUE);
        survivors += 5;
    }
    let minors = rt.with_context(None, |cx| Ok(cx.vm.heap.minor_gc_runs())).unwrap();
    assert!(minors >= 64);
    assert_eq!(survivors, 320);
    eprintln!("minor_gc_count={minors} survivors={survivors} remembered_after_gc=0");
}

thread_local! { static EFFECTS: Cell<u32> = const { Cell::new(0) }; }

#[test]
fn interrupted_and_panicking_callbacks_never_replay() {
    for mode in 0..=u32::from(cfg!(any(panic = "unwind", relax))) {
        let mut rt = JsRuntime::new();
        let cb = rt.register_native_fn("host", 1, |_, _, args| {
            EFFECTS.with(|n| n.set(n.get() + 1));
            if args[0].as_int() == Some(1) { panic!("host panic"); }
            Err(JsException::BudgetExceeded)
        });
        rt.set_global("host", JsValue::from_obj(cb));
        rt.eval("function f(x){return host(x)+1;}", "interrupt.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.set_jit_backend(Some(jit.clone()));
        let f = rt.get_global("f").as_obj().unwrap();
        EFFECTS.with(|n| n.set(0));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(mode as i32)], None)
        }));
        if mode == 0 { assert_eq!(result.unwrap(), Err(JsException::BudgetExceeded)); }
        else { assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"host panic")); }
        assert!(jit.stats().jit_calls > 0);
        EFFECTS.with(|n| assert_eq!(n.get(), 1));
        rt.with_context(None, |cx| {
            assert_eq!(cx.vm.jit_activation_depth(), 0);
            assert!(cx.vm.frames.is_empty());
            assert!(cx.vm.saved_args.is_empty());
            Ok(())
        }).unwrap();
        assert_eq!(rt.eval("40+2", "after.js").unwrap().as_int(), Some(42));
    }
}

#[test]
fn differential_million_ops() {
    const BLOCKS: usize = 64;
    const N: usize = 16384;
    let run = |native| {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.set_budget(JsBudget { ops_remaining: 10_000_000, ..rt.budget() });
        let cb = rt.register_native_fn("host", 1, |cx, _, a| {
            EFFECTS.with(|n| n.set(n.get() + 1));
            cx.collect_garbage();
            if a[0].as_int().unwrap() & 3 == 1 { return Err(JsException::Thrown(a[0])); }
            Ok(a[0])
        });
        rt.set_global("host", JsValue::from_obj(cb));
        rt.eval(r#"
            var seed=0x5eeda11, trace=0, box={v:0};
            function block(n, id) {
                let x=seed, acc=0;
                for(let i=0;i<n;++i) {
                    x=(Math.imul(x,1664525)+1013904223)|0;
                    switch((x>>>17)&3) {
                        case 0: acc=(acc+x)|0; break;
                        case 1: acc=acc^x; break;
                        case 2: acc=(acc<<3)|(acc>>>29); break;
                        default: acc=(acc-(x>>>5))|0;
                    }
                }
                seed=x;
                box.v={acc:acc};
                try { trace=(trace+host(id))|0; if ((id&7)===2) throw x; }
                catch(e) { trace ^= e; }
                return box.v.acc^trace;
            }
            function widen() {
                let x=2147478000, y=0, t=0;
                for(let i=0;i<10000;++i) {
                    if(i&1){t=x;x=y;y=t;}
                    x+=2;y+=3;
                }
                return x+y+t;
            }
        "#, "differential.js").unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let block = rt.get_global("block").as_obj().unwrap();
        let widen = rt.get_global("widen").as_obj().unwrap();
        let mut out = vec![rt.call_function(widen, JsValue::UNDEFINED, &[], None).unwrap()];
        EFFECTS.with(|n| n.set(0));
        for id in 0..BLOCKS {
            let args = [JsValue::from_i32(N as i32), JsValue::from_i32(id as i32)];
            out.push(rt.call_function(block, JsValue::UNDEFINED, &args, None).unwrap());
            EFFECTS.with(|n| assert_eq!(n.get(), id as u32 + 1));
        }
        (out, jit.stats())
    };
    let (reference, _) = run(false);
    let (results, stats) = run(true);
    let ops = (results.len() - 1) * N;
    assert!(ops >= 1_000_000 && results.len() == reference.len());
    let divergences = reference.iter().zip(results).filter(|(a, b)| **a != *b).count();
    eprintln!("ops={ops} divergences={divergences} calls={} tier2={} deopts={} callbacks={BLOCKS}",
        stats.jit_calls, stats.tier2_entries, stats.tier2_deopts);
    assert_eq!(divergences, 0);
    assert!(stats.jit_calls >= BLOCKS as u64 && stats.tier2_entries > 0 && stats.tier2_deopts > 0);
}

#[test]
fn returning_through_nested_calls_releases_every_frame_after_a_host_exit() {
    for mode in 0..=u32::from(cfg!(any(panic = "unwind", relax))) {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let cb = rt.register_native_fn("host", 1, |cx, _, args| {
            if args[0].as_int() == Some(-1) { return Ok(JsValue::from_i32(41)); }
            EFFECTS.with(|n| n.set(n.get() + 1));
            cx.collect_garbage();
            if args[0].as_int() == Some(1) { panic!("nested host panic"); }
            Err(JsException::BudgetExceeded)
        });
        rt.set_global("host", JsValue::from_obj(cb));
        rt.eval(r#"
            function inner(x) { return host(x)+1; }
            function relay(x) { x |= 0; return inner(x); }
            function outer(x) { return relay.call(null,x,7); }
        "#, "return.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        rt.set_jit_backend(Some(jit.clone()));
        let f = rt.get_global("outer").as_obj().unwrap();
        for _ in 0..4 {
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
            let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(-1)], None).unwrap();
            assert_eq!(value.as_int(), Some(42));
        }
        let calls = jit.stats().jit_calls;
        EFFECTS.with(|n| n.set(0));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(mode as i32)], None)
        }));
        if mode == 0 { assert_eq!(result.unwrap(), Err(JsException::BudgetExceeded)); }
        else { assert_eq!(result.unwrap_err().downcast_ref::<&str>(), Some(&"nested host panic")); }
        assert!(jit.stats().jit_calls > calls);
        EFFECTS.with(|n| assert_eq!(n.get(), 1));
        rt.with_context(None, |cx| {
            assert_eq!(cx.vm.jit_activation_depth(), 0);
            assert!(cx.vm.frames.is_empty());
            assert!(cx.vm.saved_args.is_empty());
            Ok(())
        }).unwrap();
        let again = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(-1)], None).unwrap();
        assert_eq!(again.as_int(), Some(42));
    }
}
