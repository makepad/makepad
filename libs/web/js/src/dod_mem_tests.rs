//! Slice DOD-0A: the heap gives a transient spike back, closures that never
//! run cost no IC table, transition shapes build no lookup maps, and Map/Set
//! keep ECMA-262 order and live iterators over a flat hash table.

use crate::bytecode::{FunctionBytecode, CALLEE_IN_POOL};
use crate::gc::{BitSet, GcHeap};
use crate::js_string::JsString;
use crate::object::ObjectKind;
use crate::shape::{ShapeProps, ShapeTable};
use crate::value::{FuncId, ObjId};
use crate::{JsRuntime, JsValue};

fn eval(rt: &mut JsRuntime, src: &str) -> JsValue {
    rt.eval(src, "dod.js").unwrap_or_else(|e| panic!("JS error: {}", rt.describe_exception(&e)))
}

fn eval_string(rt: &mut JsRuntime, src: &str) -> String {
    let v = eval(rt, src);
    rt.to_rust_string(v).unwrap()
}

fn error_of(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "dod.js") {
        Ok(_) => panic!("expected an error from {src}"),
        Err(e) => rt.describe_exception(&e),
    }
}

/// Every free slot is listed once, below the length; every listed slot is
/// free; the allocation bits cover the arena and match it slot for slot.
fn check_arena<T>(name: &str, slots: &[Option<T>], free: &[u32], alloc: &BitSet) {
    assert!(alloc.words.len() * 64 >= slots.len(), "{name}: alloc bits cover the arena");
    let mut listed = vec![false; slots.len()];
    for &i in free {
        let i = i as usize;
        assert!(i < slots.len(), "{name}: free slot {i} is below the length {}", slots.len());
        assert!(slots[i].is_none(), "{name}: free slot {i} is empty");
        assert!(!listed[i], "{name}: free slot {i} listed once");
        listed[i] = true;
    }
    for (i, slot) in slots.iter().enumerate() {
        assert_eq!(slot.is_some(), alloc.get(i), "{name}: alloc bit of slot {i}");
        assert_eq!(slot.is_none(), listed[i], "{name}: empty slot {i} is on the free list");
    }
}

/// Every arena's invariants. The paged ones (`PagedArena::check`): page
/// occupancy, free lists and hints, no empty resident page and no trailing
/// hole (only a sweep empties a slot, and it reclaims what it emptied),
/// alloc and mark bits matching the slots and cut to the pages, and exactly
/// one live rope node per rope string.
pub(crate) fn check_heap(heap: &GcHeap) {
    heap.objects.check("objects", true, |i| heap.alloc_objects.get(i));
    heap.strings.check("strings", true, |i| heap.alloc_strings.get(i));
    let rope_nodes: Vec<usize> =
        heap.strings.iter().filter_map(|(_, s)| if let JsString::Rope { rope_idx, .. } = s { Some(*rope_idx as usize) } else { None }).collect();
    let distinct: std::collections::HashSet<usize> = rope_nodes.iter().copied().collect();
    assert_eq!(distinct.len(), rope_nodes.len(), "no two rope strings share a node");
    assert!(rope_nodes.iter().all(|&i| heap.ropes.is_live(i as u32)), "every rope string's node is live");
    assert_eq!(distinct.len(), heap.ropes.live_count(), "no rope node without its string");
    heap.ropes.check("ropes", true, |i| distinct.contains(&i));
    // Each live side-arena entry belongs to exactly one live object of its
    // kind (DOD-10B-b); a sweep frees the rest and reclaims their pages.
    let (mut arrays, mut closures) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    for (_, o) in heap.objects.iter() {
        match o.kind {
            ObjectKind::Array(a) => assert!(arrays.insert(a.0 as usize), "two arrays share ArrayData {}", a.0),
            ObjectKind::Closure { .. } => {
                if let Some(extra) = o.kind.closure_side() {
                    assert!(closures.insert(extra.0 as usize), "two closures share ClosureData {}", extra.0)
                }
            }
            _ => {}
        }
    }
    heap.arrays.check("arrays", true, |i| arrays.contains(&i));
    heap.closures.check("closures", true, |i| closures.contains(&i));
    let m = &heap.marks;
    for (bits, marks, bound, name) in
        [(&heap.alloc_objects, &m.objects, heap.objects.slot_bound(), "objects"), (&heap.alloc_strings, &m.strings, heap.strings.slot_bound(), "strings")]
    {
        assert!(bits.words.len() <= bound / 64, "{name}: alloc bits cut to the pages");
        assert!(marks.words.len() <= bound / 64, "{name}: mark bits cut to the pages");
    }
    check_arena("bigints", &heap.bigints, &heap.free_bigints, &heap.alloc_bigints);
    check_arena("upvalues", &heap.upvalues, &heap.free_upvalues, &heap.alloc_upvalues);
    check_arena("funcs", &heap.funcs, &heap.free_funcs, &heap.alloc_funcs);
    check_arena("accessors", &heap.accessors, &heap.free_accessors, &heap.alloc_accessors);
    assert_eq!(heap.ic_tables.len(), heap.funcs.len(), "IC tables follow funcs slot for slot");
    for (i, table) in heap.ic_tables.iter().enumerate() {
        if heap.funcs[i].is_none() {
            assert!(table.is_empty(), "dead function {i} keeps no IC table");
        }
    }
}

fn live_ic_tables(heap: &GcHeap) -> usize {
    heap.ic_tables.iter().filter(|t| !t.is_empty()).count()
}

fn closure_func(rt: &mut JsRuntime, src: &str) -> FuncId {
    let v = eval(rt, src);
    match rt.vm.heap.obj(v.as_obj().expect("a function")).kind {
        ObjectKind::Closure { func, .. } => func,
        _ => panic!("{src} is not a closure"),
    }
}

#[test]
fn gc_heap_shrinks_arenas_and_clears_ic_tables_after_transient_spike() {
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    let base_funcs = rt.vm.heap.funcs.len();
    let base_tables = live_ic_tables(&rt.vm.heap);
    let made = eval(
        &mut rt,
        r#"
        var spike = [];
        for (let i = 0; i < 50000; i++) spike.push({ i });
        var closures = [];
        for (let i = 0; i < 5000; i++) {
            const f = new Function("o", "return o.k + " + i);
            f({ k: 1 });
            closures.push(f);
        }
        var ropes = [];
        const head = "0123456789abcdef0123456789abcdef";
        for (let i = 0; i < 20000; i++) ropes.push(head + i);
        spike.length + closures.length + ropes.length
        "#,
    );
    assert_eq!(made.as_number(), Some(75000.0));
    let heap = &rt.vm.heap;
    assert!(heap.objects.live_count() > 50000 && heap.strings.live_count() > 20000, "the spike filled the arenas");
    assert!(heap.funcs.len() >= base_funcs + 5000, "5000 compiled functions");
    assert!(live_ic_tables(heap) >= base_tables + 5000, "each called closure made its IC table");

    eval(&mut rt, "spike = null; closures = null; ropes = null;");
    rt.collect_garbage(None);
    let heap = &rt.vm.heap;
    assert!(heap.objects.resident_slots() < 16384, "objects keep {} slots after the spike", heap.objects.resident_slots());
    assert!(heap.strings.resident_slots() < 16384, "strings keep {} slots after the spike", heap.strings.resident_slots());
    assert_eq!(heap.ropes.resident_pages(), 0, "the dead ropes gave their node pages back");
    assert!(heap.funcs.len() < base_funcs + 64, "funcs arena truncated to {} (base {base_funcs})", heap.funcs.len());
    assert!(heap.ic_tables.capacity() < base_funcs + 4096, "IC table list gave its capacity back");
    assert!(live_ic_tables(heap) <= base_tables + 16, "dead closures' IC tables cleared");
    check_heap(heap);
    let live_bytes = heap.allocated_bytes;
    assert!(live_bytes < 8 * 1024 * 1024, "live bytes {live_bytes} after the spike");

    // The truncated arenas take new work, old ids are never handed out twice.
    let out = eval_string(
        &mut rt,
        r#"
        var again = [];
        for (let i = 0; i < 3000; i++) again.push({ s: "item-" + i, f: new Function("return " + i) });
        let sum = 0;
        for (const e of again) sum += e.f();
        again[2999].s + ":" + sum
        "#,
    );
    assert_eq!(out, format!("item-2999:{}", (0..3000).sum::<i32>()));
    let ids: std::collections::HashSet<_> = rt.vm.heap.objects.iter().map(|(i, _)| i).collect();
    assert_eq!(ids.len(), rt.vm.heap.objects.live_count(), "every live object has one slot");
    check_heap(&rt.vm.heap);
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    assert_eq!(eval_string(&mut rt, "again[1234].s + again[1234].f()"), "item-12341234");
}

