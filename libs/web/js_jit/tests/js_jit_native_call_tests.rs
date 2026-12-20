#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::sync::Arc;

#[test]
fn argument_window_loop_allocates_no_object_and_charges_back_edges() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function sum() {
            var n = 0, items = arguments;
            for (var i = items.length - 1; i >= 0; --i) n += items[i];
            return n;
        }
        function run() { return sum(11, 12, 13) + sum(4) + sum(); }
        function staged() {
            var a = arguments, first = a[1];
            var inner = sum(1,2,3,4,5,6,7,8,9);
            return first + inner + a[1] + arguments.length;
        }
        function wide() { return staged(11, 12); }
    "#, "sum.js").unwrap();
    let run = rt.get_global("run").as_obj().unwrap();
    let call = |rt: &mut JsRuntime| {
        assert_eq!(rt.call_function(run, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(40));
        rt.last_ops_used()
    };
    let fuel = call(&mut rt);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt), fuel);
    let allocated = |rt: &mut JsRuntime| rt.with_context(None, |cx| {
        assert!(cx.vm.saved_args.is_empty());
        Ok(cx.vm.heap.allocated_bytes)
    }).unwrap();
    let before = allocated(&mut rt);
    let calls = jit.stats().jit_calls;
    assert_eq!(call(&mut rt), fuel);
    assert_eq!(jit.stats().jit_calls - calls, 1);
    assert_eq!(jit.stats().interpreter_fallbacks, 0);
    assert_eq!(allocated(&mut rt), before);

    // Reading the same argument before and after a wider call exercises
    // both the pending window and its publication into the VM arena.
    let wide = rt.get_global("wide").as_obj().unwrap();
    for _ in 0..3 {
        let v = rt.call_function(wide, JsValue::UNDEFINED, &[], None).unwrap();
        assert_eq!(v.as_int(), Some(12 + 45 + 12 + 2));
        allocated(&mut rt);
    }
}

#[test]
fn nested_calls_publish_original_sloppy_arguments_before_collection() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        rt.eval(r#"
            function probe(f,k) {
                gc();
                let a=f.arguments;
                return a[0].n+a[1]+a.length+k;
            }
            function change(a,b) {
                a=null;
                b++;
                if (b===1) return b;
                return probe(change,b);
            }
            function outer(a,b) {
                a=null;
                b++;
                let inner=change({n:20},b);
                return inner+probe(outer,b);
            }
            var captured;
            function retain(a,b) {
                a={n:12};
                b+=3;
                captured=function(){ return a.n+b; };
                return probe(retain,b);
            }
            function run() {
                return [change({n:5},0), change({n:7},1),
                    change({n:8},2,0), outer({n:9},3), retain({n:4},2), captured()].join();
            }
        "#, "original.js").unwrap();
        let f = rt.get_global("run").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for _ in 0..3 {
            let v = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
            let fuel = rt.last_ops_used();
            results.push((rt.to_rust_string(v).unwrap(), fuel));
            rt.with_context(None, |cx| {
                assert!(cx.vm.saved_args.is_empty());
                Ok(())
            }).unwrap();
        }
        if native { assert!(jit.stats().jit_calls > 0); }
        results
    };
    let baseline = run(false);
    assert_eq!(baseline[0].0, "1,12,16,49,13,17");
    assert_eq!(run(true), baseline);
}

#[test]
fn argument_windows_survive_growth_gc_getters_and_native_retirement() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let collect = rt.register_native_fn("collect", 1, |cx, _, args| {
            if args[0].as_bool() == Some(true) { cx.vm.set_jit_backend(None); }
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("collect", JsValue::from_obj(collect));
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let result = rt.eval(r#"
            function deep(n) {
                if (n) deep(n-1, 0, 1, 2, 3, 4, 5, 6);
                else collect(false);
                return arguments[0];
            }
            function outer() {
                var a = arguments;
                deep(9);
                return a[0].x + arguments.length;
            }
            function lookup(k) {
                var a = arguments;
                var n = arguments[k];
                for (var i=0; i<2; ++i) n += a[1] + arguments.length;
                return n;
            }
            function detached() {
                var a = arguments;
                collect(true);
                return a[0].x + arguments.length;
            }
            function mapped(x) { x++; return arguments[0]; }
            function strict(x) { "use strict"; x++; return arguments[0]; }
            function escaped() { var a = arguments; a[0] = 77; return arguments[0]; }
            Object.defineProperty(Object.prototype, 9, {configurable:true, get(){
                this[1] = 10;
                this.length = 5;
                return 1;
            }});
            var value = lookup(9, 3);
            delete Object.prototype[9];
            value += lookup("1", 2) + mapped(4) + strict(4) + escaped(1);
            value + outer({x:7}) + detached({x:19});
        "#, "args.js").unwrap();
        (result.as_int(), rt.last_ops_used())
    };
    let expected = run(false);
    assert_eq!(expected.0, Some(31 + 10 + 5 + 4 + 77 + 8 + 20));
    assert_eq!(run(true), expected);
}

#[test]
fn paired_capture_reads_preserve_tdz_and_reloads_after_closing() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.eval(r#"
            function make(a) {
                function read() { return a+b; }
                function update() { ++a; b+=3; }
                let caught=false;
                try { read(); } catch(e) { caught=e instanceof ReferenceError; }
                let b=4;
                return [read,update,caught,read()];
            }
            var item=make(7);
        "#, "open.js").unwrap();
        let first = rt.last_ops_used();
        rt.with_context(None, |cx| { cx.collect_garbage(); Ok(()) }).unwrap();
        let v = rt.eval("item[1](); [item[2],item[3],item[0]()].join()", "closed.js").unwrap();
        let fuel = rt.last_ops_used();
        if native { assert!(jit.stats().jit_calls > 0); }
        (rt.to_rust_string(v).unwrap(), first, fuel)
    };
    let expected = run(false);
    assert_eq!(expected.0, "true,11,15");
    assert_eq!(run(true), expected);
}

