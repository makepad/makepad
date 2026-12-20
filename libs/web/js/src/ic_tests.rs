//! Unit tests for Slices 2 & 3: PrototypeEpoch, inline caches (Mono/Poly/Mega),
//! GC weak-sweep ABA prevention, cross-realm isolation, lazy `.prototype`,
//! the flat `saved_args` arena, static handler tables, `> 8` native args, and register-pinned
//! `sync_out!` stack traces.

use crate::conformance::install_test262_host;
use crate::ic::IcSite;
use crate::{JsBudget, JsRuntime, JsValue};

fn eval_str(rt: &mut JsRuntime, src: &str) -> String {
    let v = rt.eval(src, "ic_test.js").unwrap_or_else(|e| {
        panic!("JS error: {}", rt.describe_exception(&e));
    });
    rt.to_rust_string(v).unwrap()
}

fn eval_num(rt: &mut JsRuntime, src: &str) -> f64 {
    let v = rt.eval(src, "ic_test.js").unwrap_or_else(|e| {
        panic!("JS error: {}", rt.describe_exception(&e));
    });
    v.as_number().expect("expected numeric result")
}

#[test]
fn ic_proto_mutation_invalidates() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        const Proto = { m() { return 1; }, v: 10 };
        const MidProto = Object.create(Proto);
        const OtherProto = { m() { return 4; }, v: 40 };
        const o = Object.create(MidProto);
        function readV(x) { return x.v; }
        function callM(x) { return x.m(); }
        let r = [];
        for (let i = 0; i < 10; i++) { readV(o); callM(o); }
        r.push(readV(o), callM(o));
        // Mutate holder value in place (live slot read, no shape change).
        Proto.v = 20;
        Proto.m = function() { return 2; };
        r.push(readV(o), callM(o));
        // Add shadowing property on MidProto (must bump proto_epoch).
        MidProto.v = 30;
        MidProto.m = function() { return 3; };
        r.push(readV(o), callM(o));
        // Delete shadowing property on MidProto (must bump proto_epoch).
        delete MidProto.v;
        delete MidProto.m;
        r.push(readV(o), callM(o));
        // Replace prototype on o (different proto_raw, SAME ShapeId!).
        Object.setPrototypeOf(o, OtherProto);
        r.push(readV(o), callM(o));
        r.join(",");
        "#,
    );
    assert_eq!(out, "10,1,20,2,30,3,20,2,40,4");
}

#[test]
fn absent_reads_guard_receiver_chain_and_weak_prototypes() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        function read(o) { return o.x; }
        const ancestor = {}, middle = Object.create(ancestor);
        var item = Object.create(middle);
        read(item)
    "#), "undefined");
    let read = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(read).unwrap();
    let item = rt.get_global("item");
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, item), Some(JsValue::UNDEFINED));
    let proto = rt.vm.heap.obj(item.as_obj().unwrap()).proto().unwrap();
    rt.vm.heap.ic_site_mut(func, 0).sweep(&|_| true, &|id| id != proto);
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, item), None);
    assert_eq!(eval_str(&mut rt, r#"
        const seen = [read(item)];
        ancestor.x = 1;
        seen.push(read(item));
        delete ancestor.x;
        seen.push(read(item));
        Object.defineProperty(middle, "x", {get() { return this.y; }});
        item.y = 2;
        seen.push(read(item));
        Object.setPrototypeOf(item, null);
        seen.push(read(item));
        Object.setPrototypeOf(item, { x: 7 });
        seen.push(read(item));
        item.x = 3;
        seen.push(read(item));
        seen.join()
    "#), ",1,,2,,7,3");
}

#[test]
fn missing_optional_field_preserves_the_present_field_prediction() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        function read(o) { return o.x; }
        const empty = { tag: 0 }, full = { x: 7 };
        [read(empty), read(full), read(empty), read(full)].join()
    "#), ",7,,7");
    let read = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(read).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::OwnData { .. }));
}

#[test]
fn mixed_optional_fields_reuse_guarded_absences_without_displacing_data() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        function shared(o) { return o.x; }
        for (let i = 0; i < 10; ++i) shared({["field" + i]: i, x: i});
        function read(o) { return o.optional; }
        const base = {}, a = Object.create(base), b = Object.create(base);
        b.tag = 1;
        const full = { optional: 9 };
        [read(full), read(a), read(b), read(full)].join()
    "#), "9,,,9");
    let read = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(read).unwrap();
    let a = rt.get_global("a");
    let b = rt.get_global("b");
    let field = rt.vm.atoms.lookup("optional").unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::OwnData { .. }));
    for obj in [a, b] {
        assert_eq!(rt.vm.jit_fast_get_prop(func, 0, obj), Some(JsValue::UNDEFINED));
    }
    rt.vm.mega_cache.sweep(&|_| true, &|_| true, &|key| key != field);
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, a), None);
    assert_eq!(eval_str(&mut rt, r#"
        const seen = [read(a), read(b)];
        a.optional = 1;
        Object.defineProperty(base, "optional", {get() { return this.tag + 1; }});
        seen.push(read(a), read(b), read(full));
        Object.setPrototypeOf(b, new Proxy({}, {get() {return 7;}}));
        seen.push(read(b));
        seen.join()
    "#), ",,1,2,9,7");
}

#[test]
fn absent_reads_do_not_hide_exotic_or_dictionary_properties() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        function read(o) { return o.x; }
        function first(o) { return o[0]; }
        function lengthOf(o) { return o.length; }
        let hits = 0;
        const proxy = new Proxy({}, {get() { return ++hits; }});
        const node = Object.create(proxy);
        const dict = {};
        for (let i = 0; i < 300; i++) dict['k'+i] = i;
        const array = [];
        const plain = Object.create(Array.prototype);
        const seen = [read({}), read(node), read(node), read(dict), first(plain), first(array)];
        dict.x = 3;
        array[0] = 4;
        seen.push(read(dict), first(array), lengthOf(plain), lengthOf(array));
        const view = new Uint8Array([5]);
        seen.push(first(Object.create(Object.getPrototypeOf(view))), first(view));
        let deep = { x: 6 };
        for (let i = 0; i < 80; i++) deep = Object.create(deep);
        seen.push(read(deep));
        seen.join()
    "#), ",1,2,,,,3,4,0,1,,5,6");
}