#[test]
fn function_bytecode_size_is_at_most_128_bytes_and_lazy_ic_table() {
    let size = std::mem::size_of::<FunctionBytecode>();
    assert!(size <= 128, "FunctionBytecode is {size} bytes");
    let mut rt = JsRuntime::new();
    let never = closure_func(&mut rt, "function never(o) { var s = o.a + o.b.c; for (var i = 0; i < o.n; i++) s += o.list[i].v * o.k; return s + o.d.e + o.g; } never");
    let called = closure_func(&mut rt, "function called(o) { return o.x + o.y; } called");
    let heap = &rt.vm.heap;
    assert!(heap.func(never).lazy().is_some() && heap.func(never).ic_atoms.is_empty(), "never is a stub: no IC sites");
    assert!(heap.ic_tables[never.0 as usize].is_empty(), "an uncalled closure has no IC table");
    assert!(heap.ic_tables[called.0 as usize].is_empty(), "nor does one before its first call");
    assert_eq!(eval(&mut rt, "called({ x: 2, y: 3 })").as_number(), Some(5.0));
    let heap = &rt.vm.heap;
    assert_eq!(heap.ic_tables[called.0 as usize].len(), heap.func(called).ic_atoms.len(), "first call made the table");
    assert!(heap.ic_tables[never.0 as usize].is_empty(), "never still has none");
    rt.collect_garbage(None);
    assert!(rt.vm.heap.ic_tables[never.0 as usize].is_empty() && !rt.vm.heap.ic_tables[called.0 as usize].is_empty());

    // Both names use source spans, even when the error spells one differently.
    // Both functions are compiled by their first (failing) call.
    let plain = closure_func(&mut rt, "function plain() { var o = {}; return o.f(); } plain");
    let quoted = closure_func(&mut rt, "function quoted() { return 'abc'.nope(); } quoted");
    assert!(error_of(&mut rt, "plain()").contains("o.f is not a function (it is undefined)"));
    assert!(error_of(&mut rt, "quoted()").contains("\"abc\".nope is not a function (it is undefined)"));
    let heap = &rt.vm.heap;
    let cold = heap.func(plain).cold.as_deref().expect("plain has cold metadata");
    assert!(cold.callee_pool.is_empty() && cold.callee_src.is_some(), "o.f is named by its source span");
    assert!(cold.callee_spans.iter().all(|&(_, _, end)| end & CALLEE_IN_POOL == 0));
    let cold = heap.func(quoted).cold.as_deref().expect("quoted has cold metadata");
    assert!(cold.callee_pool.is_empty());
    let &[(_, start, end)] = &*cold.callee_spans else { panic!("expected exactly one quoted callee") };
    assert_eq!(&heap.str(cold.callee_src.unwrap())[start as usize..end as usize], "'abc'.nope");
    let msg = error_of(&mut rt, "var o = {}; o.f()");
    assert!(msg.contains("o.f is not a function (it is undefined)"), "{msg}");
    let msg = error_of(&mut rt, "var q = { a: { n: 5 } };\nq.a?.n(...[1])");
    assert!(msg.contains("q.a?.n is not a function (it is 5)"), "{msg}");
    let msg = error_of(&mut rt, "var t = { s: 'x' }; t.s`a`");
    assert!(msg.contains("t.s is not a function (it is the string \"x\")"), "{msg}");
    let msg = error_of(&mut rt, "var w = { m: 1 }; new w . m ()");
    assert!(msg.contains("w.m is not a constructor (it is 1)"), "{msg}");
}