#[test]
fn alternating_colliding_closures_stay_native_and_keep_their_own_captures() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        const targets = [];
        function make(k) { return function (x) { return x + k; } }
        for (let i = 0; i <= 1024; ++i) targets.push(make(i));
        function target(i) { return targets[i]; }
        function drive(a, b) {
            let sum = 0;
            for (let i = 0; i < 32; ++i) sum += (i % 2 ? a : b)(i);
            return sum;
        }
    "#, "targets.js").unwrap();
    // Find two live closures in one set without depending on the allocator's starting id.
    let target = rt.get_global("target").as_obj().unwrap();
    let mut seen = [None; 1024];
    let (a, b, delta) = (0..=1024).find_map(|i| {
        let f = rt.call_function(target, JsValue::UNDEFINED, &[JsValue::from_i32(i)], None).unwrap();
        let slot = f.as_obj().unwrap().0 as usize % seen.len();
        seen[slot].replace((f, i)).map(|(g, j)| (f, g, i + j))
    }).unwrap();
    let drive = rt.get_global("drive").as_obj().unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    rt.set_budget(JsBudget { ops_remaining: 4095, ..rt.budget() });
    let call = |rt: &mut JsRuntime| {
        let value = rt.call_function(drive, JsValue::UNDEFINED, &[a, b], None).unwrap();
        assert_eq!(value.as_int(), Some(496 + 16 * delta));
        rt.last_ops_used()
    };
    let fuel = call(&mut rt);
    let before = jit.stats().jit_calls;
    assert_eq!(call(&mut rt), fuel);
    assert_eq!(jit.stats().jit_calls - before, 1, "only drive needs a Rust entry");
    rt.collect_garbage(None);
    let after_gc = jit.stats().jit_calls;
    assert_eq!(call(&mut rt), fuel);
    assert_eq!(jit.stats().jit_calls - after_gc, 1, "refill both live closures without a nested Rust entry");
}

#[test]
fn strict_tail_recursion_refreshes_the_receiver_without_growing_either_stack() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            "use strict";
            function walk(n, sum, start) {
                if (!n) return sum;
                return this.next.walk(n - 1, sum + this.k + (start || 0));
            }
            var a = {k: 2, walk}, b = {k: 3, walk};
            a.next = b; b.next = a;
        "#, "tail.js").unwrap();
        let walk = rt.get_global("walk").as_obj().unwrap();
        let a = rt.get_global("a");
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.set_budget(JsBudget { max_call_depth: 1, ops_remaining: 4095, ..rt.budget() });
        let args = [1200, 0, 5].map(JsValue::from_i32);
        let value = rt.call_function(walk, a, &args, None).unwrap();
        if native { assert_eq!(jit.stats().jit_calls, 1); }
        (value.as_int(), rt.last_ops_used())
    };
    assert_eq!(run(false), (Some(3005), 1201));
    assert_eq!(run(true), run(false));
}

