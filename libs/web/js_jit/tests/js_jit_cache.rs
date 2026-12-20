#![forbid(unsafe_code)]
use makepad_js::{JsRuntime, JsValue, RealmId};
use makepad_web_js_jit::RelaxJsJit;
use std::sync::Arc;

fn switch(rt: &mut JsRuntime, realm: RealmId) {
    rt.with_context(None, |cx| {
        cx.vm.switch_realm(realm);
        Ok(())
    }).unwrap();
}

#[test]
fn shared_element_code_accepts_typed_and_ordinary_windows_in_either_order() {
    for typed_first in [false, true] {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        for typed in [typed_first, !typed_first] {
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            let setup = if typed {
                "var a=new Uint8Array(1), b=new Uint16Array(1), c=new Int32Array(1),
                     d=new Float32Array(1), e=new Float64Array(1);"
            } else {
                "var a=[0], b=[0], c=[0], d=[0], e=[0];"
            };
            rt.eval(setup, "arrays.js").unwrap();
            rt.eval(r#"
                function store(a,b,c,d,e) {
                    a[0]=257; b[0]=65538; c[0]=4294967295; d[0]=16777217; e[0]=0.5;
                    return a[0]+b[0]+c[0]+d[0]+e[0];
                }
            "#, "store.js").unwrap();
            let f = rt.get_global("store").as_obj().unwrap();
            let args = ["a","b","c","d","e"].map(|name| rt.get_global(name));
            rt.set_jit_backend(Some(jit.clone()));
            let actual = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
            let expected = if typed { 16777218.5 } else { 4311810307.5 };
            assert_eq!(actual.as_number(), Some(expected));
        }
        assert_eq!(jit.stats().cache_hits, 1);
    }
}

#[test]
fn shared_entry_uses_each_realms_globals_prototypes_shapes_and_caches() {
    let mut rt = JsRuntime::new();
    let other = rt.with_context(None, |cx| Ok(cx.vm.create_realm_id().0)).unwrap();
    let realms = [RealmId(0), other];
    let functions = realms.map(|realm| {
        switch(&mut rt, realm);
        let setup = if realm == other {
            "var bias = 50, proto = {p: 7}, o = Object.create(proto); o.extra = 3; o.x = 2;"
        } else {
            "var bias = 10, proto = {p: 3}, o = Object.create(proto); o.x = 1;"
        };
        rt.eval(setup, "init.js").unwrap();
        rt.eval("function read(n) { return n ? read(n-1) : bias + o.x + o.p; }", "read.js").unwrap();
        rt.get_global("read").as_obj().unwrap()
    });
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let call = |rt: &mut JsRuntime, i: usize| {
        switch(rt, realms[i]);
        rt.call_function(functions[i], JsValue::UNDEFINED, &[JsValue::from_i32(4)], None).unwrap().as_int().unwrap()
    };
    for _ in 0..3 {
        assert_eq!(call(&mut rt, 0), 14);
        assert_eq!(call(&mut rt, 1), 59);
    }
    let stats = jit.stats();
    assert_eq!((stats.compiled_funcs, stats.cache_hits, stats.shared_entries), (2, 1, 1));
    rt.with_context(None, |cx| {
        let [a, b] = functions.map(|f| cx.vm.closure_func(f).unwrap());
        assert_ne!(a, b);
        let [first, second] = [a, b].map(|f| cx.vm.jit_dispatch()[f.0 as usize]);
        assert!(!first.fast_entry.is_null());
        assert_eq!(first.fast_entry, second.fast_entry);
        assert!(!first.ics.is_null() && !second.ics.is_null());
        assert_ne!(first.ics, second.ics);
        Ok(())
    }).unwrap();
    rt.eval("proto.p = 8; o.x = 4; bias = 70;", "change.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(call(&mut rt, 0), 14);
    assert_eq!(call(&mut rt, 1), 82);
}

#[test]
fn import_after_heap_teardown_rebinds_atoms_and_constants() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    for (i, label) in ["first", "second", "third"].into_iter().enumerate() {
        let mut rt = JsRuntime::new();
        if i != 0 { rt.eval("var padding = {a:'one', b:'two', c:'three'};", "pad.js").unwrap(); }
        rt.eval(&format!("var o = {{ {label}: 9 }}; function f() {{ return '{label}:' + o.{label} + ':' + {}n; }}", 101 + i), "literal.js").unwrap();
        rt.set_jit_backend(Some(jit.clone()));
        let f = rt.get_global("f").as_obj().unwrap();
        for _ in 0..3 {
            let v = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            assert_eq!(rt.to_rust_string(v).unwrap(), format!("{label}:9:{}", 101 + i));
            rt.collect_garbage(None);
        }
        drop(rt);
        let stats = jit.stats();
        assert_eq!(stats.cache_hits, i as u64);
        assert_eq!((stats.shared_entries, stats.live_code_mappings), (0, 0));
    }
}

#[test]
fn cached_code_still_requires_room_for_the_installation() {
    use makepad_js::jit::JsJitBackend;

    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval("function plus(x) { return x + 1; }", "plus.js").unwrap();
    let f = rt.get_global("plus").as_obj().unwrap();
    let jit = RelaxJsJit::new();
    let pool = jit.new_pool().unwrap();
    rt.with_context(None, |cx| {
        let id = cx.vm.closure_func(f).unwrap();
        let code = cx.vm.heap.func(id);
        let _live = pool.clone().compile(id, code, false, usize::MAX).unwrap();
        assert!(pool.clone().compile(id, code, false, 0).is_none());
        let s = jit.stats();
        assert_eq!((s.compiled_funcs, s.cache_hits, s.declined_funcs), (1, 0, 1));
        assert!(pool.clone().compile(id, code, false, usize::MAX).is_some());
        let s = jit.stats();
        assert_eq!((s.compiled_funcs, s.cache_hits, s.shared_entries), (2, 1, 1));
        Ok(())
    }).unwrap();
}

#[test]
fn rejected_promotion_backs_off_across_collections() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.eval("function arity() { return arguments.length; }", "arguments.js").unwrap();
    let f = rt.get_global("arity").as_obj().unwrap();
    // Poll on every entry. Materialized arguments require baseline code.
    rt.set_budget(makepad_js::JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
    rt.set_jit_backend(Some(jit.clone()));
    for _ in 0..16 {
        let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::TRUE], None).unwrap();
        assert_eq!(value.as_int(), Some(1));
        rt.collect_garbage(None);
    }
    let stats = jit.stats();
    assert_eq!(stats.compiled_funcs, 1, "{stats:?}");
    // One, two, four, eight entry delays. Retry on calls 1, 3, 6 and 11.
    assert_eq!(stats.tier2_declines, 4, "{stats:?}");
}

