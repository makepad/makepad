#![forbid(unsafe_code)]
use makepad_js::jit::{JitAccess, JIT_IC_WAYS};
use makepad_js::{JsRuntime, JsValue};
use makepad_web_js_jit::RelaxJsJit;
use std::sync::Arc;

#[test]
fn own_and_inherited_sites_keep_four_receivers_inline() {
    let mut rt = JsRuntime::new();
    rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1))));
    rt.eval(r#"
        function read(o) { return o.x; }
        var a = {x: 1}, b = Object.create({x: 2});
        var c = {a: 0, b: 0, c: 0, d: 0, x: 3}, d = {padding: 0, x: 4};
    "#, "objects.js").unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    let objects = ["a", "b", "c", "d"].map(|name| rt.get_global(name));
    for _ in 0..4 {
        for (i, object) in objects.iter().enumerate() {
            let v = rt.call_function(read, JsValue::UNDEFINED, &[*object], None).unwrap();
            assert_eq!(v.as_int(), Some(i as i32 + 1));
        }
    }
    rt.with_context(None, |cx| {
        let f = cx.vm.closure_func(read).unwrap();
        let rows = cx.vm.jit_mono_ics(f);
        assert_eq!(JIT_IC_WAYS, 4);
        assert_eq!(rows.len(), JIT_IC_WAYS);
        assert_eq!((rows[0].access, rows[1].access), (JitAccess::Own, JitAccess::Inherited));
        assert_eq!((rows[2].access, rows[3].access), (JitAccess::Overflow, JitAccess::Own));
        let atom = cx.vm.atoms.lookup("x").unwrap();
        assert!(rows.iter().all(|row| row.next == atom.0));
        Ok(())
    }).unwrap();
}

#[test]
fn instanceof_counts_the_object_just_allocated_by_native_code() {
    use makepad_js::{BudgetLimit, JsException};
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    let tight = rt.register_native_fn("tight", 0, |cx, _, _| {
        // The embedder lowered the limit without requesting a collection.
        // A prototype walk must see the charge for the next object.
        cx.vm.budget.max_heap_bytes = cx.vm.heap.stats().allocated_bytes;
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("tight", JsValue::from_obj(tight));
    rt.eval("function C() {} function check(C) { tight(); return {} instanceof C; } C.prototype", "budget.js").unwrap();
    let check = rt.get_global("check").as_obj().unwrap();
    let ctor = rt.get_global("C");
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let result = rt.call_function(check, JsValue::UNDEFINED, &[ctor], None);
    assert!(jit.stats().jit_calls > 0);
    assert_eq!(result, Err(JsException::BudgetExceeded));
    assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Heap));
}