#[test]
fn spread_and_rest_keep_calls_linked_and_observe_getters() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            "use strict";
            function read(obj) { return obj.x; }
            function copy(o, key) {
                let {a, [key]: b, ...rest} = o;
                let dest = {...rest, ...null};
                return read(dest) + a + b + (key in rest || "a" in rest ? 100 : 0);
            }
            var plain = {a:1, b:2, x:3}, key = 'b', calls = 0;
            var getter = {a:1, b:2, get x() { if (++calls === 2) throw 8; return 4; }};
        "#, "spread.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("copy").as_obj().unwrap();
        let mut call = |name| {
            let args = [rt.get_global(name), rt.get_global("key")];
            let result = match rt.call_function(f, JsValue::UNDEFINED, &args, None) {
                Ok(v) => Ok(v.as_int().unwrap()),
                Err(makepad_js::JsException::Thrown(v)) => Err(v.as_int().unwrap()),
                Err(e) => panic!("unexpected failure: {e:?}"),
            };
            (result, rt.last_ops_used())
        };
        let plain = call("plain");
        let before = jit.stats().jit_calls;
        assert_eq!(call("plain"), plain);
        if native { assert_eq!(jit.stats().jit_calls - before, 1); }
        let cases = [plain, call("getter"), call("getter")];
        assert_eq!(cases.map(|p| p.0), [Ok(6), Ok(7), Err(8)]);
        cases
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn spread_calls_restore_the_caller_after_growth_and_exceptions() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            class Record { value = 5; constructor(x = 0) { this.value += x; } }
            function add(x = 0, ...rest) { if (x < 0) throw 17; return x + rest.length; }
            function drive(xs) {
                let v = new Record(...xs);
                try { return add(...xs) + v.value; }
                catch (e) { return e + v.value; }
            }
            var empty=[], many=Array(180).fill(2), fail=[-1];
        "#, "spread-call.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let drive = rt.get_global("drive").as_obj().unwrap();
        let mut call = |name| {
            let input = rt.get_global(name);
            let value = rt.call_function(drive, JsValue::UNDEFINED, &[input], None).unwrap();
            (value.as_int().unwrap(), rt.last_ops_used())
        };
        let cases = [call("empty"), call("many"), call("fail"), call("empty")];
        assert_eq!(cases.map(|p| p.0), [5, 188, 21, 5]);
        if native {
            assert!(jit.stats().jit_calls > 0);
            rt.with_context(None, |cx| {
                let func = cx.vm.closure_func(drive).unwrap();
                assert!(cx.vm.jit_compiled_func(func).is_some());
                Ok(())
            }).unwrap();
        }
        cases
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn rest_windows_and_computed_keys_keep_values_exclusions_and_fuel() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function describe(src, key, ...args) {
                let {[key]: first, ...other} = src;
                let [n] = args;
                return `${first}/${args.length}/${n}/${other.x}/${key in other}`;
            }
            var key = Symbol(), empty = {}, full = {[key]: 'v', get x() { return 3; }};
            var indirect = { [Symbol.toPrimitive]() { return key; } };
        "#, "rest.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("describe").as_obj().unwrap();
        let (empty, full) = (rt.get_global("empty"), rt.get_global("full"));
        let (key, indirect) = (rt.get_global("key"), rt.get_global("indirect"));
        let mut call = |args: &[JsValue], expected: &str| {
            let value = rt.call_function(f, JsValue::UNDEFINED, args, None).unwrap();
            let ops = rt.last_ops_used();
            assert_eq!(rt.to_rust_string(value).unwrap(), expected);
            ops
        };
        let ops = [
            call(&[empty], "undefined/0/undefined/undefined/false"),
            call(&[empty, key, JsValue::from_i32(-8)], "undefined/1/-8/undefined/false"),
            call(&[full, key, JsValue::number(1.25), key], "v/2/1.25/3/false"),
            call(&[full, indirect, JsValue::number(-0.)], "v/1/0/3/false"),
        ];
        if native { assert!(jit.stats().jit_calls > 0); }
        ops
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn compiled_for_of_tracks_array_growth_holes_and_iterator_close() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function sum(items) {
                let s = 0;
                for (const x of items) {
                    if (x === 4) items.push(5);
                    if (x === 7) break;
                    if (x === 8) throw 9;
                    s += x === undefined ? 10 : x;
                }
                return s;
            }
            var plain = [1, undefined, 3], grow = [4], hole = [1,,3];
            Object.setPrototypeOf(hole, {__proto__: Array.prototype, get 1() { return 2; }});
            var stop = [7], fail = [8], closed = 0;
            Object.getPrototypeOf([][Symbol.iterator]()).return = function () { ++closed; throw 6; };
        "#, "iterator.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let f = rt.get_global("sum").as_obj().unwrap();
        let mut call = |name| {
            let array = rt.get_global(name);
            let result = match rt.call_function(f, JsValue::UNDEFINED, &[array], None) {
                Ok(v) => Ok(v.as_int().unwrap()),
                Err(makepad_js::JsException::Thrown(v)) => Err(v.as_int().unwrap()),
                Err(e) => panic!("unexpected failure: {e:?}"),
            };
            (result, rt.last_ops_used())
        };
        let plain = call("plain");
        assert_eq!(plain.0, Ok(14));
        let before = jit.stats();
        assert_eq!(call("plain"), plain);
        if native {
            assert_eq!(jit.stats().jit_calls - before.jit_calls, 1);
            assert_eq!(jit.stats().interpreter_fallbacks, before.interpreter_fallbacks);
        }
        let cases = [plain, call("grow"), call("hole"), call("stop"), call("fail")];
        assert_eq!(cases.map(|p| p.0), [Ok(14), Ok(9), Ok(6), Err(6), Err(9)]);
        assert_eq!(rt.get_global("closed").as_int(), Some(2));
        cases
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn iterator_setup_observes_overrides_and_saves_the_first_next() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function sum(items) {
                let result = 0;
                for (const n of items) result += n;
                return result;
            }
            sum([1, 2]);
        "#, "sum.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            const p = Object.getPrototypeOf([].values()), next = p.next;
            let calls = 0, out = [sum([3])];
            p.next = function() {
                ++calls;
                p.next = function() { throw 7; };
                return next.call(this);
            };
            out.push(sum([4, 5]), calls);
            try { sum([0]); } catch (e) { out.push(e); }
            Object.defineProperty(p, 'next', {get() { ++calls; return next; }});
            out.push(sum([6]), calls);
            const items = [1];
            Object.defineProperty(items, Symbol.iterator, {
                get() { ++calls; return function() { return [8].values(); }; }
            });
            out.push(sum(items), calls);
            Array.prototype[Symbol.iterator] = function() { return [12].values(); };
            out.push(sum([2]), calls);
            out.join();
        "#, "iterator.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let ops = rt.last_ops_used();
        (rt.to_rust_string(value).unwrap(), ops)
    };
    let vm = run(false);
    assert_eq!(vm.0, "3,9,3,7,6,4,8,6,12,7");
    assert_eq!(run(true), vm);
}