#[test]
fn callee_messages_agree_for_source_spans_and_pooled_names() {
    let mut rt = JsRuntime::new();
    for (body, expected) in [
        (r#"var a = {x: 4}; a [ "x" ] (1)"#, "a.x is not a function (it is 4)"),
        ("var f = () => () => 7; f()()()", "7 is not a function"),
        ("var f = () => () => ({}); f()().m()", "f(...)(...).m is not a function (it is undefined)"),
        ("var a = {b: {c: 5}}; a?.b.c?.(1)", "a?.b.c is not a function (it is 5)"),
        ("class A { m() { super.m() } } new A().m()", "super.m is not a function (it is undefined)"),
        ("var a = {}; a?.['abcdefghijklmnopqrstuvwxyz']()", "a?.[\"abcdefghijklmnopqrstuvwx\"] is not a function (it is undefined)"),
        ("var t = {s: 3}; t . s`a`", "t.s is not a function (it is 3)"),
        ("var w = {m: 1}; new w . m ()", "w.m is not a constructor (it is 1)"),
        (r#"eval("(function() { '\uD800'.missing() })()")"#, "(...).missing is not a function (it is undefined)"),
    ] {
        let script = format!("try {{ {body} }} catch (e) {{ e.message }}");
        let function = format!("(function() {{ try {{ {body} }} catch (e) {{ return e.message }} }})()");
        assert_eq!(eval_string(&mut rt, &script), expected, "{script}");
        assert_eq!(eval_string(&mut rt, &function), expected, "{function}");
    }
}

#[test]
fn shape_table_intermediate_transitions_allocate_zero_lookup_maps() {
    let mut rt = JsRuntime::new();
    let v = eval(
        &mut rt,
        r#"
        var first = {}, second = {};
        for (let i = 0; i < 100; i++) first["p" + i] = i;
        for (let n = 0; n < 15; n++) {
            var o = {};
            for (let i = 0; i < 100; i++) o["p" + i] = i * 2;
            if (n === 0) second = o;
        }
        first
        "#,
    );
    let obj: ObjId = v.as_obj().unwrap();
    let shapes = &rt.vm.heap.shapes;
    let last = rt.vm.heap.obj(obj).shape();
    assert!(!shapes.is_dictionary(last));
    assert_eq!(shapes.prop_count(last), 100);
    let mut chain = 0;
    let mut cur = shapes.get(last).parent;
    while let Some(id) = cur {
        let shape = shapes.get(id);
        assert!(shape.lookup.get().is_none(), "transition shape with {} props built a lookup map", shape.props.len());
        assert!(matches!(shape.props, ShapeProps::Shared(_)), "a transition shape shares an exact-fit slice");
        chain += 1;
        cur = shape.parent;
    }
    assert_eq!(chain, 100, "one transition per property, down to the root");
    let atoms: Vec<_> = (0..100).map(|i| rt.vm.atoms.lookup(&format!("p{i}")).expect("atom")).collect();
    let shape = rt.vm.heap.shapes.get(last);
    for (i, &atom) in atoms.iter().enumerate() {
        assert_eq!(shape.find(atom), Some(i), "p{i} is slot {i}");
        assert_eq!(shape.props[i].slot as usize, i);
    }
    assert!(shape.lookup.get().is_some(), "a shape read often builds its map");
    assert_eq!(shape.find(rt.vm.atoms.lookup("constructor").unwrap()), None);
    assert_eq!(eval_string(&mut rt, "first.p57 + ',' + second.p99 + ',' + Object.keys(second).length"), "57,198,100");
    // A clone (a `VmTemplate`) copies no map.
    let table: ShapeTable = rt.vm.heap.shapes.clone();
    assert!(table.get(last).lookup.get().is_none());
    assert_eq!(table.get(last).find(atoms[42]), Some(42));
    // A dictionary shape stays exact through delete and re-add.
    let out = eval_string(&mut rt, "delete first.p3; first.p3 = 'x'; [first.p2, first.p3, first.p4, Object.keys(first).indexOf('p3')].join()");
    assert_eq!(out, "2,x,4,99");
}

#[test]
fn map_and_set_flat_table_preserves_insertion_order_live_iterators_and_delete_reinsert() {
    let mut rt = JsRuntime::new();
    let out = eval_string(
        &mut rt,
        r#"
        var out = [];
        var m = new Map([[1, 'a'], [2, 'b'], [3, 'c']]);
        var seen = [];
        for (const [k] of m) { seen.push(k); if (k === 1) { m.delete(2); m.set(2, 'B'); } }
        out.push(seen.join(''), [...m.values()].join(''));
        var z = new Map();
        z.set(-0, 'zero');
        out.push(z.get(0), Object.is([...z.keys()][0], 0), z.has(-0));
        z.set(NaN, 'nan');
        out.push(z.get(0 / 0), z.get(Number.NaN), z.size);
        z.set(0, 'again');
        out.push(z.size, z.get(-0));
        var s = new Set([1, 2, 3]);
        var it = s.values();
        it.next();
        s.clear();
        s.add(9);
        out.push(it.next().value, s.size, it.next().done);
        var visits = [];
        var f = new Set(['a', 'b', 'c']);
        f.forEach(function (v) { visits.push(v); if (v === 'a') { f.delete('b'); f.add('d'); } });
        out.push(visits.join(''));
        var big = new Map();
        for (let i = 0; i < 1000; i++) big.set('k' + i, i);
        for (let i = 0; i < 1000; i += 2) big.delete('k' + i);
        for (let i = 0; i < 10; i++) big.set('k' + i * 2, -i);
        var keys = [...big.keys()];
        out.push(big.size, keys[0], keys[499], keys[500], keys[509], big.get('k18'), big.has('k1000'));
        var mixed = new Set([1, '1', 1n, true, null, undefined, {}]);
        out.push(mixed.size, mixed.has(1), mixed.has('1'), mixed.has(1n), mixed.has(2n));
        big.clear();
        out.push(big.size, big.get('k1'), [...big].length);
        out.join('|')
        "#,
    );
    assert_eq!(
        out,
        "132|acB|zero|true|true|nan|nan|2|2|again|9|1|true|acd|510|k1|k999|k0|k18|-9|false|7|true|true|true|false|0||0"
    );

    // The table itself: no allocation per key, power-of-two heads at <= 3/4
    // load, and a cleared table drops its heads.
    let data = |rt: &JsRuntime, v: JsValue| match &rt.vm.heap.obj(v.as_obj().unwrap()).kind {
        ObjectKind::Map(d) | ObjectKind::Set(d) => (d.entries.len(), d.heads.len(), d.links.len(), d.size),
        _ => unreachable!(),
    };
    let t = eval(&mut rt, "var t = new Set(); for (let i = 0; i < 100; i++) t.add(i); t");
    let (entries, heads, links, size) = data(&rt, t);
    assert_eq!((entries, links, size), (100, 100, 100));
    assert!(heads.is_power_of_two() && size * 4 <= heads * 3, "{heads} heads for {size} keys");
    // The collector compacts tombstones when nothing iterates the table...
    eval(&mut rt, "for (let i = 0; i < 90; i++) t.delete(i);");
    rt.collect_garbage(None);
    let t = eval(&mut rt, "t");
    assert_eq!(data(&rt, t).0, 10, "tombstones compacted");
    assert_eq!(eval_string(&mut rt, "[...t].join() + ':' + t.has(95) + t.has(5)"), "90,91,92,93,94,95,96,97,98,99:truefalse");
    // ...and keeps them while an iterator holds a position.
    eval(&mut rt, "var u = new Set(); for (let i = 0; i < 40; i++) u.add(i); var live = u.values(); live.next(); live.next(); for (let i = 0; i < 39; i++) u.delete(i);");
    rt.collect_garbage(None);
    let u = eval(&mut rt, "u");
    assert_eq!(data(&rt, u).0, 40, "a live iterator keeps positions");
    assert_eq!(eval_string(&mut rt, "u.add(100); [live.next().value, live.next().value, live.next().done].join()"), "39,100,true");
    let cleared = eval(&mut rt, "u.clear(); u");
    assert_eq!(data(&rt, cleared).1, 0, "a cleared table holds no heads");

    // Repeated clear + reinsert under a live iterator stays O(live) and preserves
    // post-clear entries without corrupting bucket chains or losing tombstones.
    let repeat_out = eval_string(
        &mut rt,
        r#"
        var r = new Map();
        for (let i = 0; i < 500; i++) r.set('init' + i, i);
        var rit = r.entries();
        rit.next();
        for (let round = 0; round < 50; round++) {
            r.clear();
            r.clear();
            r.set('r' + round, round);
        }
        [r.size, rit.next().value[0], rit.next().done].join(':')
        "#,
    );
    assert_eq!(repeat_out, "1:r49:true");
}

#[test]
fn direct_mark_shape_retains_parent_across_gc_and_slot_reuse() {
    let mut rt = JsRuntime::new();
    // Create a multi-step shape chain and discard its objects so intermediate
    // shapes can be freed and reused, while `realm.regexp_match_shape` (rooted
    // directly via `mark_shape`) keeps its own `Atom::INDEX` parent alive.
    eval(
        &mut rt,
        r#"
        for (let n = 0; n < 20; n++) {
            var tmp = {};
            for (let k = 0; k < 5; k++) tmp["tmp_" + n + "_" + k] = k;
        }
        "#,
    );
    rt.collect_garbage(None);
    // Allocate new shapes that would reuse freed slots, then run a second GC
    // and verify RegExp exec match object still has both `index` and `input`.
    eval(
        &mut rt,
        r#"
        var keep = {};
        for (let k = 0; k < 10; k++) keep["reused_" + k] = k;
        "#,
    );
    rt.collect_garbage(None);
    let out = eval_string(&mut rt, "var m = /b/.exec('abc'); m.index + ':' + m.input + ':' + keep.reused_9");
    assert_eq!(out, "1:abc:9");
    // Also verify `VmTemplate::capture` recalculates stats after dropping lookup maps.
    let warmed = eval(&mut rt, "var w = {}; for (let i = 0; i < 20; i++) w['q' + i] = i; w");
    let w_shape = rt.vm.heap.obj(warmed.as_obj().unwrap()).shape();
    let q5 = rt.vm.atoms.lookup("q5").unwrap();
    for _ in 0..12 {
        assert_eq!(rt.vm.heap.shapes.get(w_shape).find(q5), Some(5));
    }
    assert!(rt.vm.heap.shapes.get(w_shape).lookup.get().is_some());
    rt.collect_garbage(None);
    let cloned_shapes = rt.vm.heap.shapes.clone();
    assert!(cloned_shapes.get(w_shape).lookup.get().is_none());
    assert!(rt.vm.heap.shapes.live_bytes() >= cloned_shapes.live_bytes());
}

// ---- DOD-10: lazy inner functions and collection pacing ----

/// A body with locals, control flow and property accesses.
const BODY: &str = "var s = o.a + o.b.c; for (var i = 0; i < o.n; i++) s += o.list[i].v * o.k; return s + o.d.e + o.g;";
const ARG: &str = "{ a: 1, b: { c: 2 }, n: 3, list: [{ v: 1 }, { v: 2 }, { v: 3 }], k: 10, d: { e: 4 }, g: 5 }";

fn is_stub(rt: &JsRuntime, f: FuncId) -> bool {
    let code = rt.vm.heap.func(f);
    let stub = code.lazy().is_some();
    if stub {
        assert!(code.ops.is_empty() && code.consts.is_empty() && code.ic_atoms.is_empty(), "a stub has no code");
        assert!(code.children.is_empty() && code.frame_size == 0, "a stub has no child ids or registers");
        assert!(code.source().is_some(), "a stub keeps its source");
    } else {
        assert!(!code.ops.is_empty(), "compiled code has ops");
    }
    stub
}

#[test]
fn lazy_inner_functions_defer_bytecode_until_first_call_and_preserve_early_syntax_errors() {
    let mut rt = JsRuntime::new();
    let src = "var log = [];
        function outer(k) {
            if (k < 0) { var o = log; {BODY} }
            function a(o) { {BODY} }
            function b(o) { {BODY} }
            const c = (o) => { log.push(k); {BODY} };
            return [a, b, c];
        }
        outer"
        .replace("{BODY}", BODY);
    let base = rt.lazy_func_stats().total;
    let outer = closure_func(&mut rt, &src);
    assert!(is_stub(&rt, outer), "outer is a stub before its first call");
    let pre = &rt.vm.heap.func(outer).lazy().unwrap().pre;
    assert_eq!(pre.kids.len(), 3, "the validated children have source spans");
    let child_bytes = pre.kids.iter().map(|k| k.end - k.start).sum::<u32>();
    let own_bytes = pre.end - pre.start - child_bytes;
    let skipped_bytes = pre.kids.iter().map(|k| k.end - k.parse.resume_at).sum::<u32>();
    let read_bytes = pre.end - pre.parse.resume_at - skipped_bytes;
    let s0 = rt.lazy_func_stats();
    assert_eq!(s0.total, base + 2, "only the script and outer have ids");
    assert_eq!((s0.uncompiled, s0.compiled_on_demand), (1, 0));

    // `name`, `length` and `toString` read the stub: nothing compiles.
    assert_eq!(eval_string(&mut rt, "[outer.name, outer.length, String(outer).slice(0, 17)].join()"), "outer,1,function outer(k)");
    let counts = |rt: &JsRuntime| (rt.lazy_func_stats().uncompiled, rt.lazy_func_stats().compiled_on_demand);
    assert_eq!(counts(&rt), (s0.uncompiled, 0), "reading name, length and source compiles nothing");

    // The first call compiles outer alone; its children stay stubs.
    let before = rt.vm.heap.allocated_bytes;
    let stats = rt.parse_stats();
    let first_new_slot = rt.vm.heap.funcs.len();
    eval(&mut rt, "var fns = outer(7)");
    let call = rt.parse_stats().since(stats);
    assert_eq!(call.lazy_reparsed_bytes, u64::from(read_bytes));
    assert!(call.lazy_reparsed_bytes <= u64::from(own_bytes) + 64, "{call:?}");
    assert_eq!((call.funcs_compiled, call.stubs_made, call.lazy_compiles), (2, 3, 1));
    let s1 = rt.lazy_func_stats();
    assert_eq!((s1.compiled_on_demand, s1.uncompiled), (1, 3), "only outer compiled on demand");
    assert!(!is_stub(&rt, outer) && rt.vm.heap.allocated_bytes > before, "outer's code is counted");
    let kids = rt.vm.heap.func(outer).children.to_vec();
    assert_eq!(kids.len(), 3);
    assert!(kids.iter().all(|&k| k.0 as usize >= first_new_slot && is_stub(&rt, k)), "outer installed three new stubs");
    assert_eq!(eval_string(&mut rt, "[fns[0].name+fns[0].length, fns[1].name+fns[1].length, fns[2].name+fns[2].length].join()"), "a1,b1,c1");
    assert_eq!(counts(&rt), (s1.uncompiled, 1));

    // A collection keeps stubs, their source and their names.
    rt.collect_garbage(None);
    check_heap(&rt.vm.heap);
    assert!(kids.iter().all(|&k| is_stub(&rt, k)), "a collection compiles nothing");

    // Each closure compiles on its first call, once, through every call path.
    assert_eq!(eval(&mut rt, &format!("fns[2]({ARG})")).as_number(), Some(72.0));
    assert!(!is_stub(&rt, kids[2]) && is_stub(&rt, kids[0]) && is_stub(&rt, kids[1]));
    assert_eq!(eval(&mut rt, &format!("fns[0].call(null, {ARG}) + fns[0]({ARG})")).as_number(), Some(144.0));
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 3, "outer, c and a: a compiled once for two calls");
    assert_eq!(eval(&mut rt, &format!("Reflect.apply(fns[1], null, [{ARG}])")).as_number(), Some(72.0), "a native caller");
    assert!(kids.iter().all(|&k| !is_stub(&rt, k)));
    assert_eq!(eval_string(&mut rt, &format!("outer(8)[2]({ARG}) + ':' + log.join()")), "72:7,8", "new closures share the compiled body");
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 4);
    check_heap(&rt.vm.heap);

    // Early errors in functions that never run still fail at parse time.
    let early = [
        "function i() { let a; var a; }",
        "return () => { break; };",
        "function i() { 'use strict'; var eval; }",
        "class A { m() { super(); } }",
        "function i() { x: for (;;) continue y; }",
        "function i() { return /[z-a]/; }",
        "'use strict'; function i() { return 010; }",
        "function i() { yield 1; }",
        "const f = (a, a) => 1;",
        "function i() { 'use strict'; with (o) {} }",
        "class A { m() { return this.#q; } }",
        "function i() { return () => { new.target = 1; }; }",
        "async function i() { function j() { await 1; } }",
        "let a; { var a; }",
        "'use strict'; delete x;",
        "({a=1});",
        "({__proto__:1,__proto__:2});",
        "class A { m() { () => super(); } }",
        "class A { #a; m() { return () => this.#b; } }",
        "try {} catch (e) { let e; }",
        "L: { continue L; }",
        "class C { x = () => arguments; }",
        "let [a, a] = [];",
        "for (let x of []) { var x; }",
        "switch (1) { case 1: let a; case 2: let a; }",
        "switch (1) { case 1: using x = null; }",
    ];
    for bad in early {
        let src = format!("var ranBefore = 1;\nfunction host() {{ function deeper() {{ {bad} }} }}");
        let msg = error_of(&mut rt, &src);
        assert!(msg.contains("SyntaxError"), "`{bad}` is an early error: {msg}");
        assert_eq!(eval_string(&mut rt, "typeof ranBefore"), "undefined", "`{bad}`: the script did not start");
        let err = rt.compile_module(&src, "early.mjs").unwrap_err();
        assert_eq!(rt.exception_error_name(&err).as_deref(), Some("SyntaxError"), "module: {bad}");
    }
    // A surrounding ordinary function would supply the missing new.target.
    for bad in ["var f = () => new.target;", "var f = () => () => new.target;"] {
        let msg = error_of(&mut rt, &format!("var ranBefore = 1; {bad}"));
        assert!(msg.contains("SyntaxError"), "{bad}: {msg}");
        assert_eq!(eval_string(&mut rt, "typeof ranBefore"), "undefined");
    }
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 4, "nothing compiled on demand for a failing script");
}