#[test]
fn field_pairs_forget_values_after_reentry_and_receiver_changes() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function mix(o, n) { return o.x * n + o.y; }
        function replace(o, other) { let x=o.x; o=other; return x+o.y; }
        var o={x:2, y:3}, other={x:11, y:13};
        mix(o,1); replace(o,o);
    "#, "field-pair.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let result = rt.eval(r#"
        for (let i=0; i<10; i++) mix(o,i);
        var a=mix(o,{valueOf() { o.y=7; return 5; }});
        var b=replace(o,other), hits=0;
        Object.defineProperty(o, 'y', { get(){ hits++; return 19; } });
        var c=mix(o,2);
        [a,b,c,hits].join();
    "#, "field-pair-run.js").unwrap();
    assert_eq!(rt.to_rust_string(result).unwrap(), "17,15,23,1");
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn cold_property_sites_can_become_hot_after_warmup() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.eval(r#"
        function use(o, n) {
            if (!n) return 0;
            o.value = n;
            return o.read() + o.value;
        }
        var obj={value:0, read(){ return this.value * 2; }};
    "#, "cold.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(4));
    rt.set_jit_backend(Some(jit.clone()));
    let value = rt.eval(r#"
        for (let i=0; i<10; i++) use(obj, 0);
        var a=use(obj,3), b=use(obj,5), hits=0, last;
        Object.defineProperty(obj, 'value', {
            get(){ hits++; return last; }, set(n){ last=n+1; }
        });
        var c=use(obj,7);
        [a,b,c,hits].join();
    "#, "warm.js").unwrap();
    assert_eq!(rt.to_rust_string(value).unwrap(), "9,15,24,2");
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn computed_keys_and_in_preserve_getters_and_exotic_lookups() {
    for native in [false, true] {
        let mut rt = JsRuntime::new();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.eval(r#"
            function read(o, k) { return k in o ? o[k] : -1; }
            var base = { x: 2, '\ud800': 11, '\ufffd': 12 }, child = Object.create(base);
            var x = 'x', log = '', sym = Symbol();
            child[sym] = 9;
        "#, "computed.js").unwrap();
        let obj = rt.get_global("child");
        let key = rt.get_global("x");
        rt.with_context(None, |cx| {
            assert_eq!(cx.vm.jit_fast_in(key, obj), Some(JsValue::TRUE));
            assert_eq!(cx.vm.jit_fast_get_elem(obj, key), Some(JsValue::from_i32(2)));
            Ok(())
        }).unwrap();
        let result = rt.eval(r#"
            const out = [read(child, x), read(child, sym), read(child, '\ud800'), read(child, '\ufffd')];
            delete base.x;
            out.push(read(child, x));
            Object.defineProperty(base, x, { get() { log += 'g'; return this[sym]; } });
            out.push(read(child, x));
            Object.setPrototypeOf(child, new Proxy({}, {
                has() { log += 'h'; return true; }, get() { log += 'r'; return 7; }
            }));
            out.push(read(child, { toString() { log += 'k'; return x; } }));
            out.push(read([4], 'length'), read(Object.create([5]), '0'), read(new Uint8Array([6]), '0'));
            try { read(1, { toString() { log += 'bad'; } }); } catch (e) { out.push(e instanceof TypeError); }
            out.concat(log).join()
        "#, "lookups.js").unwrap();
        assert_eq!(rt.to_rust_string(result).unwrap(), "2,9,11,12,-1,9,7,1,5,6,true,gkhkr");
        if native { assert!(jit.stats().jit_calls > 0); }
    }
}

#[test]
fn computed_writes_keep_warmed_global_and_inherited_values_live() {
    for native in [false, true] {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            var globalCell = {n:1}, proto = {field:{n:2}}, child = Object.create(proto);
            function read() { return globalCell.n * 10 + child.field.n; }
            function write(o, key, value) { o[key] = {n:value}; }
            const start = "abcdefghijklmnopqrstuvwxyz", suffix = "0123456789";
            proto.abcdefghijklmnopqrstuvwxyz0123456789 = {n:0};
            read();
        "#, "warm.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        rt.collect_garbage(None);
        let value = rt.eval(r#"
            var out = [read(), read()];
            write(globalThis, "globalCell", 3);
            write(proto, "field", 4);
            write(proto, start + suffix, 5);
            out.push(read(), child[start + suffix].n);
            out.join();
        "#, "write.js").unwrap();
        assert_eq!(rt.to_rust_string(value).unwrap(), "12,12,34,5");
        rt.collect_garbage(None);
        assert_eq!(rt.eval("read() + child[start + suffix].n", "read.js").unwrap().as_int(), Some(39));
        if native { assert!(jit.stats().jit_calls > 0); }
    }
}

#[test]
fn computed_deletion_observes_coercions_and_descriptor_changes() {
    for native in [false, true] {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            function remove(o, k) { return delete o[k]; }
            function strict(o, k) { 'use strict'; return delete o[k]; }
            function consume(o) {
                let keys = '';
                for (const k in o) {
                    if (k === 'a') delete o['sk' + 'ip'];
                    keys += k;
                    o[k] += 1;
                    if (!strict(o, k)) throw 0;
                }
                return keys;
            }
            let log = '', sym = Symbol(), result = [];
            for (let i=0; i<4; i++) {
                const o = {a:1, skip:0, b:2, c:3, [sym]:4};
                Object.defineProperty(o, 'hidden', {value:10});
                result.push(consume(o), o[sym], remove(o, 'hidden'));
                try { strict(o, 'hidden'); } catch (e) { result.push(e instanceof TypeError); }
            }
            const p = new Proxy({}, {deleteProperty(t,k) { log += k; return false; }});
            result.push(remove(p, {toString() { log += 'k'; return 'p'; }}));
            const proto = {x: 7}, fixed = Object.create(proto);
            result.push(fixed.x, strict(proto, 'x'), fixed.x, log);
            result.join();
        "#, "delete.js").unwrap();
        let expected = "abc,4,false,true,".repeat(4) + "false,7,true,,kp";
        assert_eq!(rt.to_rust_string(value).unwrap(), expected);
        if native { assert!(jit.stats().jit_calls > 0); }
    }
}

#[test]
fn warmed_absence_uses_the_live_vm_site_across_descriptor_changes() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        function read(o) { return o.x; }
        var proto = {}, obj = Object.create(proto), hits = 0;
        obj.n = 11;
    "#, "absent.js").unwrap();
    let read = rt.get_global("read").as_obj().unwrap();
    let obj = rt.get_global("obj");
    let call = |rt: &mut JsRuntime| rt.call_function(read, JsValue::UNDEFINED, &[obj], None).unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(3));
    rt.set_jit_backend(Some(jit.clone()));
    for _ in 0..4 { assert_eq!(call(&mut rt), JsValue::UNDEFINED); }
    assert!(jit.stats().jit_calls > 0);
    rt.eval("obj.x = 7", "own.js").unwrap();
    for _ in 0..3 { assert_eq!(call(&mut rt).as_int(), Some(7)); }
    rt.with_context(None, |cx| {
        let func = cx.vm.closure_func(read).unwrap();
        let rows = cx.vm.jit_mono_ics(func);
        assert_eq!(rows.len(), JIT_IC_WAYS);
        assert!(rows.iter().all(|row| row.access == JitAccess::Empty));
        Ok(())
    }).unwrap();
    rt.eval("delete obj.x; Object.defineProperty(proto, 'x', {get() { return this.n + ++hits; }})", "getter.js").unwrap();
    assert_eq!(call(&mut rt).as_int(), Some(12));
    assert_eq!(call(&mut rt).as_int(), Some(13));
}

#[test]
fn warmed_inherited_method_preserves_receiver_across_descriptor_changes() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        function read(o) { return o.f(); }
        var proto={ f() { return this.x; } }, o=Object.create(proto);
        o.x=5;
        read(o);
    "#, "warm.js").unwrap();
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    let value = rt.eval(r#"
        var a=read(o);
        proto.f=function() { return this.x+1; };
        var b=read(o);
        Object.defineProperty(proto,'f',{get() {
            this.x+=2;
            return function() { return this.x; };
        }});
        a*100+b*10+read(o)
    "#, "change.js").unwrap();
    assert_eq!(value.as_int(), Some(567));
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn shared_machine_code_probes_each_sites_own_atom_on_the_fifth_shape() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        function left(o) { return o.x; }
        function right(o) { return o.y; }
        var a = {x: 1, y: 11}, b = {b: 0, x: 2, y: 12}, c = {c: 0, x: 3, y: 13};
        var d = {d: 0, x: 4, y: 14}, e = {e: 0, x: 5, y: 15};
    "#, "names.js").unwrap();
    let objects = ["a", "b", "c", "d", "e"].map(|name| rt.get_global(name));
    let jit = Arc::new(RelaxJsJit::with_threshold(1));
    rt.set_jit_backend(Some(jit.clone()));
    for (name, first) in [("left", 1), ("right", 11), ("left", 1)] {
        let f = rt.get_global(name).as_obj().unwrap();
        for _ in 0..3 {
            for (i, object) in objects.iter().enumerate() {
                let v = rt.call_function(f, JsValue::UNDEFINED, &[*object], None).unwrap();
                assert_eq!(v.as_int(), Some(first + i as i32));
            }
        }
    }
    assert_eq!(jit.stats().shared_entries, 1);
}

#[test]
fn global_writes_reacquire_the_barrier_after_collection_and_growth() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let result = rt.eval(r#"
            globalThis.selected = null;
            let lexical = 0;
            function publish(value) { selected = value; lexical = value.n; }
            function drive() {
                let sum = 0;
                for (let i=0; i<16; i++) {
                    publish({n:i});
                    if ((i & 3) === 0) gc();
                    sum += selected.n + lexical;
                }
                for (let i=0; i<512; i++) globalThis['item' + i] = i;
                publish({n:101});
                gc();
                sum += selected.n;
                Object.defineProperty(globalThis, 'selected', {
                    set(v) { sum += v.n; }, get() { return {n:211}; }
                });
                publish({n:307});
                return [sum, selected.n, lexical].join();
            }
            drive()
        "#, "global.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        (rt.to_rust_string(result).unwrap(), rt.last_ops_used())
    };
    let expected = run(false);
    assert_eq!(expected.0, "648,211,307");
    assert_eq!(run(true), expected);
}

#[test]
fn shared_methods_survive_mutation_collection_and_global_growth() {
    fn run(native: bool) -> (JsValue, u64) {
        let mut rt = JsRuntime::new();
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            var offset = 1;
            let scale = 2;
            let proto = { add() { return this.x + offset; } };
            let objects = [];
            for (let i=0; i<20; ++i) {
                let item = Object.create(proto);
                item['k' + i] = 0;
                item.x = i;
                objects.push(item);
            }
            function sum() {
                let total = 0;
                for (let i=0; i<objects.length; ++i) total += objects[i].add() * scale;
                return total;
            }
            let check = sum() + sum() + sum();
            for (let i=0; i<512; ++i) globalThis['slot' + i] = i;
            gc();
            offset = 3;
            scale = 4;
            check += sum();
            Object.defineProperty(proto, 'add', { get() {
                return function() { return this.x - offset; };
            }});
            check + sum()
        "#, "shared.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        (value, rt.last_ops_used())
    }
    let reference = run(false);
    assert_eq!(reference.0.as_int(), Some(2780));
    assert_eq!(run(true), reference);
}

#[test]
fn global_reads_follow_callback_growth_removal_and_alias_stores() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            var marker=7, hits=0;
            let scale=2;
            globalThis.cell=4;
            const source={get x(){
                if (++hits===31) {
                    for(let i=0;i<512;++i) globalThis["pad"+i]=i;
                    delete globalThis.cell;
                    globalThis.cell=19;
                    scale=3;
                    gc();
                }
                marker+=2;
                return cell;
            }};
            function read(a) {
                let left=marker+cell;
                let mid=source.x;
                a.marker=marker+1;
                return left+mid+scale*marker+cell;
            }
            let s=0;
            for(let i=0;i<70;++i) s+=read(globalThis);
            s
        "#, "global.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        (value, rt.last_ops_used())
    };
    let expected = run(false);
    assert_eq!(expected.0.as_int(), Some(32590));
    assert_eq!(run(true), expected);
}