#[test]
fn enumeration_keys_survive_collection_and_a_new_proxy_prototype() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        rt.eval(r#"
            function keys(o, proto) {
                let result = '';
                for (let name in o) {
                    if (name === 'a') {
                        delete o.b;
                        Object.setPrototypeOf(o, proto);
                        gc();
                    }
                    result += name;
                }
                return result;
            }
            var o = {a:1, b:2, ['long' + 'Name']:3, [Symbol()]:4}, queries = 0;
            var proto = new Proxy({b:42, later:0}, {
                getOwnPropertyDescriptor(t, key) { ++queries; return Object.getOwnPropertyDescriptor(t, key); }
            });
        "#, "enum.js").unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let keys = rt.get_global("keys").as_obj().unwrap();
        let args = [rt.get_global("o"), rt.get_global("proto")];
        let value = rt.call_function(keys, JsValue::UNDEFINED, &args, None).unwrap();
        let ops = rt.last_ops_used();
        assert_eq!(rt.to_rust_string(value).unwrap(), "ablongName");
        assert_eq!(rt.get_global("queries").as_int(), Some(1));
        ops
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn for_in_ticks_match_through_deletion_prototypes_and_traps() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function count(o) {
                let n = 0;
                for (const k in o) ++n;
                return n;
            }
            function remove(o) {
                let n = 0;
                for (const k in o) {
                    if (k === 'a') delete o.b;
                    n += k === '\uD800' ? 100 : 1;
                }
                return n;
            }
            var plain = {a:1, b:2, c:3, d:4};
            var other = {__proto__: {inherited:1}, a:1, b:2, '\uD800':3};
            var proxy = new Proxy({a:1, b:2}, {
                getOwnPropertyDescriptor(t, k) { return Object.getOwnPropertyDescriptor(t, k); }
            });
        "#, "keys.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut call = |name, object| {
            let f = rt.get_global(name).as_obj().unwrap();
            let arg = rt.get_global(object);
            let result = rt.call_function(f, JsValue::UNDEFINED, &[arg], None).unwrap();
            (result.as_int().unwrap(), rt.last_ops_used())
        };
        let plain = call("count", "plain");
        assert_eq!(plain.0, 4);
        let before = jit.stats();
        assert_eq!(call("count", "plain"), plain);
        if native {
            assert_eq!(jit.stats().jit_calls - before.jit_calls, 1);
            assert_eq!(jit.stats().interpreter_fallbacks, before.interpreter_fallbacks);
        }
        let other = call("remove", "other");
        assert_eq!(other.0, 102);
        let proxy = call("remove", "proxy");
        assert_eq!(proxy.0, 1);
        (plain, other, proxy)
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn string_match_preserves_fuel_captures_and_live_regexp_protocol() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function match(s, r) { return s.match(r); }
            var re = /^foo/i;
            match("bar", re);
        "#, "match.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let result = rt.eval(r#"
            let log = "", out = [];
            /(keep)/.exec("keep");
            re.lastIndex = 42;
            for (let i=0; i<10; ++i) if (match("bar", re) !== null) throw 0;
            out.push(RegExp.$1, re.lastIndex, match("FOO", re)[0]);
            re.lastIndex = {valueOf(){ log += "i"; return 0; }};
            match("bar", re);
            re.lastIndex = 0;
            let own = /^foo/;
            own.exec = () => { log += "e"; return null; };
            match("bar", own);
            const p = new Proxy({}, {get(t, k) { log += "p"; return () => 6; }});
            out.push(match("bar", p));
            Object.defineProperty(RegExp.prototype, "flags", {get(){ log += "f"; return ""; }});
            match("bar", re);
            RegExp.prototype[Symbol.match] = function() { log += "m"; return 7; };
            out.push(match("bar", re), log);
            String.prototype.match = () => 8;
            out.push(match("bar", re));
            out.join();
        "#, "protocol.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let ops = rt.last_ops_used();
        (rt.to_rust_string(result).unwrap(), ops)
    };
    let vm = run(false);
    assert_eq!(vm.0, "keep,42,FOO,6,7,iepfm,8");
    assert_eq!(run(true), vm);
}

#[test]
fn short_intrinsics_follow_method_replacement_and_receiver_brand() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function probe(obj, key) {
                let copy = Object.create(obj);
                let own = Object.prototype.hasOwnProperty.call(obj, key);
                return own && copy[key].toLowerCase().endsWith("z");
            }
            function eq(a, b) { return Object.is(a, b); }
            function lookup(m, key) { return m.has(key) && m.get(key); }
            var m = new Map([[NaN,5]]), o = {x:'XYZ'};
            probe(o, 'x'); lookup(m, NaN);
        "#, "intrinsics.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            var out = [], hits = 0;
            for (let i=0; i<5; i++) {
                if (!probe(o, 'x') || !eq(NaN, NaN) || eq(-0, 0) || lookup(m, NaN) !== 5) throw 0;
            }
            let k = {toString(){ ++hits; return 'x'; }};
            out.push(probe(o, k), hits);
            String.prototype.toLowerCase = function(){ ++hits; return 'a'; };
            out.push(probe(o, 'x'), hits);
            String.prototype.toLowerCase = function(){ throw 13; };
            try { probe(o, 'x'); } catch (e) { out.push(e); }
            m.has = Set.prototype.has;
            try { lookup(m, NaN); } catch (e) { out.push(e instanceof TypeError); }
            out.join();
        "#, "replace.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let ops = rt.last_ops_used();
        (rt.to_rust_string(value).unwrap(), ops)
    };
    let vm = run(false);
    assert_eq!(vm.0, "true,2,false,3,13,true");
    assert_eq!(run(true), vm);
}