#[test]
fn explicit_warmup_keeps_the_requested_count_and_retry_schedule() {
    let jit = Arc::new(RelaxJsJit::with_threshold(4));
    let mut rt = JsRuntime::new();
    rt.eval("function f() { return arguments.length; }", "arguments.js").unwrap();
    let f = rt.get_global("f").as_obj().unwrap();
    rt.set_budget(makepad_js::JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 1, ..rt.budget() });
    rt.set_jit_backend(Some(jit.clone()));
    for i in 1..=48 {
        let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::TRUE], None).unwrap();
        assert_eq!(value.as_int(), Some(1));
        if i <= 4 { assert_eq!(jit.stats().compiled_funcs, u64::from(i == 4)); }
    }
    // Four observations per attempt with delays of four, eight and sixteen.
    assert_eq!(jit.stats().tier2_declines, 4);
}

#[test]
fn unsupported_bytecode_stays_interpreted_across_collections() {
    let mut rt = JsRuntime::new();
    rt.eval("function f(x) { if (!x) eval('x = 0'); return x + 1; }", "eval.js").unwrap();
    let f = rt.get_global("f").as_obj().unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    for i in 1..=8 {
        let value = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(i)], None).unwrap();
        assert_eq!(value.as_int(), Some(i + 1));
        rt.collect_garbage(None);
    }
    assert_eq!(jit.stats().declined_funcs, 1);
    assert_eq!(jit.stats().code_mappings_created, 0);
}