#[test]
fn prototype_accessors_reread_the_pair_and_survive_reentry() {
    exercise_accessors(1);
}

#[test]
fn profiled_accessors_recheck_the_receiver_and_holder_after_reentry() {
    exercise_accessors(4);
}

fn exercise_accessors(threshold: u32) {
    use makepad_js::{HostClassDef, JsException, ObjectKind, PropFlags};
    let mut rt = JsRuntime::new();
    let class = rt.register_host_class(HostClassDef { name: "Node".into() });
    let (holder, node) = rt.with_context(None, |cx| {
        let p = cx.vm.new_object();
        let k = cx.vm.atoms.intern("value");
        let get = cx.vm.new_native_fn("read", 0, |cx, receiver, _| {
            Ok(cx.vm.host_internal(receiver.as_obj().unwrap()).unwrap()[0])
        }, false);
        let set = cx.vm.new_native_fn("write", 1, |cx, receiver, args| {
            cx.vm.host_internal_mut(receiver.as_obj().unwrap()).unwrap()[0] = args[0];
            Ok(JsValue::UNDEFINED)
        }, false);
        cx.vm.define_accessor(p, k, get, true, PropFlags::HIDDEN);
        cx.vm.define_accessor(p, k, set, false, PropFlags::HIDDEN);
        let middle = cx.vm.alloc_object(Some(p), ObjectKind::Ordinary);
        Ok((p, cx.vm.alloc_host_object(Some(middle), class, 0, vec![JsValue::ZERO])))
    }).unwrap();
    rt.set_global("node", JsValue::from_obj(node));
    rt.set_global("holder", JsValue::from_obj(holder));
    rt.eval(r#"
        function access(o, x) {
            try { o.value = x; return o.value; }
            catch (e) { return e + 1; }
        }
    "#, "access.js").unwrap();
    let f = rt.get_global("access").as_obj().unwrap();
    rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(threshold))));
    let call = |rt: &mut JsRuntime, i| {
        rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_obj(node), JsValue::from_i32(i)], None).unwrap().as_int().unwrap()
    };
    for i in 1..8 { assert_eq!(call(&mut rt, i), i); }
    rt.with_context(None, |cx| {
        let rows = cx.vm.jit_mono_ics(cx.vm.closure_func(f).unwrap());
        let pair = |kind| {
            let row = rows.iter().find(|r| r.access == kind && r.epoch == cx.vm.jit_proto_epoch()).unwrap();
            JsValue::from_jit_bits(row.slot).as_accessor().unwrap()
        };
        let id = pair(JitAccess::Getter);
        assert_eq!(id, pair(JitAccess::Setter));
        let mut current = cx.vm.heap.accessor(id);
        current.get = Some(cx.vm.new_native_fn("in place", 0, |_, _, _| Ok(JsValue::from_i32(57)), false));
        cx.vm.heap.set_accessor(id, current);
        Ok(())
    }).unwrap();
    assert_eq!(call(&mut rt, 7), 57);
    rt.eval(r#"
        const middle = Object.getPrototypeOf(node);
        Object.defineProperty(middle, 'value', {value: 66, configurable: true});
    "#, "shadow.js").unwrap();
    assert_eq!(call(&mut rt, 7), 66);
    rt.eval("delete middle.value", "reveal.js").unwrap();
    assert_eq!(call(&mut rt, 7), 57);
    rt.with_context(None, |cx| {
        let k = cx.vm.atoms.intern("value");
        let get = cx.vm.new_native_fn("replacement", 0, |cx, this, _| {
            let value = cx.vm.host_internal(this.as_obj().unwrap()).unwrap()[0];
            if value.as_int() == Some(13) {
                cx.collect_garbage();
                return Err(JsException::Thrown(value));
            }
            Ok(JsValue::from_i32(2 * value.as_int().unwrap()))
        }, false);
        cx.vm.define_accessor(holder, k, get, true, PropFlags::HIDDEN);
        Ok(())
    }).unwrap();
    for i in 8..17 { assert_eq!(call(&mut rt, i), if i == 13 { 14 } else { i * 2 }); }
    rt.eval(r#"
        Object.defineProperty(holder, 'value', {
            get() { return this.saved + 2; },
            set(v) { this.saved = v; }
        });
    "#, "change.js").unwrap();
    for i in 17..24 { assert_eq!(call(&mut rt, i), i + 2); }
    rt.eval("Object.setPrototypeOf(node, null)", "unlink.js").unwrap();
    assert_eq!(call(&mut rt, 42), 42);
}

#[test]
fn consecutive_callbacks_reread_the_global_and_resume_after_each_call() {
    use makepad_js::{HostClassDef, JsException, PropFlags};
    let mut rt = JsRuntime::new();
    let class = rt.register_host_class(HostClassDef { name: "Counter".into() });
    let (a, b) = rt.with_context(None, |cx| {
        let holder = cx.vm.new_object();
        let atom = cx.vm.atoms.intern("value");
        let get = cx.vm.new_native_fn("read", 0, |cx, receiver, _| {
            let value = cx.vm.host_internal(receiver.as_obj().unwrap()).unwrap()[0];
            if value.as_int() == Some(19) { return Err(JsException::Thrown(value)); }
            if value.as_int() == Some(21) { cx.vm.stack.reserve_len(cx.vm.stack.capacity() + 1); }
            Ok(value)
        }, false);
        let set = cx.vm.new_native_fn("write", 1, |cx, receiver, args| {
            let slots = cx.vm.host_internal_mut(receiver.as_obj().unwrap()).unwrap();
            slots[0] = args[0];
            slots[1] = JsValue::from_i32(slots[1].as_int().unwrap() + 1);
            if args[0].as_int() == Some(15) {
                let replacement = slots[2];
                let key = cx.vm.atoms.lookup("current").unwrap();
                cx.vm.define_value(cx.vm.global, key, replacement, PropFlags::DEFAULT);
            }
            Ok(JsValue::UNDEFINED)
        }, false);
        cx.vm.define_accessor(holder, atom, get, true, PropFlags::HIDDEN);
        cx.vm.define_accessor(holder, atom, set, false, PropFlags::HIDDEN);
        let b = cx.vm.alloc_host_object(Some(holder), class, 1, vec![JsValue::from_i32(91), JsValue::ZERO]);
        let a = cx.vm.alloc_host_object(Some(holder), class, 0, vec![JsValue::ZERO, JsValue::ZERO, JsValue::from_obj(b)]);
        Ok((a, b))
    }).unwrap();
    rt.set_global("original", JsValue::from_obj(a));
    rt.set_global("current", JsValue::from_obj(a));
    let jit = Arc::new(RelaxJsJit::with_threshold(3));
    rt.set_jit_backend(Some(jit.clone()));
    let sum = rt.eval(r#"
        function put(i) {
            try { current.value = i; return current.value; }
            catch (e) { return e + 1; }
        }
        let total = 0;
        for (let i=1; i<=32; ++i) total += put(i);
        total
    "#, "access.js").unwrap();
    assert_eq!(sum.as_int(), Some(528 - 15 + 91 + 1));
    assert!(jit.stats().jit_calls > 0);
    rt.with_context(None, |cx| {
        let writes = |id| cx.vm.host_internal(id).unwrap()[1].as_int().unwrap();
        assert_eq!((writes(a), writes(b)), (15, 17));
        Ok(())
    }).unwrap();
}

#[test]
fn accessors_respect_a_stack_limit_lowered_by_the_setter() {
    use makepad_js::{HostClassDef, PropFlags};
    let run = |native| {
        let mut rt = JsRuntime::new();
        let class = rt.register_host_class(HostClassDef { name: "Counter".into() });
        let node = rt.with_context(None, |cx| {
            let holder = cx.vm.new_object();
            let key = cx.vm.atoms.intern("value");
            let get = cx.vm.new_native_fn("read", 0, |_, _, _| Ok(JsValue::TRUE), false);
            let set = cx.vm.new_native_fn("write", 1, |cx, _, args| {
                if args[0] == JsValue::TRUE { cx.vm.budget.max_native_stack_bytes = 1; }
                Ok(JsValue::UNDEFINED)
            }, false);
            cx.vm.define_accessor(holder, key, get, true, PropFlags::HIDDEN);
            cx.vm.define_accessor(holder, key, set, false, PropFlags::HIDDEN);
            Ok(cx.vm.alloc_host_object(Some(holder), class, 0, Vec::new()))
        }).unwrap();
        rt.set_global("node", JsValue::from_obj(node));
        rt.eval("function f(o, tight) { try { o.value = tight; return o.value; } catch (e) { return false; } }", "stack.js").unwrap();
        let f = rt.get_global("f").as_obj().unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(3));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let mut call = |tight| rt.call_function(f, JsValue::UNDEFINED, &[JsValue::from_obj(node), tight], None).unwrap();
        for _ in 0..6 { assert_eq!(call(JsValue::FALSE), JsValue::TRUE); }
        if native { assert!(jit.stats().jit_calls > 0); }
        call(JsValue::TRUE)
    };
    assert_eq!(run(false), JsValue::FALSE);
    assert_eq!(run(true), JsValue::FALSE);
}

#[test]
fn native_getter_can_replace_its_callback_during_a_loop() {
    use makepad_js::{HostClassDef, PropFlags};
    let mut rt = JsRuntime::new();
    let jit = Arc::new(RelaxJsJit::with_threshold(3));
    rt.set_jit_backend(Some(jit.clone()));
    let class = rt.register_host_class(HostClassDef { name: "Counter".into() });
    let node = rt.with_context(None, |cx| {
        let holder = cx.vm.new_object();
        let atom = cx.vm.atoms.intern("value");
        let index = cx.vm.natives.len();
        let get = cx.vm.new_native_fn("read", 0, |cx, receiver, _| {
            let slots = cx.vm.host_internal_mut(receiver.as_obj().unwrap()).unwrap();
            let next = slots[1].as_int().unwrap() + 1;
            slots[1] = JsValue::from_i32(next);
            if next == 16 {
                let id = slots[0].as_int().unwrap() as usize;
                cx.vm.natives[id] = |_, _, _| Ok(JsValue::from_i32(97));
            }
            Ok(JsValue::from_i32(1))
        }, false);
        assert_eq!(cx.vm.natives.len(), index + 1);
        cx.vm.define_accessor(holder, atom, get, true, PropFlags::HIDDEN);
        Ok(cx.vm.alloc_host_object(Some(holder), class, 0, vec![JsValue::from_i32(index as i32), JsValue::ZERO]))
    }).unwrap();
    rt.set_global("node", JsValue::from_obj(node));
    let result = rt.eval(r#"
        function sum() {
            let n = 0;
            for (let i=0; i<32; ++i) n += node.value;
            return n;
        }
        sum()
    "#, "replace.js").unwrap();
    assert_eq!(result.as_int(), Some(16 * (1 + 97)));
    assert!(jit.stats().jit_calls > 0);
}

#[test]
fn nested_forwarded_construction_rechecks_each_lookup() {
    let run = |native, fuel, stress| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function Wrap() { this.init.apply(this, arguments); }
            function Part() { this.init.apply(this, arguments); }
            function build() { this.child = new ns.types.Part(5, 0, 7); }
            function fill(x,y,z) { this.x=x; this.y=y || 3; this.z=z }
            Wrap.prototype = {child:null, init:build};
            Part.prototype = {init:fill};
            var ns = {types:{Part}}, trace = [], count = 0;
            function make() { return new Wrap(); }
            function drive() {
                for (let i=0; i<32; ++i) count += make().child.y;
                let a = make(), b = make();
                trace.push(a.child !== b.child, a.child instanceof Part, a.child.x, a.child.z);
                fill.apply = function(o,args){ o.x = args[0] + 8 };
                trace.push(make().child.x);
                delete fill.apply;
                Part.prototype.init = function(){ this.x=19 };
                trace.push(make().child.x);
                ns.types.Part = function(){ this.x=23 };
                trace.push(make().child.x);
                Object.defineProperty(ns.types, 'Part', {get(){ trace.push('get'); return Part }});
                Object.defineProperty(Wrap.prototype, 'child', {set(v){ trace.push(v.x) }});
                make();
                Wrap.prototype.init = function(){ throw 29 };
                try { make() } catch(e) { trace.push(e) }
            }
        "#, "nested.js").unwrap();
        let drive = rt.get_global("drive").as_obj().unwrap();
        if native { rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1)))); }
        rt.set_stress_gc(stress);
        rt.set_budget(makepad_js::JsBudget { ops_remaining: fuel, ..rt.budget() });
        let result = rt.call_function(drive, JsValue::UNDEFINED, &[], None);
        let used = rt.last_ops_used();
        rt.set_budget(makepad_js::JsBudget::default());
        let trace = rt.get_global("trace");
        (result.is_ok(), used, rt.get_global("count").as_int(), rt.to_rust_string(trace).unwrap())
    };
    for (fuel, stress) in [(4095, false), (73, false), (4095, true)] {
        let reference = run(false, fuel, stress);
        if fuel == 4095 {
            assert!(reference.0);
            assert_eq!(reference.2, Some(96));
            assert_eq!(reference.3, "true,true,5,7,13,19,23,get,19,29");
        } else {
            assert!(!reference.0);
            assert_eq!(reference.1, fuel);
        }
        assert_eq!(run(true, fuel, stress), reference);
    }
}