#[test]
fn proxy_non_proto_preserves_array_and_json_fast_paths() {
    let mut rt = JsRuntime::new();
    let a = rt.eval("const proxy = new Proxy({}, {}); const a = []; a", "proxy.js").unwrap().as_obj().unwrap();
    assert!(rt.vm.has_proxies && !rt.vm.has_proxy_proto);
    assert!(rt.vm.array_push_dense(a, JsValue::from_i32(1)));
    assert!(rt.vm.json_fast_protos_clean());
    assert_eq!(eval_str(&mut rt, r#"
        const receiver = new Proxy({}, {get(t, k) { if (k === "toJSON") return () => 42; }});
        JSON.stringify([a, receiver])
    "#), "[[1],42]");
    assert!(!rt.vm.has_proxy_proto);
    rt.eval("Object.setPrototypeOf({}, proxy)", "proxy.js").unwrap();
    assert!(rt.vm.has_proxy_proto);
    assert!(!rt.vm.dense_append_ok(a));
    assert!(!rt.vm.json_fast_protos_clean());

    let mut rt = JsRuntime::new();
    rt.eval("Object.create(new Proxy({}, {}))", "proxy.js").unwrap();
    assert!(rt.vm.has_proxy_proto);
}

#[test]
fn dense_writes_recheck_prototypes_and_descriptors() {
    let mut rt = JsRuntime::new();
    let a = rt.eval(r#"
        Object.create(new Proxy({}, {}));
        Object.defineProperty({}, 1, { value: 9 });
        const a = [];
        let seen = '';
        a
    "#, "index.js").unwrap().as_obj().unwrap();
    assert!(rt.vm.has_proxy_proto && rt.vm.index_guards);
    assert!(!rt.vm.dense_append_ok(a));
    assert!(rt.vm.array_push_dense(a, JsValue::from_i32(1)));
    assert_eq!(eval_str(&mut rt, r#"
        Object.defineProperty(Array.prototype, 1, {
            set(v) { if (this === a) seen += v; }, configurable: true
        });
        a[1] = 2;
        seen + '/' + a.length
    "#), "2/1");
    assert!(!rt.vm.array_push_dense(a, JsValue::from_i32(3)));
    assert_eq!(eval_str(&mut rt, "a.push(4); seen + '/' + a.length"), "24/2");
    rt.eval("delete Array.prototype[1]; a[1] = 4", "index.js").unwrap();
    assert!(rt.vm.array_push_dense(a, JsValue::from_i32(5)));
    assert_eq!(eval_str(&mut rt, r#"
        Object.defineProperty(Object.prototype, 3, { value: 7, configurable: true });
        let caught = false;
        try { a.push(6) } catch (e) { caught = e instanceof TypeError }
        caught + '/' + a.length + '/' + a[3]
    "#), "true/3/7");
    rt.eval("delete Object.prototype[3]", "index.js").unwrap();
    assert!(rt.vm.array_push_dense(a, JsValue::from_i32(8)));
    assert_eq!(eval_str(&mut rt, r#"
        Object.setPrototypeOf(Array.prototype, new Proxy(Object.prototype, {
            set(t, k, v, r) { if (r === a) seen += k + ':' + v; return true; }
        }));
        a[4] = 9;
        seen + '/' + a.length
    "#), "244:9/4");
    assert!(!rt.vm.array_push_dense(a, JsValue::from_i32(10)));
}

#[test]
fn dense_writes_observe_partial_push_and_inherited_integer_indexed_set() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        const a = [];
        Object.setPrototypeOf(a, new Uint8Array(0));
        a[0] = 7;
        const initial = a.length;
        Array.prototype.push.call(a, 8, 9);
        initial + '/' + a.length + '/' + Object.hasOwn(a, 0) + '/' + Object.hasOwn(a, 1)
    "#), "0/2/false/false");
    assert_eq!(eval_str(&mut rt, r#"
        const b = [];
        Object.defineProperty(Array.prototype, 1, { value: 7, configurable: true });
        let caught = false;
        try { b.push(8, 9) } catch (e) { caught = e instanceof TypeError }
        caught + '/' + b.length + '/' + b[0] + '/' + Object.hasOwn(b, 1)
    "#), "true/1/8/false");
}

#[test]
fn dictionary_indices_remain_in_slots_after_dense_mutations() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_str(&mut rt, r#"
        function replace(a) {
            Object.defineProperty(a, 0, {value: 42, writable: false});
            a[0] = 17;
            const d = Object.getOwnPropertyDescriptor(a, 0);
            const ok = a[0] === 42 && !d.writable && d.value === 42 &&
                Object.keys(a).filter(k => k === '0').length === 1;
            return ok && delete a[0] && !(0 in a);
        }
        const cases = [a => a.push(9), a => a.unshift(9), a => a.splice(0, 0, 9)];
        const results = cases.map(insert => {
            const a = [1];
            Object.defineProperty(a, 0, {enumerable: false});
            a.length = 0;
            insert(a);
            return a.length === 1 && a[0] === 9 && replace(a);
        });
        const large = [1, , 3];
        for (let i = 0; i < 300; ++i) large['k' + i] = i;
        results.push(large.k299 === 299 && !(1 in large) && large[2] === 3 && replace(large));
        results.join()
    "#), "true,true,true,true");
}

#[test]
fn second_pushed_value_retains_a_young_object() {
    let mut rt = JsRuntime::new();
    rt.eval("const a = [0];", "push.js").unwrap();
    rt.vm.heap.stress_minor_gc(true);
    rt.collect_garbage(None);
    assert_eq!(eval_str(&mut rt, "a.push(1, {value: 42})"), "3");
    rt.collect_garbage(None);
    assert_eq!(eval_str(&mut rt, "a[2].value"), "42");
}

#[test]
fn ic_proxy_inserted_in_proto_chain() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        const Grand = { x: 10, y: 100 };
        const Proto = Object.create(Grand);
        const o = Object.create(Proto);
        function getX(a) { return a.x; }
        function getY(a) { return a.y; }
        for (let i = 0; i < 10; i++) { getX(o); getY(o); }
        const seen = [];
        const proxy = new Proxy({ x: 99, y: 999 }, {
            get(target, key, recv) {
                seen.push(String(key) + ":" + (recv === o));
                return target[key] * 2;
            }
        });
        Object.setPrototypeOf(Proto, proxy);
        const a = getX(o);
        const b = getY(o);
        [a, b, seen.join("|")].join(",");
        "#,
    );
    assert_eq!(out, "198,1998,x:true|y:true");
}

#[test]
fn ic_freeze_seal_nonwritable() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        function setStrict(o, v) { "use strict"; o.x = v; }
        function setSloppy(o, v) { o.x = v; }
        function addStrict(o, v) { "use strict"; o.y = v; }
        function addSloppy(o, v) { o.y = v; }

        // Warm SetOwnWritable & SetTransitionAdd ICs.
        for (let i = 0; i < 8; i++) {
            let tmp = { x: i };
            setStrict(tmp, i + 1);
            setSloppy(tmp, i + 2);
            addStrict(tmp, i + 3);
            let tmp2 = { x: i };
            addSloppy(tmp2, i + 4);
        }

        // 1. Object.freeze blocks both overwrite and add.
        const f = { x: 1 };
        setStrict(f, 2);
        Object.freeze(f);
        let fStrictErr = false;
        try { setStrict(f, 3); } catch (e) { fStrictErr = e instanceof TypeError; }
        setSloppy(f, 4);
        let fAddErr = false;
        try { addStrict(f, 5); } catch (e) { fAddErr = e instanceof TypeError; }
        addSloppy(f, 6);

        // 2. Object.seal allows writable overwrite, blocks add.
        const s = { x: 10 };
        Object.seal(s);
        setStrict(s, 11);
        let sAddErr = false;
        try { addStrict(s, 12); } catch (e) { sAddErr = e instanceof TypeError; }
        addSloppy(s, 13);

        // 3. defineProperty writable: false blocks overwrite.
        const nw = { x: 20 };
        setStrict(nw, 21);
        Object.defineProperty(nw, "x", { writable: false });
        let nwErr = false;
        try { setStrict(nw, 22); } catch (e) { nwErr = e instanceof TypeError; }
        setSloppy(nw, 23);

        [f.x, "y" in f, fStrictErr, fAddErr, s.x, "y" in s, sAddErr, nw.x, nwErr].join(",");
        "#,
    );
    assert_eq!(out, "2,false,true,true,11,false,true,21,true");
}

#[test]
fn ic_proto_setter_blocks_add_transition() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        function Foo(v) { this.x = v; }
        function Bar(v) { "use strict"; this.x = v; }
        for (let i = 0; i < 10; i++) { new Foo(i); new Bar(i); }

        const log = [];
        Object.defineProperty(Foo.prototype, "x", {
            set(v) { log.push(v); },
            configurable: true,
        });
        const a = new Foo(42);
        const b = new Foo(99);
        const hasOwnA = Object.prototype.hasOwnProperty.call(a, "x");
        const hasOwnB = Object.prototype.hasOwnProperty.call(b, "x");

        // Non-writable data property on prototype also blocks SetTransitionAdd.
        Object.defineProperty(Bar.prototype, "x", { value: 7, writable: false });
        let strictBlocked = false;
        try { new Bar(123); } catch (e) { strictBlocked = e instanceof TypeError; }

        [log.join("|"), hasOwnA, hasOwnB, strictBlocked].join(",");
        "#,
    );
    assert_eq!(out, "42|99,false,false,true");
}

#[test]
fn inherited_data_transition_observes_descriptor_changes() {
    let mut rt = JsRuntime::new();
    let out = eval_str(&mut rt, r#"
        function Item(x) { "use strict"; this.value = x; }
        Item.prototype.value = 0;
        var a = new Item(1), b = new Item(2);
        [a.value, b.value, Item.prototype.value].join(",");
    "#);
    assert_eq!(out, "1,2,0");
    let instance = rt.get_global("b").as_obj().unwrap();
    let item_proto = rt.vm.object_proto(instance).unwrap();
    assert!(rt.vm.heap.ic_tables.iter().flatten().any(|site| matches!(site,
        IcSite::SetTransitionAdd { receiver_proto, .. }
            if *receiver_proto == item_proto
    )));
    let out = eval_str(&mut rt, r#"
        var result = [];
        Object.defineProperty(Item.prototype, "value", {set(x) { result.push(x); }});
        result.push(Object.hasOwn(new Item(3), "value"));
        Object.defineProperty(Item.prototype, "value", {value: 4, writable: true});
        result.push(new Item(5).value);
        Object.freeze(Item.prototype);
        try { new Item(6); } catch (e) { result.push(e instanceof TypeError); }
        result.join(",");
    "#);
    assert_eq!(out, "3,false,5,true");
}

#[test]
fn instanceof_checks_current_constructor_and_hooks() {
    let mut rt = JsRuntime::new();
    let out = eval_str(&mut rt, r#"
        function C() {}
        function test(x) { return x instanceof C; }
        const obj = new C();
        const results = [test(obj), test(3), test(Object.create(obj))];
        C.prototype = {};
        results.push(test(obj), test(new C()));
        C.prototype = 0;
        try { test(obj); } catch (e) { results.push(e instanceof TypeError); }
        Object.setPrototypeOf(C, {[Symbol.hasInstance](x) { return x === 9; }});
        results.push(test(9), test(obj));
        Object.defineProperty(C, Symbol.hasInstance, {value: () => true});
        results.push(test(obj));
        results.join(",");
    "#);
    assert_eq!(out, "true,false,true,false,true,true,true,false,true");
}

#[test]
fn instanceof_walks_classes_and_native_constructors_until_a_hook() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        var Base = class { static key() {} };
        var Derived = class extends Base {};
        var item = new Derived(), array = [];
    "#, "classes.js").unwrap();
    let item = rt.get_global("item");
    let base = rt.get_global("Base");
    let derived = rt.get_global("Derived");
    let array = rt.get_global("array");
    let native = rt.get_global("Array");
    rt.vm.charge_atoms();
    let mut fuel = 10;
    assert_eq!(rt.vm.plain_instance_of(item, derived, &mut fuel), Some(true));
    assert_eq!(rt.vm.plain_instance_of(item, base, &mut fuel), Some(true));
    assert_eq!(rt.vm.plain_instance_of(array, native, &mut fuel), Some(true));
    assert_eq!(fuel, 6);
    assert_eq!(eval_str(&mut rt, r#"
        let hits = 0;
        Object.defineProperty(Base, Symbol.hasInstance, {
            get() { ++hits; return function(v) { return this === Derived && v === 3; } }
        });
        [item instanceof Derived, 3 instanceof Derived, hits].join()
    "#), "false,true,2");
    assert_eq!(rt.vm.plain_instance_of(item, derived, &mut fuel), None);
    assert_eq!(fuel, 6);
}

#[test]
fn ic_poly4_and_megamorphic() {
    let mut rt = JsRuntime::new();
    let sum4 = eval_num(
        &mut rt,
        r#"
        function read4(o) { return o.x; }
        const objs4 = [
            { x: 1 },
            { a: 0, x: 2 },
            { a: 0, b: 0, x: 3 },
            { a: 0, b: 0, c: 0, x: 4 },
        ];
        let s4 = 0;
        for (let i = 0; i < 40; i++) s4 += read4(objs4[i & 3]);
        s4;
        "#,
    );
    assert_eq!(sum4, 100.0);
    let has_poly4 = rt
        .vm
        .heap
        .ic_tables
        .iter()
        .flatten()
        .any(|site| matches!(site, IcSite::Poly { len: 4, .. }));
    assert!(has_poly4, "expected 4-shape site to populate IcSite::Poly(len=4)");

    let sum8 = eval_num(
        &mut rt,
        r#"
        function read8(o) { return o.x; }
        const p = { x: 8 };
        const objs8 = [
            { x: 1 },
            { a: 0, x: 2 },
            { a: 0, b: 0, x: 3 },
            { a: 0, b: 0, c: 0, x: 4 },
            { d: 0, x: 5 },
            { e: 0, x: 6 },
            { f: 0, x: 7 },
            Object.create(p),
        ];
        let s8 = 0;
        for (let i = 0; i < 80; i++) s8 += read8(objs8[i & 7]);
        s8;
        "#,
    );
    assert_eq!(sum8, 360.0);
    let has_mega = rt
        .vm
        .heap
        .ic_tables
        .iter()
        .flatten()
        .any(|site| matches!(site, IcSite::Megamorphic));
    assert!(has_mega, "expected 8-shape site to transition to IcSite::Megamorphic");
}

#[test]
fn megamorphic_inherited_slots_distinguish_receiver_prototypes() {
    let mut rt = JsRuntime::new();
    let total = eval_num(&mut rt, r#"
        const receivers = [], parents = [];
        function read(o) { return o.x; }
        for (let i = 0; i < 8; ++i) {
            const parent = {x:i+1};
            parents.push(parent);
            receivers.push(Object.create(Object.create(parent)));
        }
        var a = receivers[0], b = receivers[1];
        let total = 0;
        for (let j = 0; j < 80; ++j) total += read(receivers[j & 7]);
        total
    "#);
    assert_eq!(total, 360.0);
    let read = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(read).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::Megamorphic));
    let (a, b) = (rt.get_global("a"), rt.get_global("b"));
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, a), Some(JsValue::from_i32(1)));
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, b), Some(JsValue::from_i32(2)));
    // A surviving grandparent must not keep an intermediate guard alive.
    let middle = rt.vm.heap.obj(a.as_obj().unwrap()).proto().unwrap();
    rt.vm.mega_cache.sweep(&|_| true, &|id| id != middle, &|_| true);
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, a), None);
    assert_eq!(rt.vm.jit_fast_get_prop(func, 0, b), Some(JsValue::from_i32(2)));
    let out = eval_str(&mut rt, r#"
        Object.setPrototypeOf(a, parents[4]);
        let hits = 0;
        Object.defineProperty(parents[1], "x", {get() { ++hits; return 42; }});
        [read(a), read(b), hits].join(",")
    "#);
    assert_eq!(out, "5,42,1");
}

#[test]
fn native_accessor_ic_keeps_receiver_and_callback_live() {
    let mut rt = JsRuntime::new();
    let class = rt.register_host_class(crate::HostClassDef { name: "Node".into() });
    let proto = rt.vm.new_object();
    let atom = rt.vm.atoms.intern("value");
    let getter = rt.register_native_fn("get value", 0, |cx, receiver, args| {
        assert!(args.is_empty());
        cx.collect_garbage();
        let (_, value) = cx.vm.host_data(receiver.as_obj().unwrap()).unwrap();
        Ok(JsValue::number(value as f64))
    });
    let setter = rt.register_native_fn("set value", 1, |cx, receiver, args| {
        let v = args[0].as_int().unwrap();
        if v == 9 { cx.collect_garbage(); }
        assert!(cx.vm.set_host_data_id(receiver.as_obj().unwrap(), v as u64));
        Ok(JsValue::UNDEFINED)
    });
    rt.vm.define_accessor(proto, atom, getter, true, crate::PropFlags::HIDDEN);
    rt.vm.define_accessor(proto, atom, setter, false, crate::PropFlags::HIDDEN);
    for name in ["a", "b"] {
        let node = rt.create_host_object(class, 0, Some(proto));
        rt.set_global(name, JsValue::from_obj(node));
    }
    let out = eval_str(&mut rt, r#"
        function read(o) { return o.value; }
        function write(o, v) { o.value = v; }
        write(a, 2); write(b, 9);
        [read(a), read(b), read(a)].join(",");
    "#);
    assert_eq!(out, "2,9,2");
    let read = rt.get_global("read").as_obj().unwrap();
    let write = rt.get_global("write").as_obj().unwrap();
    let read = rt.vm.closure_func(read).unwrap();
    let write = rt.vm.closure_func(write).unwrap();
    let IcSite::ProtoGetter { holder, holder_slot, .. } = *rt.vm.heap.ic_site(read, 0) else { panic!("getter") };
    assert_eq!(holder, proto);
    assert!(matches!(rt.vm.heap.ic_site(write, 0), IcSite::ProtoSetter { holder: h, holder_slot: i, .. }
        if *h == proto && *i == holder_slot));
    let id = rt.vm.heap.obj(proto).get_slot_raw(holder_slot as usize).as_accessor().unwrap();
    let pair = rt.vm.heap.accessor(id);
    assert_eq!((pair.get, pair.set), (Some(getter), Some(setter)));
    let replacement = rt.register_native_fn("replacement", 0, |_, _, _| Ok(JsValue::from_i32(77)));
    rt.vm.heap.set_accessor(id, crate::gc::AccessorPair { get: Some(replacement), set: None });
    assert_eq!(eval_num(&mut rt, "write(a, 15); read(a)"), 77.0);
    let node = rt.get_global("a").as_obj().unwrap();
    assert_eq!(rt.vm.host_data(node).unwrap().1, 2);
    assert!(rt.vm.temp_roots.is_empty());
}

#[test]
fn nested_cached_getters_preserve_caller_registers_and_unwind() {
    let mut rt = JsRuntime::with_budget(JsBudget {
        max_call_depth: 512,
        max_native_stack_bytes: 384 << 10,
        ..JsBudget::default()
    });
    let result = eval_str(&mut rt, r#"
        const node = {
            left: 0, fail: false,
            get depth() {
                if (this.left-- > 0) return 1 + this.depth;
                if (this.fail) throw 17;
                return 0;
            }
        };
        function read(n, fail) {
            node.left = n;
            node.fail = fail;
            const keep = { value: 10 };
            try { return 1 + node.depth + keep.value; }
            catch (e) { return e instanceof RangeError ? "limit" : keep.value + e; }
        }
        [read(2, false), read(400, false), read(10, true), read(600, false), read(3, false)].join()
    "#);
    assert_eq!(result, "13,411,27,limit,14");
}

#[test]
fn accessor_ic_handles_six_shapes_then_mega_and_redefinition() {
    let mut rt = JsRuntime::new();
    let sum = eval_num(&mut rt, r#"
        function read(o) { return o.x; }
        function write(o, v) { "use strict"; o.x = v; }
        const nodes = [], proto = { get x() { return this.y; }, set x(v) { this.y = v; } };
        for (let i = 0; i < 8; ++i) {
            const node = Object.create(proto);
            node.y = 0; node["field" + i] = 1;
            nodes.push(node);
        }
        let sum = 0;
        for (let i = 0; i < 12; ++i) {
            const node = nodes[i % 6];
            write(node, i);
            sum += read(node);
        }
        sum
    "#);
    assert_eq!(sum, 66.0);
    let read = rt.get_global("read").as_obj().unwrap();
    let write = rt.get_global("write").as_obj().unwrap();
    let read = rt.vm.closure_func(read).unwrap();
    let write = rt.vm.closure_func(write).unwrap();
    for func in [read, write] {
        assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::Poly { len: 6, .. }));
    }
    let out = eval_str(&mut rt, r#"
        for (let i = 0; i < 24; ++i) {
            const node = nodes[i % 8];
            write(node, i);
            if (read(node) !== i) throw "wrong receiver";
        }
        var last = nodes[7];
        String(read(last))
    "#);
    assert_eq!(out, "23");
    let last = rt.get_global("last").as_obj().unwrap();
    let x = rt.vm.atoms.intern("x");
    let obj = rt.vm.heap.obj(last);
    assert!(matches!(rt.vm.mega_cache.ic_entry(obj, x, false), Some(IcSite::ProtoGetter { .. })));
    assert!(matches!(rt.vm.mega_cache.ic_entry(obj, x, true), Some(IcSite::ProtoSetter { .. })));
    let out = eval_str(&mut rt, r#"
        Object.defineProperty(proto, "x", {
            get() { return this.y + 1; }, set(v) { this.y = v * 2; }
        });
        write(last, 5);
        let seen = [read(last)];
        Object.setPrototypeOf(last, {get x() { throw 43; }});
        try { read(last); } catch (e) { seen.push(e); }
        try { write(last, 6); } catch (e) { seen.push(e instanceof TypeError); }
        const a = {get x() { return 7; }}, b = {get x() { return 8; }};
        seen.push(read(a), read(b));
        Object.defineProperty(a, "x", {get() { return 9; }});
        seen.push(read(a));
        seen.join(",")
    "#);
    assert_eq!(out, "11,43,true,7,8,9");
}

#[test]
fn detached_realm_accessor_entries_are_weak() {
    let mut rt = JsRuntime::new();
    let (realm, global) = rt.vm.create_realm_id();
    rt.vm.switch_realm(realm);
    let node = rt.eval(r#"
        let state = 0;
        Object.create({get x() { return state; }, set x(v) { state = v + 1; }})
    "#, "child.js").unwrap();
    rt.vm.switch_realm(crate::RealmId(0));
    rt.set_global("node", node);
    assert_eq!(eval_num(&mut rt, r#"
        let state = 100;
        function read(o) { return o.x; }
        function write(o, v) { o.x = v; }
        write(node, 1); read(node);
    "#), 2.0);
    let read = rt.get_global("read").as_obj().unwrap();
    let write = rt.get_global("write").as_obj().unwrap();
    let read = rt.vm.closure_func(read).unwrap();
    let write = rt.vm.closure_func(write).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(read, 0), IcSite::ProtoGetter { .. }));
    assert!(matches!(rt.vm.heap.ic_site(write, 0), IcSite::ProtoSetter { .. }));
    assert!(rt.drop_realm(realm));
    rt.collect_garbage(None);
    assert_eq!(eval_num(&mut rt, "write(node, 4); read(node) + state"), 105.0);
    rt.set_global("node", JsValue::UNDEFINED);
    rt.collect_garbage(None);
    assert!(!rt.vm.heap.is_live_obj(global));
    for func in [read, write] {
        assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::Empty));
    }
}

#[test]
fn mega_transition_checks_new_shape_and_inherited_setters() {
    let mut rt = JsRuntime::new();
    eval_str(&mut rt, r#"
        const proto = {};
        function add(o, v) { o.x = v; }
        function make(i) {
            const node = Object.create(proto);
            node["field" + i] = 0;
            return node;
        }
        for (let i = 0; i < 16; ++i) add(make(i % 8), i);
        var a = make(7), b = make(7);
    "#);
    let add = rt.get_global("add").as_obj().unwrap();
    let func = rt.vm.closure_func(add).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::Megamorphic));
    let (a, b) = (rt.get_global("a"), rt.get_global("b"));
    assert!(rt.vm.jit_fast_set_prop(func, 0, a, JsValue::from_i32(42)));
    let target = rt.vm.heap.obj(a.as_obj().unwrap()).shape();
    rt.vm.mega_cache.sweep(&|s| s != target, &|_| true, &|_| true);
    assert!(!rt.vm.jit_fast_set_prop(func, 0, b, JsValue::from_i32(5)));
    let out = eval_str(&mut rt, r#"
        add(make(7), 99);
        Object.defineProperty(proto, "x", {set(v) { this.y = v; }});
        add(b, 6);
        [a.x, Object.hasOwn(b, "x"), b.y].join(",");
    "#);
    assert_eq!(out, "42,false,6");
}

#[test]
fn ic_gc_shape_reuse_no_aba() {
    let mut rt = JsRuntime::new();
    eval_str(
        &mut rt,
        r#"
        globalThis.getA = function(o) { return o.a; };
        {
            const tmp = {};
            tmp.k0 = 1; tmp.k1 = 2; tmp.a = 777;
            for (let i = 0; i < 10; i++) {
                if (getA(tmp) !== 777) throw new Error("warm fail");
            }
        }
        "#,
    );
    // Collect temporary objects and their dead shapes so ShapeIds get recycled.
    rt.collect_garbage(None);
    rt.collect_garbage(None);

    // Allocate many fresh shapes to reuse freed ShapeIds with different slot order.
    let out = eval_str(
        &mut rt,
        r#"
        let ok = true;
        for (let i = 0; i < 32; i++) {
            const o = {};
            o["z" + i] = 1000 + i;
            o["y" + i] = 2000 + i;
            o.a = 3000 + i;
            if (getA(o) !== 3000 + i) ok = false;
        }
        const noA = {};
        noA.p0 = 11; noA.p1 = 22; noA.p2 = 33;
        ok = ok && (getA(noA) === undefined);
        String(ok);
        "#,
    );
    assert_eq!(out, "true");

    // Also run under stress_gc = true to exercise weak-sweep on every safepoint.
    rt.set_stress_gc(true);
    let out2 = eval_str(
        &mut rt,
        r#"
        function readK(o) { return o.k; }
        let total = 0;
        for (let i = 0; i < 12; i++) {
            const o = {};
            o["u" + i] = i;
            o.k = i * 10;
            total += readK(o);
        }
        String(total);
        "#,
    );
    assert_eq!(out2, "660");
}

#[test]
fn dictionary_reads_recheck_the_key_and_kind_after_in_place_edits() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_num(&mut rt, r#"
        var dict = { first: 0, cachedMember: 42 };
        for (let i = 0; i < 300; ++i) dict["item" + i] = i;
        dict.other = 13;
        function read(o) { return o.cachedMember; }
        function last(o) { return o.other; }
        last(dict);
        read(dict)
    "#), 42.);
    let f = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(f).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::DictionaryData { slot: 1, .. }));
    let f = rt.get_global("last").as_obj().unwrap();
    let func = rt.vm.closure_func(f).unwrap();
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::DictionaryData { slot: 302, .. }));
    rt.collect_garbage(None);
    assert_eq!(eval_str(&mut rt, r#"
        let seen = [read(dict), read({ first: 0, unrelated: 99 }),
            read({ first: 0, get cachedMember() { return this.first + 3; } })];
        dict.cachedMember++;
        seen.push(read(dict));
        delete dict.first;
        seen.push(read(dict));
        Object.defineProperty(dict, "cachedMember", { get() { return ++this.other; }, configurable: true });
        seen.push(read(dict), read(dict));
        delete dict.cachedMember;
        Object.setPrototypeOf(dict, {cachedMember: 7});
        seen.push(read(dict));
        Object.defineProperty(dict, "cachedMember", {value: 8, configurable: true});
        seen.push(read(dict), read(new Proxy(dict, {get: () => 17})), last(dict));
        seen.join()
    "#), "42,,3,43,43,14,15,7,8,17,15");
}

#[test]
fn dictionary_prototype_caches_the_holder_and_tracks_slot_changes() {
    let mut rt = JsRuntime::new();
    assert_eq!(eval_num(&mut rt, r#"
        var proto = { first: 0 };
        for (let i = 0; i < 300; ++i) proto["key" + i] = i;
        proto.saved = 5;
        proto.last = 99;
        var receiver = Object.create(proto);
        function read(o) { return o.saved; }
        read(receiver);
    "#), 5.);
    let f = rt.get_global("read").as_obj().unwrap();
    let func = rt.vm.closure_func(f).unwrap();
    let holder = rt.get_global("proto").as_obj().unwrap();
    assert!(rt.vm.heap.shapes.is_dictionary(rt.vm.heap.obj(holder).shape()));
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::ProtoData { holder: h, .. } if *h == holder));
    rt.collect_garbage(None);
    assert!(matches!(rt.vm.heap.ic_site(func, 0), IcSite::ProtoData { holder: h, holder_slot, .. }
        if *h == holder && *holder_slot > 255));
    assert_eq!(eval_str(&mut rt, r#"
        let seen = [];
        proto.saved = 6;
        seen.push(read(receiver));
        delete proto.first;
        seen.push(read(receiver));
        Object.defineProperty(proto, "saved", { get() { return this.last + 1; }, configurable: true });
        seen.push(read(receiver), read(receiver));
        delete proto.saved;
        seen.push(read(receiver));
        Object.setPrototypeOf(receiver, { saved: 8 });
        seen.push(read(receiver));
        seen.join(",");
    "#), "6,6,100,100,,8");
}

#[test]
fn dictionary_global_rechecks_slot_and_descriptor() {
    let mut rt = JsRuntime::new();
    rt.vm.to_dictionary(rt.vm.global);
    let initial = eval_num(&mut rt, r#"
        function read() { return saved; }
        function write(v) { saved = v; }
        function writeStrict(v) { "use strict"; saved = v; }
        globalThis.first = 0;
        globalThis.saved = 1;
        globalThis.last = 99;
        write(2);
        read();
    "#);
    assert_eq!(initial, 2.0);
    for name in ["read", "write"] {
        let f = rt.get_global(name).as_obj().unwrap();
        let func = rt.vm.closure_func(f).unwrap();
        let site = rt.vm.heap.ic_site(func, 0);
        assert!(matches!(site, IcSite::GlobalSlot { .. }), "{name} must populate its cache");
    }

    let out = eval_str(&mut rt, r#"
        delete globalThis.first;
        var seen = [read()];
        write(3);
        seen.push(read(), last);
        Object.defineProperty(globalThis, "saved", {writable: false});
        write(4);
        try { writeStrict(4); } catch (e) { seen.push(e instanceof TypeError); }
        seen.push(read());
        Object.defineProperty(globalThis, "saved", {
            get() { return 7; }, set(x) { seen.push(x); }
        });
        write(5);
        seen.push(read());
        delete globalThis.saved;
        try { read(); } catch (e) { seen.push(e instanceof ReferenceError); }
        seen.join(",");
    "#);
    assert_eq!(out, "2,3,99,true,3,5,7,true");
}

#[test]
fn ic_cross_realm_global_and_prim() {
    let mut rt = JsRuntime::new();
    install_test262_host(&mut rt);
    let out = eval_str(
        &mut rt,
        r#"
        globalThis.G = "mainG";
        let L = "mainL";
        String.prototype.tag = "mainStr";
        Number.prototype.tag = "mainNum";

        const r2 = $262.createRealm();
        r2.global.G = "realm2G";
        r2.evalScript('let L = "realm2L"; String.prototype.tag = "realm2Str"; Number.prototype.tag = "realm2Num";');

        function readMain() { return G + "|" + L + "|" + "hi".tag + "|" + (5).tag; }
        const readR2 = r2.evalScript('(function readR2() { return G + "|" + L + "|" + "hi".tag + "|" + (5).tag; })');

        // Interleave calls repeatedly so GlobalSlot, GlobalLex, and PrimProto ICs stay warm.
        let lastMain = "";
        let lastR2 = "";
        for (let i = 0; i < 10; i++) {
            lastMain = readMain();
            lastR2 = readR2();
        }

        // Also verify ShadowRealm isolation.
        const sr = new ShadowRealm();
        sr.evaluate('globalThis.G = "srG"; String.prototype.tag = "srStr";');
        const srRead = sr.evaluate('() => G + "|" + "x".tag');
        let lastSr = "";
        for (let i = 0; i < 6; i++) {
            lastMain = readMain();
            lastSr = srRead();
        }
        [lastMain, lastR2, lastSr].join(" / ");
        "#,
    );
    assert_eq!(
        out,
        "mainG|mainL|mainStr|mainNum / realm2G|realm2L|realm2Str|realm2Num / srG|srStr"
    );
}

#[test]
fn lazy_fn_prototype_identity_and_freeze() {
    let mut rt = JsRuntime::new();
    let out = eval_str(
        &mut rt,
        r#"
        // 1. Default lazy prototype identity & descriptor.
        function f1() {}
        const d1 = Object.getOwnPropertyDescriptor(f1, "prototype");
        const id1 = d1.value === f1.prototype && f1.prototype.constructor === f1
            && Object.getPrototypeOf(f1.prototype) === Object.prototype
            && d1.writable === true && d1.enumerable === false && d1.configurable === false;

        // 2. Object.freeze BEFORE reading f.prototype materializes and freezes it.
        function f2() {}
        Object.freeze(f2);
        const p2 = f2.prototype;
        let f2StrictErr = false;
        try { (function() { "use strict"; f2.prototype = 123; })(); }
        catch (e) { f2StrictErr = e instanceof TypeError; }
        const ok2 = p2 && p2.constructor === f2 && f2.prototype === p2 && f2StrictErr;

        // 3. Overwrite f.prototype BEFORE first read.
        function f3() {}
        f3.prototype = 42;
        const ok3 = f3.prototype === 42;

        // 4. delete f.prototype returns false (non-configurable).
        function f4() {}
        const del4 = delete f4.prototype;
        const ok4 = del4 === false && f4.prototype.constructor === f4;

        // 5. Slot-shift: delete f.length BEFORE reading f.prototype!
        function f5(a, b) {}
        const delLen = delete f5.length;
        const ok5 = delLen === true && f5.prototype.constructor === f5
            && Object.getOwnPropertyDescriptor(f5, "prototype").value === f5.prototype;

        // 6. defineProperty before read.
        function f6() {}
        Object.defineProperty(f6, "prototype", { value: 99, writable: false });
        const ok6 = f6.prototype === 99 && Object.getOwnPropertyDescriptor(f6, "prototype").writable === false;

        // 7. Arrow functions have no .prototype.
        const arrow = () => 1;
        const ok7 = !("prototype" in arrow) && arrow.prototype === undefined;

        // The same lookup site sees lazy slots in constructors sharing a shape.
        function read(x) { return x.prototype; }
        function A() {}
        function B() {}
        function C() {}
        const a = read(A), b = read(B);
        const ordinary = read({prototype: 17});
        const c = read(C);
        const distinct = a.constructor === A && b.constructor === B && c.constructor === C
            && a !== b && b !== c && a !== c && read(A) === a && ordinary === 17;

        [id1, ok2, ok3, ok4, ok5, ok6, ok7, distinct].join(",");
        "#,
    );
    assert_eq!(out, "true,true,true,true,true,true,true,true");
}

#[test]
fn sloppy_fn_arguments_zero_copy_and_mutated_param() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let inspect = rt.register_native_fn("inspect", 0, |cx, _, _| {
        let frame = cx.vm.frames.last().unwrap();
        assert!(cx.vm.saved_args.is_empty());
        assert_eq!(frame.args_start, u32::MAX);
        Ok(JsValue::from_i32(frame.args_len as i32))
    });
    rt.set_global("inspect", JsValue::from_obj(inspect));
    let out = eval_str(&mut rt, r#"
        function plain(a, b) { return inspect() + ":" + plain.arguments[0].x; }
        function extra(a) { return extra.arguments[1]; }
        function write(a) { a = 99; return write.arguments[0]; }
        function capture(a) { (() => { a++; })(); return capture.arguments[0]; }
        function dyn(a) { eval("a = 99"); return dyn.arguments[0]; }
        function scoped(a) { with ({}) { a = 99; } return scoped.arguments[0]; }
        function rec(n) {
            if (n) rec(n - 1, n);
            return rec.arguments[0] + ":" + rec.arguments.length;
        }
        function tail(x) { "use strict"; return plain(x); }
        function strict() { "use strict"; return inspect(); }
        function fail(x) { x++; throw 0; }
        function outer(x) { x++; try { fail(1); } catch {} return outer.arguments[0]; }
        [plain({x: 1}), extra(2, 3), write(4), capture(5), dyn(6), scoped(7),
         rec(2), tail({x: 8}), strict(1, 2), (() => inspect())(3), outer(9)].join(",")
    "#);
    assert_eq!(out, "1:1,3,4,5,6,7,2:1,1:8,0,0,9");
    assert!(rt.vm.saved_args.is_empty());
}

#[test]
fn sloppy_fn_arguments_with_saved_args_arena() {
    let mut rt = JsRuntime::new();
    let mut budget = rt.budget();
    budget.max_call_depth = 64;
    rt.set_budget(budget);

    let out = eval_str(
        &mut rt,
        r#"
        // 1. Sloppy Function.prototype.arguments across nested recursion.
        const trace = [];
        function rec(n) {
            trace.push(rec.arguments.length + ":" + rec.arguments[0]);
            if (n > 0) rec(n - 1, n * 10);
            trace.push("after:" + rec.arguments[0]);
        }
        rec(2);
        const outsideNull = rec.arguments === null;

        // 2. Strict proper tail call deeper than max_call_depth (64) — O(1) stack & saved_args!
        function ptc(n, acc) {
            "use strict";
            if (n === 0) return acc;
            return ptc(n - 1, acc + n);
        }
        const ptcSum = ptc(200, 0);

        // 3. Generator suspend/resume preserving arguments AND try/finally!
        let finRan = 0;
        function* gen(a, b) {
            try {
                yield arguments.length + ":" + arguments[0] + ":" + arguments[1];
                try {
                    yield arguments[2];
                } finally {
                    finRan += 1;
                }
                yield a + b;
            } finally {
                finRan += 10;
            }
        }
        const g = gen(3, 4, 5);
        const gVals = [g.next().value, g.next().value, g.next().value, g.next().done];

        [trace.join("|"), outsideNull, ptcSum, gVals.join("|"), finRan].join(" / ");
        "#,
    );
    assert_eq!(
        out,
        "1:2|2:1|2:0|after:0|after:1|after:2 / true / 20100 / 3:3:4|5|7|true / 11"
    );
    assert!(rt.vm.saved_args.is_empty(), "saved_args arena must be empty after eval");
    assert!(rt.vm.stack.is_empty() && rt.vm.frames.is_empty(), "registers and frames must be released after eval");
}

#[test]
fn native_call_over_8_args() {
    let mut rt = JsRuntime::new();
    let sum_fn = rt.register_native_fn("sumAll", 0, |_, _, args| {
        let mut s = 0.0;
        for v in args {
            s += v.as_number().unwrap_or(0.0);
        }
        Ok(JsValue::number(s))
    });
    rt.set_global("sumAll", JsValue::from_obj(sum_fn));
    let out = eval_str(
        &mut rt,
        r#"
        const m8 = Math.max(1, 2, 3, 4, 5, 6, 7, 8);
        const m9 = Math.max(1, 2, 3, 4, 5, 6, 7, 8, 9);
        const m16 = Math.max(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16);
        const arr = [];
        const len20 = arr.push(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20);
        const custom12 = sumAll(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
        const spread15 = Math.max(...arr.slice(0, 15));
        [m8, m9, m16, len20, arr[0], arr[19], custom12, spread15].join(",");
        "#,
    );
    assert_eq!(out, "8,9,16,20,1,20,78,15");
}

#[test]
fn sync_out_stack_trace_lines() {
    let mut rt = JsRuntime::new();
    // Exact line numbers are verified against the source below!
    let src = "\
function leaf(o) {\n\
    let s = 0;\n\
    for (let i = 0; i < 5; i++) s += i;\n\
    return o.missingProp;\n\
}\n\
function mid(o) {\n\
    return leaf(o);\n\
}\n\
function topFn() {\n\
    return mid(null);\n\
}\n\
let trace1 = '';\n\
try {\n\
    topFn();\n\
} catch (e) {\n\
    trace1 = e.stack;\n\
}\n\
let trace2 = '';\n\
try {\n\
    (function() {\n\
        'use strict';\n\
        const x = Object.freeze({ a: 1 });\n\
        x.a = 2;\n\
    })();\n\
} catch (e) {\n\
    trace2 = e.stack;\n\
}\n\
trace1 + ' === ' + trace2;\n";
    let stack = eval_str(&mut rt, src);
    assert!(stack.contains("leaf") && stack.contains(":4"), "expected leaf at line 4 in:\n{stack}");
    assert!(stack.contains("mid") && stack.contains(":7"), "expected mid at line 7 in:\n{stack}");
    assert!(stack.contains("topFn") && stack.contains(":10"), "expected topFn at line 10 in:\n{stack}");
    assert!(stack.contains(":14"), "expected call site at line 14 in:\n{stack}");
    assert!(stack.contains(":23"), "expected frozen SetPropIC throw at line 23 in:\n{stack}");
}

#[test]
fn stress_gc_ic_and_closure_torture() {
    let mut rt = JsRuntime::new();
    rt.set_budget(JsBudget {
        ops_remaining: 5_000_000,
        max_run_time: None,
        max_call_depth: 512,
        max_heap_bytes: 64 << 20,
        max_regex_steps: 100_000,
        enable_shared_array_buffer: true,
        ..JsBudget::default()
    });
    rt.set_stress_gc(true);
    let out = eval_str(
        &mut rt,
        r#"
        function Point(x, y) { this.x = x; this.y = y; }
        Point.prototype.sum = function() { return this.x + this.y; };
        let total = 0;
        for (let i = 0; i < 40; i++) {
            const p = new Point(i, i + 1);
            const fn = (k) => p.sum() + k;
            total += fn(i);
        }
        String(total);
        "#,
    );
    assert_eq!(out, "2380");
}