#[test]
fn mutual_tail_calls_replace_the_native_window_and_keep_receiver_and_fuel() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        "use strict";
        function left(n, sum, extra) {
            if (!n) return sum + (extra === undefined ? 1 : 100);
            return this.next.walk(n - 1, sum + this.k);
        }
        function right(n, sum) {
            if (!n) throw sum;
            return this.next.walk(n - 1, sum + this.k);
        }
        var a = {k: 2, walk: left}, b = {k: 3, walk: right};
        a.next = b; b.next = a;
    "#, "mutual.js").unwrap();
    let f = rt.get_global("left").as_obj().unwrap();
    let a = rt.get_global("a");
    let run = |rt: &mut JsRuntime, n| {
        rt.set_budget(JsBudget { max_call_depth: 1, ops_remaining: 4095, ..rt.budget() });
        let value = rt.call_function(f, a, &[n, 0, 5].map(JsValue::from_i32), None);
        let outcome = match value {
            Ok(v) => Ok(v.as_int()),
            Err(makepad_js::JsException::Thrown(v)) => Err(v.as_int()),
            Err(e) => panic!("unexpected failure: {e:?}"),
        };
        (outcome, rt.last_ops_used())
    };
    let expected = run(&mut rt, 64);
    assert_eq!(expected, (Ok(Some(161)), 65));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(run(&mut rt, 64), expected);
    let before = jit.stats().jit_calls;
    assert_eq!(run(&mut rt, 64), expected);
    assert_eq!(jit.stats().jit_calls - before, 1);
    assert_eq!(run(&mut rt, 63), (Err(Some(157)), 64));
    rt.collect_garbage(None);
    assert_eq!(run(&mut rt, 64), expected);
}

#[test]
fn native_frames_survive_gc_and_throw_with_open_upvalues() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let collect = rt.register_native_fn("collect", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("collect", JsValue::from_obj(collect));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let result = rt.eval(r#"
            let kept = [], unwound = 0;
            function nest(n) {
                let box = {n};
                kept.push(() => box.n);
                try {
                    if (!n) { collect(); throw new Error("end"); }
                    return nest(n - 1);
                } catch (e) {
                    if (n !== 11) throw e;
                    return e.stack;
                } finally {
                    ++unwound;
                    box.n += 100;
                }
            }
            const trace = nest(14);
            collect();
            [unwound, kept.map(f => f()).join(), trace].join("|");
        "#, "unwind.js").unwrap();
        let fuel = rt.last_ops_used();
        if native { assert!(jit.stats().jit_calls > 0); }
        (rt.to_rust_string(result).unwrap(), fuel)
    };
    let expected = run(false);
    assert!(expected.0.starts_with("15|114,113,112"), "{expected:?}");
    assert_eq!(run(true), expected);
}

#[test]
fn partial_object_batches_charge_only_published_objects() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function Four(a,b,c,d) { this.a=a; this.b=b; this.c=c; this.d=d; }
        function run() {
            var sum = 0;
            for (var i=0; i<37; ++i) {
                var p = new Four(i,i+1,i+2,i+3);
                var o = {x:p.a+p.b, y:p.c+p.d};
                sum += o.x + o.y;
            }
            return sum;
        }
    "#, "batch.js").unwrap();
    let run = rt.get_global("run").as_obj().unwrap();
    let call = |rt: &mut JsRuntime| {
        let value = rt.call_function(run, JsValue::UNDEFINED, &[], None).unwrap();
        assert_eq!(value.as_int(), Some(37 * (4 * 18 + 6)));
        rt.last_ops_used()
    };
    let fuel = call(&mut rt);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt), fuel);
    for _ in 0..2 {
        let before = rt.heap_stats();
        let calls = jit.stats().jit_calls;
        assert_eq!(call(&mut rt), fuel);
        assert!(jit.stats().jit_calls > calls);
        let after = rt.heap_stats();
        assert_eq!(after.gc_runs, before.gc_runs);
        assert_eq!(after.objects - before.objects, 74);
        assert_eq!(after.allocated_bytes - before.allocated_bytes, 74 * size_of::<Option<makepad_js::object::JsObject>>());
        rt.collect_garbage(None);
        assert_eq!(call(&mut rt), fuel);
    }
}

#[test]
fn declined_entry_allocates_one_receiver_and_array_checks_its_prototype() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function C(x) { this.x=x; }
            C.extra = 1;
            function build() { return new C(1); }
            function empty() { return new Array(); }
        "#, "entry.js").unwrap();
        let build = rt.get_global("build").as_obj().unwrap();
        let empty = rt.get_global("empty").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        for _ in 0..4 {
            rt.call_function(build, JsValue::UNDEFINED, &[], None).unwrap();
            rt.call_function(empty, JsValue::UNDEFINED, &[], None).unwrap();
        }
        rt.with_context(None, |cx| {
            let proto = cx.vm.new_object();
            cx.vm.define_value(cx.vm.realm.array_ctor, makepad_js::Atom::PROTOTYPE, JsValue::from_obj(proto), makepad_js::PropFlags::NONE);
            Ok(())
        }).unwrap();
        let value = rt.eval("Object.getPrototypeOf(empty()) === Array.prototype", "check.js").unwrap();
        assert_eq!(value.as_bool(), Some(true));
        // The constructor entry polls after the caller consumes one unit.
        rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK + 2, ..rt.budget() });
        let before = rt.heap_stats();
        assert!(rt.call_function(build, JsValue::UNDEFINED, &[], None).unwrap().is_object());
        let after = rt.heap_stats();
        assert_eq!(after.gc_runs, before.gc_runs);
        assert_eq!(after.objects, before.objects + 1);
        rt.last_ops_used()
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn forwarded_batches_recheck_targets_defaults_and_fuel() {
    let run = |native, fuel| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Wrap() { this.init.apply(this, arguments); }
            function init(x) { if (!x) x = 0; this.x = x; }
            Wrap.prototype = {init};
            function build(x) { return new Wrap(x).x; }
            var sum = 0;
            function drive() {
                for (var i=0; i<57; i++) sum += build(i);
                sum += build(NaN) + build(false) + build(-0);
                if (1 / build(-0) < 0) sum = -1;
                Wrap.prototype.init = function(x){this.x = x + 7};
                sum += build(10);
                Wrap.prototype.init = init;
                for (var i=0; i<29; i++) sum += build(i);
                init.apply = function(o){o.x = 13};
                return sum += build(3);
            }
        "#, "forward.js").unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let drive = rt.get_global("drive").as_obj().unwrap();
        rt.set_budget(JsBudget { ops_remaining: fuel, ..rt.budget() });
        let value = rt.call_function(drive, JsValue::UNDEFINED, &[], None);
        let used = rt.last_ops_used();
        rt.set_budget(JsBudget::default());
        (value.is_ok(), used, rt.get_global("sum").as_int())
    };
    for fuel in [4095, 65, 66, 67] {
        let reference = run(false, fuel);
        if fuel == 4095 { assert_eq!(reference.2, Some(2032)); }
        assert_eq!(run(true, fuel), reference);
    }
}