#[test]
fn literal_growth_uses_live_slots_across_shape_and_prototype_changes() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        rt.eval(r#"
            function build(base, x) {
                return {__proto__: base, a:0, b:1, c:2, d:3, e:x, f:4, g:5, h:6, i:x, j:7, [x]:8};
            }
            var base = {set e(v) { throw v; }}, x = "k";
        "#, "literal.js").unwrap();
        let jit = Arc::new(RelaxJsJit::with_threshold(3));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let build = rt.get_global("build").as_obj().unwrap();
        let mut ops = Vec::new();
        for i in 0..8 {
            if i == 4 {
                rt.eval("Object.defineProperty(base, 'i', {value:0}); x='i'", "change.js").unwrap();
                rt.collect_garbage(None);
            }
            let args = [rt.get_global("base"), rt.get_global("x")];
            let out = rt.call_function(build, JsValue::UNDEFINED, &args, None).unwrap();
            ops.push(rt.last_ops_used());
            rt.with_context(None, |cx| {
                let e = cx.vm.new_string("e");
                assert_eq!(cx.vm.jit_fast_get_elem(out, e), Some(args[1]));
                assert_eq!(cx.vm.jit_fast_get_elem(out, args[1]).unwrap().as_int(), Some(8));
                Ok(())
            }).unwrap();
        }
        if native { assert!(jit.stats().jit_calls > 0); }
        ops
    };
    assert_eq!(run(true), run(false));
}