#[test]
fn lazy_missing_free_names_do_not_silently_become_globals() {
    use std::rc::Rc;
    for expr in ["missing", "() => missing"] {
        let mut rt = JsRuntime::new();
        let id = closure_func(&mut rt, &format!("var missing = 1; function read() {{ return {expr}; }} read"));
        // Model a missed reference in either the function or its child.
        let code = Rc::get_mut(rt.vm.heap.funcs[id.0 as usize].as_mut().unwrap()).unwrap();
        let body = code.cold.as_mut().unwrap().lazy.as_mut().unwrap();
        let pre = Rc::get_mut(&mut body.pre).unwrap();
        assert_eq!(pre.free.len(), 1);
        pre.free = Box::new([]);
        let message = error_of(&mut rt, "read()");
        assert!(message.contains("SyntaxError") && message.contains("missed capture 'missing'"), "{message}");
    }
}

#[test]
fn skim_releases_sibling_bodies_and_resets_expression_flags() {
    let siblings = "unused = function() { (unused); return [1,2,3,4,5,6,7,8,9]; };".repeat(80);
    let source = format!("function parent() {{ let unused; {siblings} return () => (1 + 2); }} parent()()");
    let mut lazy = JsRuntime::new();
    let mut eager = JsRuntime::new();
    eager.set_lazy_functions(false);
    for rt in [&mut lazy, &mut eager] {
        assert_eq!(eval(rt, &source).as_number(), Some(3.0));
    }
    assert!(lazy.parse_stats().peak_ast_nodes * 2 < eager.parse_stats().peak_ast_nodes);
    // The same arena slots now hold unparenthesized destructuring targets.
    assert_eq!(eval(&mut lazy, "function f(){(a);([b]);} let one; [one] = [1]; one").as_number(), Some(1.0));
}