#[test]
fn warmed_data_and_builtin_sites_observe_replacements() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let jit = Arc::new(RelaxJsJit::with_threshold(8));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            function Base(x) { this.x = x; }
            function Child(x) { Child.sup.call(this,x); }
            Child.sup = Base;
            function build(x) { return new Child(x); }
            function bump(o) { o.x = o.x + 1; return o.x; }
            function empty(C) { return new C(); }
            function test() {
                var sum = 0, backing = 0;
                for (var i=0; i<48; i++) sum += bump(build(i)) + empty(Array).length;
                var o = build(1);
                Object.defineProperty(o, 'x', {
                    get() { return backing + 2; },
                    set(v) { backing = v * 3; }
                });
                Base.call = function(o,x) { o.x = x + 5; };
                return [sum, bump(o), backing, build(2).x, empty(function(){this.length=8}).length].join();
            }
            test();
        "#, "warmed.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        (rt.to_rust_string(value).unwrap(), rt.last_ops_used())
    };
    let reference = run(false);
    assert_eq!(reference.0, "1176,11,9,7,8");
    assert_eq!(run(true), reference);
}

#[test]
fn direct_and_forwarded_construction_recheck_methods_prototypes_and_polls() {
    let run = |native, fuel, stress| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let visit = rt.register_native_fn("visit", 1, |cx, _, args| {
            if args[0].as_int() == Some(15) { cx.collect_garbage(); }
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("visit", JsValue::from_obj(visit));
        rt.eval(r#"
            function Pair(x,y) { this.x = x; this.y = y; }
            function Wrapper() { this.init.apply(this, arguments); }
            function Forward() { this.init.apply(this, arguments); }
            Forward.prototype = {init: Pair};
            function initialize(x,y) { this.x = x; this.y = y || 9; }
            Wrapper.prototype = {init: initialize};
            function create(C,x,y) { return new C(x,y); }
            var trace = [];
            function drive() {
                for (let i=0; i<20; ++i) {
                    const a = create(Pair,i,i), b = create(Wrapper,i,0);
                    trace.push(a.x + b.y);
                }
                for (let i=0; i<20; ++i) {
                    visit(i);
                    trace.push(create(Forward,i,i+1).y);
                }
                const apply = Function.prototype.apply;
                Function.prototype.apply = function(o){o.y=21};
                trace.push(create(Forward,1,2).y, create(Wrapper,1,2).y);
                Function.prototype.apply = apply;
                Wrapper.prototype.init = function(v){this.y=v+1;return {y:0}};
                trace.push(create(Wrapper,22,2).y);
                Pair.prototype = {set x(v){trace.push('x'+v);this.z=v;}};
                const v = create(Pair,25,26);
                trace.push(v.z, v.y, Object.hasOwn(v,'x'));
                return trace.join();
            }
        "#, "construct.js").unwrap();
        let drive = rt.get_global("drive").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        rt.set_stress_gc(stress);
        rt.set_budget(JsBudget { ops_remaining: fuel, ..rt.budget() });
        let result = rt.call_function(drive, JsValue::UNDEFINED, &[], None);
        let used = rt.last_ops_used();
        rt.set_budget(JsBudget::default());
        let trace = rt.get_global("trace");
        (result.is_ok(), used, rt.to_rust_string(trace).unwrap())
    };
    for (fuel, stress) in [(4095, false), (58, false), (4095, true)] {
        let expected = run(false, fuel, stress);
        assert_eq!(expected.0, fuel == 4095);
        if expected.0 { assert!(expected.2.ends_with("19,20,21,21,23,x25,25,26,false")); }
        assert_eq!(run(true, fuel, stress), expected);
    }
}

#[test]
fn inlined_field_methods_miss_before_coercion_or_throw() {
    use makepad_js::jit::JitFieldOp;
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function read(){return this.x}
            function step(i){return (this.x + i) & 255}
            function odd(){return (this.x & 1) !== 0}
            var obj = {x: 2147483647, read, step, odd};
            function use(o,i){return [o.read(),o.step(i),o.odd()].join()}
            function drive(){
                let sum = '';
                for (let i=0;i<8;i++) sum = use(obj,i);
                obj.x = '2';
                sum += ':' + use(obj,3);
                obj.read = function(){return 11};
                obj.step = function(i){return i*5};
                sum += ':' + use(obj,7);
                Object.defineProperty(obj,'x',{get(){throw Error('field')}});
                try { use(obj,9) } catch (e) { sum += ':' + e.stack }
                return sum;
            }
        "#, "method.js").unwrap();
        let f = rt.get_global("drive").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        let fuel = rt.last_ops_used();
        if native {
            for (name, op) in [("read", JitFieldOp::Read), ("step", JitFieldOp::AddMasked), ("odd", JitFieldOp::IsNonzero)] {
                let v = rt.get_global(name);
                rt.with_context(None, |cx| {
                    assert_eq!(cx.vm.jit_callee(v).unwrap().field_op, op);
                    Ok(())
                }).unwrap();
            }
        }
        (rt.to_rust_string(result).unwrap(), fuel)
    };
    let expected = run(false);
    assert!(expected.0.starts_with("2147483647,6,true:2,23,false:11,35,false:"));
    assert_eq!(run(true), expected);
}

#[test]
fn inlined_array_fields_recheck_methods_elements_and_length() {
    use makepad_js::jit::JitArrayOp;
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function size(){ return this.items.length }
            function at(i){ return this.items[i] }
            var proto = {size, at}, o = Object.create(proto), hits = 0;
            o.items = [3, 5];
            function pair(o, i) { return o.size() * 100 + o.at(i) }
            pair(o, 0);
            function drive() {
                let result = 0;
                for (let i=0; i<10; i++) result += pair(o, i&1);
                o.items.push(11);
                result += pair(o, 2);
                Object.defineProperty(o.items, 0, {get(){ hits++; return 7 }});
                result += pair(o, 0);
                o.items = {length: 4, '-1': 13};
                result += pair(o, -1);
                proto.size = function(){ return 6 };
                proto.at = function(i){ return i+2 };
                return [result, hits, pair(o, 1)].join();
            }
        "#, "array-field.js").unwrap();
        let f = rt.get_global("drive").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        let fuel = rt.last_ops_used();
        if native {
            for (name, op) in [("size", JitArrayOp::Length), ("at", JitArrayOp::Indexed)] {
                let v = rt.get_global(name);
                rt.with_context(None, |cx| {
                    assert_eq!(cx.vm.jit_callee_plan(v).unwrap().1, op);
                    Ok(())
                }).unwrap();
            }
        }
        (rt.to_rust_string(result).unwrap(), fuel)
    };
    let expected = run(false);
    assert_eq!(expected.0, "3071,1,603");
    assert_eq!(run(true), expected);
}