#[test]
fn transition_rows_stop_at_growth_and_recheck_inherited_setters() {
    let mut rt = JsRuntime::new();
    rt.set_lazy_functions(false);
    rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(1))));
    let count = rt.eval(r#"
        function Record(v) {
            this.a=1; this.b=2; this.c=3; this.d=4;
            this.e=v; this.f=v; this.g=v; this.h=v; this.i=v;
        }
        var records = [];
        function fill() {
            for (let i=0; i<80; ++i) records.push(new Record({x:i}));
            return records.length;
        }
        fill()
    "#, "records.js").unwrap();
    assert_eq!(count.as_int(), Some(80));
    let ctor = rt.get_global("Record").as_obj().unwrap();
    rt.with_context(None, |cx| {
        let f = cx.vm.closure_func(ctor).unwrap();
        let rows = cx.vm.jit_mono_ics(f);
        assert_eq!(rows.iter().filter(|row| row.access == JitAccess::Add).count(), 4);
        assert_eq!(rows.iter().filter(|row| row.access == JitAccess::AddOverflow).count(), 4);
        cx.collect_garbage();
        Ok(())
    }).unwrap();
    let result = rt.eval(r#"
        var ok = records.every((r,i) => r.e.x===i && r.h===r.e && r.i===r.f);
        delete records[0].b;
        delete records[0].f;
        Object.defineProperty(Record.prototype,'f',{set(v){ this.seen=v.x }});
        var r = new Record({x:128});
        ok && records[0].g.x===0 && records[0].i.x===0 &&
            !Object.hasOwn(r,'f') && r.seen===128 && r.h.x===128
    "#, "recheck.js").unwrap();
    assert_eq!(result.as_bool(), Some(true));
}

#[cfg(any(panic = "unwind", relax))]
#[test]
fn panic_in_profiled_setter_returns_through_native_frames() {
    let jit = Arc::new(RelaxJsJit::with_threshold(3));
    let mut rt = JsRuntime::new();
    let setter = rt.register_native_fn("write", 1, |_, _, args| {
        if args[0].as_int() == Some(13) { panic!("setter panic"); }
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("write", JsValue::from_obj(setter));
    rt.set_jit_backend(Some(jit.clone()));
    rt.eval(r#"
        const proto = Object.defineProperty({}, 'value', { set: write });
        const o = Object.create(proto);
        function put(v) { o.value = v; }
        for (let i=0; i<10; i++) put(i);
    "#, "warm.js").unwrap();
    let before = jit.stats().jit_calls;
    let put = rt.get_global("put").as_obj().unwrap();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = rt.call_function(put, JsValue::UNDEFINED, &[JsValue::from_i32(13)], None);
    })).unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"setter panic"));
    assert!(jit.stats().jit_calls > before);
    drop(rt);
    assert_eq!(jit.stats().live_code_mappings, 0);
}