#[test]
fn lazy_seek_resumes_at_the_childs_last_line() {
    let mut rt = JsRuntime::new();
    let outer = closure_func(&mut rt, "function outer(){\n var k = function(){\n\n};\n throw new Error('x') } outer");
    assert!(is_stub(&rt, outer));
    let stack = eval_string(&mut rt, "try { outer() } catch (e) { e.stack }");
    assert!(stack.contains("outer (dod.js:5)"), "{stack}");
    let child = rt.vm.heap.func(outer).children[0];
    assert!(is_stub(&rt, child));
}

#[test]
fn lazy_subtree_keeps_grandchild_names_alive_through_collection() {
    let mut rt = JsRuntime::new();
    let outer = closure_func(&mut rt, "function outer() {
        return function middle(uniqueBinding) { return function uniqueLeaf() { return uniqueBinding; }; };
    } outer");
    let names = ["uniqueBinding", "uniqueLeaf"].map(|s| (s, rt.vm.atoms.lookup(s).unwrap()));
    assert!(is_stub(&rt, outer));
    rt.collect_garbage(None);
    for (name, id) in names {
        assert_eq!(rt.vm.atoms.lookup(name), Some(id), "{name} survives in the grandchild");
    }
    eval(&mut rt, "var leaf = outer()(42);");
    rt.collect_garbage(None);
    assert_eq!(eval_string(&mut rt, "leaf.name + ':' + leaf()"), "uniqueLeaf:42");
    check_heap(&rt.vm.heap);
}

#[test]
fn lazy_first_call_saves_arguments_before_mutating_a_parameter() {
    let mut rt = JsRuntime::new();
    let change = closure_func(&mut rt, "function change(a) {
        let step = 2; let bump = () => a += step; bump(); return [change.arguments[0], a].join();
    } change");
    assert!(is_stub(&rt, change));
    assert_eq!(eval_string(&mut rt, "change(40)"), "40,42");
    assert!(rt.vm.heap.func(change).mutates_param());
    assert_eq!(eval_string(&mut rt, "change(20)"), "20,22");
}

/// Runs `src` with the eager and the lazy compiler and returns the result
/// or the exception, as text.
fn run_both(eager: &mut JsRuntime, lazy: &mut JsRuntime, src: &str) -> (String, String) {
    let pad = "if (pad) { pad.a = pad.b + pad.c * pad.d - pad.e; pad.f = [pad.g, pad.h, pad.i]; }";
    let src = src.replace('$', pad);
    let run = |rt: &mut JsRuntime| match rt.eval(&src, "lazy.js") {
        Ok(v) => rt.to_rust_string(v).unwrap(),
        Err(e) => rt.describe_exception(&e),
    };
    (run(eager), run(lazy))
}