#[test]
fn nested_calls_and_tail_calls_pay_for_warmup_once() {
    for body in [
        "return add(1) + add(2) + add(3) + add(4)",
        "'use strict'; return add(1) + add(2) + add(3) + tail(4)",
    ] {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(4));
        rt.eval(&format!("
            let calls = 0;
            function add(x) {{ calls++; return x + calls; }}
            function tail(x) {{ 'use strict'; return add(x); }}
            function run() {{ {body} }}
        "), "warm.js").unwrap();
        let run = rt.get_global("run").as_obj().unwrap();
        rt.set_jit_backend(Some(jit.clone()));
        assert_eq!(rt.call_function(run, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(20));
        let stats = jit.stats();
        assert_eq!((stats.compiled_funcs, stats.jit_calls), (1, 1), "{body} {stats:?}");
    }
}

#[test]
fn short_compiled_helpers_reuse_an_interpreted_callers_window() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        let calls = 0;
        function add(x) { calls++; return x + calls; }
        function caller() { return add(1) + add(2); }
    "#, "calls.js").unwrap();
    let [add, caller] = ["add", "caller"].map(|name| rt.get_global(name).as_obj().unwrap());
    let interpreted = rt.call_function(caller, JsValue::UNDEFINED, &[], None).unwrap();
    assert_eq!(interpreted.as_int(), Some(6));
    let fuel = rt.last_ops_used();
    rt.eval("calls = 0", "reset.js").unwrap();
    let jit = Arc::new(RelaxJsJit::new());
    rt.set_jit_backend(Some(jit.clone()));
    for i in 1..=2100 {
        let value = rt.call_function(add, JsValue::UNDEFINED, &[JsValue::ZERO], None).unwrap();
        assert_eq!(value.as_int(), Some(i));
    }
    let entries = jit.stats().jit_calls;
    assert!(entries > 0);
    let result = rt.call_function(caller, JsValue::UNDEFINED, &[], None).unwrap();
    assert_eq!(result.as_int(), Some(4206));
    assert_eq!(rt.last_ops_used(), fuel);
    assert_eq!(jit.stats().jit_calls, entries);
    let direct = rt.call_function(add, JsValue::UNDEFINED, &[JsValue::ZERO], None).unwrap();
    assert_eq!(direct.as_int(), Some(2103));
    assert_eq!(jit.stats().jit_calls, entries + 1);
}

#[test]
fn short_callbacks_tier_up_before_functions_that_expose_arguments() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function make(o) { return () => o.value; }
        var read = make({value: 7});
        function args() { 'use strict'; return arguments[0]; }
    "#, "callbacks.js").unwrap();
    let [read, args] = ["read", "args"].map(|name| rt.get_global(name).as_obj().unwrap());
    let jit = Arc::new(RelaxJsJit::new());
    rt.set_jit_backend(Some(jit.clone()));
    for i in 1..=512 {
        let value = rt.call_function(args, JsValue::UNDEFINED, &[JsValue::from_i32(i)], None).unwrap();
        assert_eq!(value.as_int(), Some(i));
        assert_eq!(jit.stats().compiled_funcs, 0);
        assert_eq!(rt.call_function(read, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(7));
    }
    assert_eq!(jit.stats().compiled_funcs, 1);
    assert_eq!(jit.stats().jit_calls, 1);
}

#[test]
fn tiering_skips_setup_but_enters_a_single_hot_loop() {
    let jit = Arc::new(RelaxJsJit::new());
    let mut rt = JsRuntime::new();
    rt.eval("function setup(x) { return x+1; } function loop() { let s=0; for(let i=0;i<2000;i++) s+=i; return s; }", "tier.js").unwrap();
    let setup = rt.get_global("setup").as_obj().unwrap();
    let kernel = rt.get_global("loop").as_obj().unwrap();
    rt.set_jit_backend(Some(jit.clone()));
    for i in 0..100 {
        let v = rt.call_function(setup, JsValue::UNDEFINED, &[JsValue::from_i32(i)], None).unwrap();
        assert_eq!(v.as_int(), Some(i+1));
    }
    assert_eq!(jit.stats().compiled_funcs, 0);
    let v = rt.call_function(kernel, JsValue::UNDEFINED, &[], None).unwrap();
    assert_eq!(v.as_int(), Some(1999000));
    assert_eq!(jit.stats().jit_calls, 1);
}

#[test]
fn straight_line_spills_stay_within_the_native_frame_limit() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    let source = format!("function sum(a,b) {{ {} return a; }}", "a += b;".repeat(128));
    rt.eval(&source, "sum.js").unwrap();
    let f = rt.get_global("sum").as_obj().unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    for (a, b) in [(0.0, 1.0), (2147483647.0, 0.5), (-1.0, -2.0)] {
        let args = [a, b].map(JsValue::number);
        let value = rt.call_function(f, JsValue::UNDEFINED, &args, None).unwrap();
        assert_eq!(value.as_number(), Some(a + b * 128.0));
    }
    assert_eq!(jit.stats().declined_funcs, 0);
    assert_eq!(jit.stats().jit_calls, 3);
}