#[test]
fn nested_field_calls_recheck_globals_targets_and_entry_counts() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var mode = {x: 1}, reads = 0;
            function select() { return this.x == mode.x ? this.y : this.z }
            function lookup(i) { return this.data[i] }
            function relay(i) { return this.item.lookup(i) }
            var holder = {select, relay}, inner = {lookup};
            var o = Object.create(holder);
            o.x = 1; o.y = 5; o.z = 8; o.item = Object.create(inner);
            o.item.data = [1,2];
            function pair(o, i) { return o.select() * 10 + o.relay(i) }
            pair(o, 0);
            function drive() {
                var sum = 0;
                for (var i = 0; i < 10; ++i) sum += pair(o, i & 1);
                mode.x = 2;
                sum += pair(o, 1);
                inner.lookup = function(i){ return i+4 };
                sum += pair(o, 0);
                Object.defineProperty(mode, "x", {get() { ++reads; return 1 }});
                sum += pair(o, 1);
                holder.select = function(){ throw reads };
                try { pair(o, 0) } catch (e) { return [sum,e].join() }
            }
        "#, "nested-field.js").unwrap();
        let f = rt.get_global("drive").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let result = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let fuel = rt.last_ops_used();
        (rt.to_rust_string(result).unwrap(), fuel)
    };
    let expected = run(false);
    assert_eq!(expected.0, "736,1");
    assert_eq!(run(true), expected);
}

#[test]
fn newly_created_closures_use_their_own_cells_on_first_call() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function make(k) { return function(x) { return k += x; }; }
        function drive() {
            let f = make(0), total = 0;
            for (let i = 0; i < 80; i++) {
                let g = make(i);
                total += g(2) + f(3);
                f = g;
            }
            return total;
        }
    "#, "fresh.js").unwrap();
    let f = rt.get_global("drive").as_obj().unwrap();
    let call = |rt: &mut JsRuntime| {
        rt.set_budget(JsBudget { ops_remaining: 4095, ..rt.budget() });
        let value = rt.call_function(f, JsValue::UNDEFINED, &[], None).unwrap();
        (value, rt.last_ops_used())
    };
    let expected = call(&mut rt);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    assert_eq!(call(&mut rt), expected);
    let before = jit.stats().jit_calls;
    assert_eq!(call(&mut rt), expected);
    assert_eq!(jit.stats().jit_calls - before, 1);
    rt.collect_garbage(None);
    assert_eq!(call(&mut rt), expected);
}