#[test]
fn open_capture_pairs_and_fields_survive_stack_growth_then_close() {
    for (fields, access) in [("x:1", JitAccess::Own), ("a:0,b:0,c:0,d:0,x:1", JitAccess::Overflow)] {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        rt.eval(&format!("var obj = {{{fields}}};"), "object.js").unwrap();
        rt.set_jit_backend(Some(Arc::new(RelaxJsJit::with_threshold(2))));
        rt.eval(r#"
            function grow(n,a,b,c,d,e,f,g,h) {
                if (!n) { gc(); return 0; }
                return 1 + grow(n-1,1,2,3,4,5,6,7,8);
            }
            function skip() {}
            function make(o,a,b) {
                function read(change) {
                    let before = a + b + o.x;
                    change();
                    return before * 100 + (a + b + o.x);
                }
                read(skip);
                observed = read(() => { grow(48); a = 4; b = 5; o.x = 8; });
                return read;
            }
            var observed, read = make(obj,2,3);
        "#, "open.js").unwrap();
        assert_eq!(rt.get_global("observed").as_int(), Some(617));
        let read = rt.get_global("read").as_obj().unwrap();
        rt.with_context(None, |cx| {
            let func = cx.vm.closure_func(read).unwrap();
            assert!(cx.vm.jit_mono_ics(func).iter().any(|row| row.access == access));
            Ok(())
        }).unwrap();
        let value = rt.eval(r#"
            read(() => { gc(); Object.defineProperty(obj, 'x', {get() { return 12; }}); })
        "#, "closed.js").unwrap();
        assert_eq!(value.as_int(), Some(1721));
    }
}

#[test]
fn lexical_capture_and_property_views_reload_after_reentrant_growth_and_gc() {
    let run = |native| {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(false);
        let gc = rt.register_native_fn("gc", 0, |cx, _, _| {
            cx.collect_garbage();
            Ok(JsValue::UNDEFINED)
        });
        rt.set_global("gc", JsValue::from_obj(gc));
        let jit = Arc::new(RelaxJsJit::with_threshold(1));
        if native { rt.set_jit_backend(Some(jit.clone())); }
        let value = rt.eval(r#"
            let outer = 1, keep = [], proto = {x: 2};
            function make(k) {
                return function(o, change) {
                    let before = outer + k + o.x;
                    change(() => ++k);
                    return before + '/' + (outer + k + o.x);
                };
            }
            let f = make(4), o = Object.create(proto);
            function skip() {}
            for (let i = 0; i < 5; i++) f(o, skip);
            let result = f(o, bump => {
                for (let j = 0; j < 4200; j++) keep.push(make(j));
                gc();
                bump();
                outer = 10;
                Object.defineProperty(proto, 'x', {get() { return 7; }, set(v) { outer = v; }});
            });
            o.x = 20;
            let p = new Proxy(o, {get(t, k) { if (k === 'x') return 9; }});
            result + ',' + f(p, skip) + ',' + f({a:0, b:0, c:0, d:0, x:3}, skip);
        "#, "views.js").unwrap();
        if native { assert!(jit.stats().jit_calls > 0); }
        let fuel = rt.last_ops_used();
        (rt.to_rust_string(value).unwrap(), fuel)
    };
    let vm = run(false);
    assert_eq!(vm.0, "7/22,34/34,28/28");
    assert_eq!(run(true), vm);
}