#[test]
fn shared_primitive_methods_recheck_the_receiver_and_callback() {
    for strings_first in [true, false] {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        for strings in [strings_first, !strings_first] {
            let mut rt = JsRuntime::new();
            rt.set_lazy_functions(false);
            let receiver = if strings { r#"'x\ud83d\ude00'"# } else { "{base:11, charCodeAt(i){return this.base+i}}" };
            rt.eval(&format!(r#"
                var value = {receiver};
                function read(v, i) {{ return v.charCodeAt(i); }}
                read(value, 0)
            "#), "read.js").unwrap();
            let f = rt.get_global("read").as_obj().unwrap();
            let value = rt.get_global("value");
            rt.set_jit_backend(Some(jit.clone()));
            let hits = jit.stats().cache_hits;
            let call = |rt: &mut JsRuntime, i| {
                rt.call_function(f, JsValue::UNDEFINED, &[value, JsValue::from_i32(i)], None).unwrap()
            };
            for i in [0, 1, 2] {
                let v = call(&mut rt, i);
                let want = if strings { [120, 0xd83d, 0xde00][i as usize] } else { 11 + i };
                assert_eq!(v.as_int(), Some(want));
            }
            if strings != strings_first { assert!(jit.stats().cache_hits > hits); }
            if strings {
                assert!(call(&mut rt, -1).as_number().unwrap().is_nan());
                rt.eval("String.prototype.charCodeAt = function(i){ return 20+i; }", "change.js").unwrap();
                assert_eq!(call(&mut rt, 7).as_int(), Some(27));
            }
        }
    }
}

#[test]
fn shared_parent_bytecode_rechecks_which_argument_the_child_mutates() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    for (name, expected) in [("x", 33), ("y", 24), ("x", 33)] {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(&format!(r#"
            "use strict";
            function touch(f) {{ f(); }}
            function parent(x, y) {{ touch(() => {name}++); return x * 10 + y; }}
        "#), "locals.js").unwrap();
        let parent = rt.get_global("parent").as_obj().unwrap();
        rt.set_jit_backend(Some(jit.clone()));
        let start = jit.stats().jit_calls;
        for _ in 0..3 {
            let value = rt.call_function(parent, JsValue::UNDEFINED, &[2, 3].map(JsValue::from_i32), None).unwrap();
            assert_eq!(value.as_int(), Some(expected));
        }
        assert!(jit.stats().jit_calls > start);
    }
}