#[test]
fn returned_objects_live_across_collection_and_guard_exits() {
    let run = |native| {
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        rt.eval(r#"
            var effects=0, coerced=0;
            function make(n) {
                ++effects;
                if (n >= 0) return n;
                return {n, valueOf(){ ++coerced; gc(); return -this.n; }};
            }
            function retain(n) { let obj=make(n); gc(); return obj.n+42; }
            function add(n) { return make(n)+5; }
        "#, "objects.js").unwrap();
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut results = Vec::new();
        for (name, train, arg, expected) in [("retain", -5, -3, 39), ("add", 7, -9, 14)] {
            let f = rt.get_global(name).as_obj().unwrap();
            let entries = jit.stats().tier2_entries;
            for _ in 0..4 {
                rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
                rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(train)], None).unwrap();
            }
            if native { assert!(jit.stats().tier2_entries > entries, "{name} {:?}", jit.stats()); }
            let deopts = jit.stats().tier2_deopts;
            let v = rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_i32(arg)], None).unwrap();
            assert_eq!(v.as_int(), Some(expected));
            if native && name == "add" { assert!(jit.stats().tier2_deopts > deopts, "{:?}", jit.stats()); }
            results.push(rt.last_ops_used());
        }
        assert_eq!(rt.get_global("effects").as_int(), Some(10));
        assert_eq!(rt.get_global("coerced").as_int(), Some(1));
        results
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn returned_booleans_compare_strictly_across_native_calls() {
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        var calls=0, trap={ valueOf(){ throw 1; }, toString(){ throw 2; } };
        function read(v) { ++calls; return v; }
        var values=[false,true,-0,1,NaN,'true',0n,null,trap,new Boolean(false)];
        function test(i, n) {
            let x=read(values[i]), flag=(n|0)!==0, mask=flag===x ? 1 : 0;
            if (x !== false) mask |= 2;
            if (true === x) mask |= 4;
            return mask;
        }
    "#, "strict.js").unwrap();
    let test = rt.get_global("test").as_obj().unwrap();
    rt.set_jit_backend(Some(jit.clone()));
    for i in [3, 5, 6, 8, 2, 1, 0, 4, 7, 9] {
        for n in 0..=1 {
            rt.set_budget(JsBudget { ops_remaining: makepad_js::jit::POLL_MASK+1, ..rt.budget() });
            let args = [JsValue::from_i32(i), JsValue::from_i32(n)];
            let v = rt.call_function(test, JsValue::UNDEFINED, &args, None).unwrap();
            let expected = match i { 0 => 1-n, 1 => 6+n, _ => 2 };
            assert_eq!(v.as_int(), Some(expected), "{i} {n}");
        }
    }
    assert_eq!(rt.get_global("calls").as_int(), Some(20));
    assert!(jit.stats().tier2_entries > 0, "{:?}", jit.stats());
}

#[test]
fn native_and_forwarded_searches_keep_protocols_and_scan_fuel() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            "use strict";
            function search(x, y) { return x.includes(y); }
            function forward(f, obj, x) { return f.call(obj, x); }
            function add(x) { return this.k + x; }
            function plain() { return this === undefined; }
            function empty(f) { return f.call(); }
            let a = Array(65).fill(0), s = new Set([NaN]), m = new Map([[0, 4]]);
            a[64] = NaN;
            let out = [];
            for (let i=0; i<6; i++) {
                out = [search(a, NaN), search(a, 2), search(a, -0), search([], 1),
                    search('a😀b', '😀'), search('😀', '\ud83d'), forward(s.has, s, NaN),
                    forward(m.has, m, -0), forward(add, {k: 8}, 3), empty(plain)];
            }
            let p = Object.create(Array.prototype), hits = 0;
            Object.defineProperty(p, 0, {get(){ hits++; return 7; }});
            delete a[0];
            Object.setPrototypeOf(a, p);
            out.push(search(a, 7), hits);
            try { search('abc', /a/); } catch (e) { out.push(e.name); }
            try { forward(s.has, {}, 2); } catch (e) { out.push(e.name); }
            let trap = new Proxy(add, {apply(f, receiver, args) { return receiver.k - args[0]; }});
            out.push(forward(trap, {k: 8}, 3));
            add.call = () => 42;
            a.includes = () => 'changed';
            out.push(forward(add, {}, 0), search(a, 7));
            out.join();
        "#, "search.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let fuel = rt.last_ops_used();
        (rt.to_rust_string(value).unwrap(), fuel)
    };
    let vm = run(false);
    assert_eq!(vm.0, "true,false,true,false,true,true,true,true,11,true,true,1,TypeError,TypeError,5,42,changed");
    assert_eq!(run(true), vm);
}

#[test]
fn strict_tail_transfer_closes_escaping_cells_before_reusing_registers() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        "use strict";
        var saved;
        function take(arg) { return arg * 2; }
        function give(n) { saved = () => n; n++; return take(n + 3); }
    "#, "cells.js").unwrap();
    let give = rt.get_global("give").as_obj().unwrap();
    let run = |rt: &mut JsRuntime, n| {
        rt.set_budget(JsBudget { max_call_depth: 1, ops_remaining: 4095, ..rt.budget() });
        let result = rt.call_function(give, JsValue::UNDEFINED, &[JsValue::from_i32(n)], None).unwrap();
        assert_eq!(result.as_int(), Some((n + 4) * 2));
        assert_eq!(rt.last_ops_used(), 2);
    };
    run(&mut rt, 10);
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    run(&mut rt, 20);
    run(&mut rt, 30);
    let before = jit.stats().jit_calls;
    run(&mut rt, 40);
    assert_eq!(jit.stats().jit_calls - before, 1);
    rt.collect_garbage(None);
    let saved = rt.get_global("saved").as_obj().unwrap();
    assert_eq!(rt.call_function(saved, JsValue::UNDEFINED, &[], None).unwrap().as_int(), Some(41));
}

#[test]
fn polymorphic_native_tail_methods_recheck_the_live_callable() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            "use strict";
            function test(x) { return x.has(1); }
            var m = new Map([[1, 0]]), s = new Set([0]);
            test(m); test(s);
        "#, "collections.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let v = rt.eval(r#"
            let out = [test(s), test(m)];
            Map.prototype.has = function(k) { return this.get(k); };
            out.push(test(m));
            Set.prototype.has = Map.prototype.get;
            try { test(s); } catch (e) { out.push(e.name); }
            out.join();
        "#, "replace.js").unwrap();
        let fuel = rt.last_ops_used();
        if native { assert!(jit.stats().jit_calls > 0); }
        (rt.to_rust_string(v).unwrap(), fuel)
    };
    let vm = run(false);
    assert_eq!(vm.0, "false,true,0,TypeError");
    assert_eq!(run(true), vm);
}