#[test]
fn lazy_nested_closures_capture_upvalues_and_to_string_identically() {
    let mut eager = JsRuntime::new();
    eager.set_lazy_functions(false);
    let mut lazy = JsRuntime::new();
    eval(&mut eager, "var pad = null");
    eval(&mut lazy, "var pad = null");
    let cases: &[(&str, &str)] = &[
        // Captures from every level of a 3-deep nest; writes seen by siblings.
        ("function mk(a) {$ let b = a * 2; function mid(c) {$ let d = c + b; return function inner(e) {$ a++; return [a, b, c, d, e].join(); }; } return mid; }
          const m = mk(1); const i1 = m(10), i2 = m(20); [i1(5), i2(6), i1(7)].join('|')", "2,2,10,12,5|3,2,20,22,6|4,2,10,12,7"),
        // A fresh binding per `for (let ...)` iteration, at top level and inside a stub.
        ("const fs = []; for (let i = 0; i < 3; i++) fs.push(() => {$ return i; });
          function loop() {$ const out = []; for (let j = 0; j < 3; j++) out.push(function () {$ return j * 10; }); return out; }
          [...fs.map(f => f()), ...loop().map(f => f())].join()", "0,1,2,0,10,20"),
        // Arrows see the enclosing this, arguments and new.target.
        ("function F() {$ this.v = 3; this.g = () => {$ return [this.v, arguments.length, new.target === F].join(); }; }
          new F(1, 2).g.call({ v: 9 })", "3,2,true"),
        // A named function expression's own binding: immutable, shadowable.
        ("var fact = function f(n) {$ return n <= 1 ? 1 : n * f(n - 1); }; var g2 = fact; fact = null;
          var nfe = function h() {$ h = 1; return typeof h; }; var sh = function q() {$ var q = 2; return q; };
          [g2(5), nfe(), sh()].join()", "120,function,2"),
        // Parameter scope apart from the body's vars; TDZ through a closure.
        ("function dp(a, b = () => {$ return a; }, c = b()) {$ var a = 9; return [a, b(), c].join(); }
          function tdz() {$ try { inner(); let late = 1; function inner() {$ return late; } } catch (e) { return e.name; } }
          [dp(1), tdz()].join('|')", "9,1,1|ReferenceError"),
        // Methods, accessors, super from an arrow, private names, static.
        ("class A0 { constructor(x) { this.x = x; } m() {$ return this.x; } get g() {$ return this.x * 2; } static s() {$ return 's'; } }
          class B0 extends A0 { #p = 5; m() {$ return super.m() + this.#p; } arrow() {$ return (() => {$ return super.g; })(); } }
          const b0 = new B0(3); [b0.m(), b0.arrow(), B0.s()].join()", "8,6,s"),
        // Generators, async functions, closures over catch and block bindings.
        ("function* gen(n) {$ for (let i = 0; i < n; i++) yield () => {$ return i; }; }
          function cb() {$ try { throw 1; } catch (e) { var f = () => {$ return e; }; } { function blk() {$ return 'blk'; } } return f() + blk(); }
          async function af() {$ return 1; }
          [...gen(3)].map(f => f()).join() + ':' + cb() + ':' + (af() instanceof Promise)", "0,1,2:1blk:true"),
        // Source text, name and length of stubs (never called) and of compiled code.
        ("function never2(a, b = 1, ...r) {$ return a + b; }
          function outer2() {$ return [function   spaced ( a, b = 1 ) { return a /* c */ }, (x, ...r) => x, { m(a, b) {$ } }.m]; }
          [never2, ...outer2()].map(f => [f.name, f.length, String(f)].join('#')).join('\\n')", ""),
        // eval and with keep their functions compiled eagerly; results agree.
        ("function ev(a) {$ return eval('a + 1') + (function () {$ return eval('typeof a'); })(); }
          function w(o) {$ with (o) { return (() => {$ return x; })(); } }
          [ev(1), w({ x: 'wx' })].join()", "2number,wx"),
        // A grandchild's eval reaches bindings absent from its free-name list.
        ("function throughEval(x) {$ let y = 2; function middle() {$ return (z = eval('x += y')) => z; }
          const update = middle(); return [update(), update(), x].join(); } throughEval(3)", "5,7,7"),
        ("function fieldEval(x) {$ let y = 2; return class { field = () => eval('x += y'); }; }
          const Child = fieldEval(1), child = new Child(); [child.field(), child.field()].join()", "3,5"),
        // Sloppy and strict this, mapped arguments, strict inherited by inner functions.
        ("function sl() {$ return typeof this; } function am(a) {$ arguments[0] = 9; return a; }
          function st() { 'use strict';$ return (function () {$ return this === undefined; })(); }
          [sl(), am(1), st()].join()", "object,9,true"),
        // A class field initializer's arrow.
        ("class C0 { f = () => {$ return this.v; }; v = 4; } new C0().f()", "4"),
        // Errors thrown from a deferred body report the same line.
        ("function thrower() {$\n  return null.boom;\n}\nfunction wrap() {$ return thrower(); }\nwrap()", ""),
    ];
    for &(src, want) in cases {
        let (e, l) = run_both(&mut eager, &mut lazy, src);
        assert_eq!(l, e, "lazy and eager agree on:\n{src}");
        if !want.is_empty() {
            assert_eq!(e, want, "{src}");
        }
    }
    let (e, l) = (eager.lazy_func_stats(), lazy.lazy_func_stats());
    assert!(e.uncompiled == 0 && e.compiled_on_demand == 0, "eager has no stubs: {e:?}");
    assert!(l.compiled_on_demand >= 20 && l.uncompiled >= 1, "the cases ran deferred compiles: {l:?}");
    let (e, l) = run_both(&mut eager, &mut lazy, "String(never2)");
    assert!(l == e && e.starts_with("function never2(a, b = 1, ...r) {if (pad)"), "{e}");
}

thread_local! {
    /// What `probe()` saw at most: object slot bound and resident slots,
    /// string slot bound and resident slots, allocated bytes.
    static PEAK: std::cell::Cell<[usize; 5]> = const { std::cell::Cell::new([0; 5]) };
}

fn probe_peak(cx: &mut crate::vm::JsContext<'_>, _: JsValue, _: &[JsValue]) -> Result<JsValue, crate::JsException> {
    let h = &cx.vm.heap;
    let now = [h.objects.slot_bound(), h.objects.resident_slots(), h.strings.slot_bound(), h.strings.resident_slots(), h.allocated_bytes];
    PEAK.with(|p| p.set(std::array::from_fn(|i| p.get()[i].max(now[i]))));
    Ok(JsValue::UNDEFINED)
}

#[test]
fn gc_pacing_reclaims_transient_concat_spikes_before_arena_explosion() {
    use crate::gc::{OBJECT_BYTES, STRING_BYTES};
    use crate::paged_arena::PAGE_SIZE;
    const MIB: usize = 1024 * 1024;
    let mut rt = JsRuntime::new();
    let probe = rt.register_native_fn("probe", 0, probe_peak);
    rt.set_global("probe", JsValue::from_obj(probe));
    // 32 MiB of live text and 20k live objects: a 2x trigger would let the
    // spike below allocate all its objects before collecting once.
    eval(&mut rt, "var keep = []; for (let i = 0; i < 32; i++) keep.push(String.fromCharCode(65 + i).repeat(1 << 20));
        var objs = []; for (let i = 0; i < 20000; i++) objs.push({ i });");
    rt.collect_garbage(None);
    let heap = &rt.vm.heap;
    let live = heap.allocated_bytes;
    let headroom = heap.next_gc_threshold - live;
    let live_objects = heap.objects.live_count();
    let live_strings = heap.strings.live_count();
    let (objects0, strings0, runs) = (heap.objects.slot_bound(), heap.strings.slot_bound(), heap.gc_runs);
    assert!(live >= 32 * MIB, "live {live}");
    assert!(headroom <= (live / 4).max(8 * MIB) && headroom < live / 2, "paced headroom {headroom} for {live} live");

    // The spike: string concatenation and a short-lived object per step,
    // two and a half headrooms of objects alone, in one script.
    let steps = (5 * headroom / (2 * OBJECT_BYTES)).div_ceil(2000) * 2000;
    PEAK.with(|p| p.set([0; 5]));
    let out = eval_string(
        &mut rt,
        &format!(
            "function spike(rounds) {{
                let total = 0;
                for (let r = 0; r < rounds; r++) {{
                    let s = '';
                    for (let i = 0; i < 2000; i++) {{
                        s += 'x' + i;
                        const t = {{ r, i, len: s.length }};
                        total = (total + t.len) % 1000003;
                        if ((i & 127) === 0) probe();
                    }}
                    total = (total + s.length) % 1000003;
                }}
                return total;
            }}
            spike({}) + ':' + keep[31].length + ':' + objs[19999].i",
            steps / 2000
        ),
    );
    let mut total = 0u64;
    for _ in 0..steps / 2000 {
        let mut len = 0u64;
        for i in 0..2000u64 {
            len += 1 + i.to_string().len() as u64;
            total = (total + len) % 1000003;
        }
        total = (total + len) % 1000003;
    }
    assert_eq!(out, format!("{total}:{}:19999", 1 << 20), "the spike computed the right thing");

    let [obj_len, obj_cap, str_len, str_cap, peak_bytes] = PEAK.with(|p| p.get());
    let heap = &rt.vm.heap;
    let collections = heap.gc_runs - runs;
    let slack = 2 * MIB;
    assert!(collections >= 2, "the spike collected at safepoints inside the script ({collections} collections)");
    assert!(peak_bytes <= live + headroom + slack, "peak {peak_bytes} bytes for {live} live and {headroom} headroom");
    // Slot bounds grow a page at a time: a bound rounds up to a whole page.
    let object_bound = objects0.max(live_objects + 64 + (headroom + slack) / OBJECT_BYTES).next_multiple_of(PAGE_SIZE);
    assert!(obj_len <= object_bound, "object arena peaked at {obj_len} slots (bound {object_bound}, {steps} spike objects)");
    assert!(obj_len - live_objects < steps * 3 / 5, "the arena never held most of the spike's {steps} objects at once ({obj_len} slots)");
    assert!(obj_cap < 524_288 && obj_cap <= obj_len, "object arena kept {obj_cap} resident slots for a bound of {obj_len}");
    let string_bound = strings0.max(live_strings + 2 * 2000 + 64 + (headroom + slack) / STRING_BYTES).next_multiple_of(PAGE_SIZE);
    assert!(str_len <= string_bound, "string arena peaked at {str_len} slots (bound {string_bound})");
    assert!(str_cap < 524_288 && str_cap <= str_len, "string arena kept {str_cap} resident slots for a bound of {str_len}");

    // Back to the live set; a full collection's pause is reported, not pinned.
    let t = std::time::Instant::now();
    rt.collect_garbage(None);
    let pause = t.elapsed();
    let heap = &rt.vm.heap;
    eprintln!(
        "gc pacing: {} MiB live, {} KiB headroom, spike of {steps} steps took {collections} collections, \
         object arena peak {obj_len} ({obj_cap} resident), string arena peak {str_len} ({str_cap} resident); full collection pause {pause:?}",
        live / MIB,
        headroom / 1024,
    );
    assert!(heap.allocated_bytes <= live + MIB, "the spike's garbage is gone: {} vs {live}", heap.allocated_bytes);
    check_heap(heap);
}

#[test]
fn idle_and_turn_boundary_collections_run_only_between_turns() {
    let mut rt = JsRuntime::new();
    let runs = rt.register_native_fn("gcRuns", 0, |cx, _, _| Ok(JsValue::from_f64(cx.vm.heap.gc_runs as f64)));
    rt.set_global("gcRuns", JsValue::from_obj(runs));
    rt.collect_garbage(None);
    let r0 = rt.vm.heap.gc_runs;
    assert!(!rt.maybe_collect_idle(None, 1), "nothing allocated since the last collection");
    eval(&mut rt, "var small = []; for (let i = 0; i < 100; i++) small.push({ i }); small = null;");
    assert!(!rt.maybe_collect_idle(None, 1 << 20), "less garbage than the host's minimum");
    assert!(rt.maybe_collect_idle(None, 1), "garbage over a 1-byte minimum");
    assert_eq!((rt.vm.heap.gc_runs, rt.vm.heap.allocated_since_gc()), (r0 + 1, 0));

    // A turn that leaves half its headroom as garbage, without reaching the
    // trigger: the next turn collects before it runs, not in the middle.
    let headroom = rt.vm.heap.next_gc_threshold - rt.vm.heap.allocated_bytes;
    let junk = (headroom / 2).max(1 << 20) + (64 << 10);
    assert!(junk + (64 << 10) < headroom, "junk {junk} fits under the trigger ({headroom})");
    let during = eval(&mut rt, &format!("var junk = 'j'.repeat({junk}); junk = null; gcRuns()")).as_number();
    assert_eq!(during, Some((r0 + 1) as f64), "no collection inside the turn");
    assert_eq!(eval(&mut rt, "gcRuns()").as_number(), Some((r0 + 2) as f64), "the next turn started with one");
    assert_eq!(eval(&mut rt, "gcRuns()").as_number(), Some((r0 + 2) as f64), "and the one after it did not");
    assert!(!rt.maybe_collect_idle(None, 1 << 20));
}

#[test]
fn budget_set_every_turn_paces_collections_from_the_live_heap() {
    // A page host sets the budget before each turn and calls in without a boundary
    // collection: the safepoint trigger alone must keep the garbage of many turns bounded.
    let mut rt = JsRuntime::new();
    eval(&mut rt, "var turn = function () { let a = []; for (let i = 0; i < 2000; i++) a.push({ i, s: 'x' + i }); return a.length; }");
    let turn = rt.get_global("turn").as_obj().unwrap();
    let call = |rt: &mut JsRuntime| {
        rt.set_budget(rt.budget());
        rt.call_function(turn, JsValue::UNDEFINED, &[], None).unwrap();
    };
    rt.collect_garbage(None);
    let (r0, live) = (rt.vm.heap.gc_runs, rt.vm.heap.allocated_bytes);
    call(&mut rt);
    let per_turn = rt.vm.heap.allocated_bytes - live;
    let trigger = crate::gc_pacing::paced_threshold(live);
    for i in 0..(4 * trigger / per_turn).max(8) {
        call(&mut rt);
        assert!(rt.vm.heap.allocated_bytes <= trigger + 2 * per_turn,
            "turn {i}: {} bytes allocated, the trigger is {trigger} ({per_turn} per turn)", rt.vm.heap.allocated_bytes);
    }
    assert!(rt.vm.heap.gc_runs >= r0 + 2, "collections ran: {} -> {}", r0, rt.vm.heap.gc_runs);
}

#[test]
fn script_wrappers_run_their_first_compile_and_keep_children_lazy() {
    let mut rt = JsRuntime::new();
    let step = "v = (v + 1) | 0;".repeat(12);
    let src = format!(r#"
        var ready = 0, later;
        (function(seed) {{
            let v = seed; {step}
            later = function() {{ let v = seed; {step} return v; }};
            ready = v;
        }})(5);
        (() => {{ let v = ready; {step} ready = v; }})();
        !function() {{ let v = ready; {step} ready = v; }}();
        if (false) (function() {{ let v = ready; {step} ready = v; }})();
        (function(n) {{ ready += n; }}).call(this, 1);
        (function(n) {{ ready += n; }}).apply(this, [2]);
        +function() {{ ready++; }}();
        -function() {{ ready++; }}();
        ~function() {{ ready++; }}();
        void function() {{ ready++; }}();
        ready
    "#);
    assert_eq!(eval(&mut rt, &src).as_int(), Some(48));
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 1, "only the arrow is deferred");
    assert_eq!(rt.lazy_func_stats().uncompiled, 1, "only the closure remains uncompiled");
    rt.collect_garbage(None);
    assert_eq!(rt.lazy_func_stats().uncompiled, 1);
    assert_eq!(eval(&mut rt, "later()").as_int(), Some(17));
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 2);
}

#[test]
fn lazy_reparse_keeps_grammar_and_compiles_only_calls_that_go_ahead() {
    // An arrow function is no operand: an early error, before anything runs.
    for bad in ["false || () => { return [o.a, o.b, o.c, o.d, o.e, o.f, o.g, o.h]; } || null", "2 ** () => 1"] {
        let mut rt = JsRuntime::new();
        let msg = error_of(&mut rt, &format!("var ranOp = 1; var f = {bad}; f()"));
        assert!(msg.contains("SyntaxError"), "`{bad}` is an early error: {msg}");
        assert_eq!(eval_string(&mut rt, "typeof ranOp"), "undefined", "`{bad}`: the script did not start");
    }

    // `in` in a parameter default inside a `for (` head, eager and deferred.
    let src = format!("var out = []; for (var pf = function (a = 1 in {{}}, o = {ARG}) {{ out.push(a); {BODY} }}; false;) {{}} pf");
    for lazy in [false, true] {
        let mut rt = JsRuntime::new();
        rt.set_lazy_functions(lazy);
        let pf = closure_func(&mut rt, &src);
        assert_eq!(is_stub(&rt, pf), lazy, "lazy {lazy}: a stub only when lazy");
        assert_eq!(eval_string(&mut rt, "pf() + ':' + out.join()"), "72:false", "lazy {lazy}");
    }

    // A failed construction compiles nothing; nor does a call the host aborts.
    let mut rt = JsRuntime::new();
    let arrow = closure_func(&mut rt, &format!("var coldArrow = (o) => {{ {BODY} }}; coldArrow"));
    assert!(is_stub(&rt, arrow));
    let msg = error_of(&mut rt, "new coldArrow()");
    assert!(msg.contains("TypeError"), "{msg}");
    assert_eq!(eval_string(&mut rt, "try { new coldArrow(); } catch (e) { e.name }"), "TypeError");
    assert!(is_stub(&rt, arrow) && rt.lazy_func_stats().compiled_on_demand == 0, "the arrow was not compiled");
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    rt.set_abort_flag(Some(flag.clone()));
    assert_eq!(rt.eval(&format!("coldArrow({ARG})"), "dod.js"), Err(crate::JsException::BudgetExceeded));
    flag.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(is_stub(&rt, arrow) && rt.lazy_func_stats().compiled_on_demand == 0, "an aborted call compiles nothing");
    assert_eq!(eval(&mut rt, &format!("coldArrow({ARG})")).as_number(), Some(72.0));
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 1);

    // A large child count alone leaves a function lazy.
    let kids: String = (0..300).map(|i| format!("function k{i}(o) {{ {BODY} }}\n")).collect();
    let mega = closure_func(&mut rt, &format!("function mega(o) {{ {kids} return k299(o) + k0(o); }} mega"));
    assert!(is_stub(&rt, mega));
    assert_eq!(rt.vm.heap.func(mega).lazy().unwrap().pre.kids.len(), 300);
    assert_eq!(eval(&mut rt, &format!("mega({ARG})")).as_number(), Some(144.0));
    assert_eq!(rt.lazy_func_stats().compiled_on_demand, 4, "the wrapper, k299 and k0 compiled on this call");
    let children = rt.vm.heap.func(mega).children.to_vec();
    assert_eq!(children.len(), 300);
    assert!(!is_stub(&rt, children[0]) && !is_stub(&rt, children[299]));
    assert_eq!(children.iter().filter(|&&k| is_stub(&rt, k)).count(), 298);
}

#[test]
fn queued_jobs_and_template_clones_keep_the_collection_baseline() {
    let mut rt = JsRuntime::new();
    let runs = rt.register_native_fn("gcRuns", 0, |cx, _, _| Ok(JsValue::from_f64(cx.vm.heap.gc_runs as f64)));
    rt.set_global("gcRuns", JsValue::from_obj(runs));
    // Queued jobs that survive a collection are part of its live baseline.
    let job = eval(&mut rt, "(function queued() { return 1; })").as_obj().expect("a function");
    rt.enqueue_microtask(job, JsValue::UNDEFINED, vec![JsValue::from_f64(1.0); 64]);
    rt.collect_garbage(None);
    let r0 = rt.vm.heap.gc_runs;
    assert_eq!(rt.vm.heap.allocated_since_gc(), 0, "nothing allocated since the collection");
    assert!(!rt.maybe_collect_idle(None, 1) && !rt.maybe_collect_idle(None, 1), "an unchanged queue is no garbage");
    assert_eq!(rt.vm.heap.gc_runs, r0);
    assert_eq!(rt.run_microtasks(None), Ok(1));

    // A microtask checkpoint is a turn boundary: half the headroom spent
    // as garbage is collected before its jobs run.
    let headroom = rt.vm.heap.next_gc_threshold - rt.vm.heap.allocated_bytes;
    let junk = (headroom / 2).max(1 << 20) + (64 << 10);
    assert!(junk + (128 << 10) < headroom, "junk {junk} fits under the trigger ({headroom})");
    let src = format!("var junk = 'j'.repeat({junk}); junk = null; var seen = -1; Promise.resolve().then(() => {{ seen = gcRuns(); }}); gcRuns()");
    let r1 = rt.vm.heap.gc_runs as f64;
    assert_eq!(eval(&mut rt, &src).as_number(), Some(r1), "no collection inside the turn");
    assert_eq!(rt.run_microtasks(None), Ok(1));
    assert_eq!(eval(&mut rt, "seen").as_number(), Some(r1 + 1.0), "the checkpoint collected before its job ran");

    // A clone keeps the source's lazy-function setting and its garbage.
    let mut src_rt = JsRuntime::new();
    src_rt.set_lazy_functions(false);
    src_rt.collect_garbage(None);
    let headroom = src_rt.vm.heap.next_gc_threshold - src_rt.vm.heap.allocated_bytes;
    eval(&mut src_rt, &format!("var junkT = 'g'.repeat({}); junkT = null;", headroom / 2));
    let template = src_rt.capture_template().expect("an idle runtime is capturable");
    let mut clone = JsRuntime::from_template(&template, src_rt.budget());
    let (before, c0) = (clone.vm.heap.allocated_bytes, clone.vm.heap.gc_runs);
    assert!(clone.maybe_collect_idle(None, headroom / 4), "the source's garbage is the clone's to collect");
    assert!(clone.vm.heap.gc_runs == c0 + 1 && clone.vm.heap.allocated_bytes + headroom / 4 <= before, "the junk is gone");
    check_heap(&clone.vm.heap);
    assert!(!clone.vm.heap.lazy_functions, "the clone keeps lazy functions off");
    let f = closure_func(&mut clone, &format!("function eagerClone(o) {{ {BODY} }} eagerClone"));
    assert!(!is_stub(&clone, f), "so it compiles inner functions eagerly");
}
