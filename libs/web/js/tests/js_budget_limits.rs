//! Limits that follow the budget, not a fixed count: allocations collect
//! before they fail, deep and large inputs go as far as memory does, and
//! what a script cannot have is an error it can catch.

#![forbid(unsafe_code)]
use makepad_js::{JsBudget, JsException, JsRuntime, JsValue};
use std::sync::mpsc::channel;

fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "limits.js") {
        Ok(v) => rt.to_rust_string(v).unwrap(),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// A runtime whose live heap leaves `room` bytes.
fn with_room(room: usize) -> JsRuntime {
    let mut rt = JsRuntime::new();
    rt.collect_garbage(None);
    rt.set_budget(JsBudget { max_heap_bytes: rt.heap_stats().allocated_bytes + room, ..rt.budget() });
    rt
}

#[test]
fn default_sort_orders_utf16_units() {
    let mut rt = JsRuntime::new();
    let got = show(&mut rt, r#"
        const hex = a => a.map(s => Array.from({length: String(s).length}, (_, i) => String(s).charCodeAt(i).toString(16)).join("+")).join();
        const input = ["�", "", "\uDC00", "\uD800", "\u{1F600}", "z", "퟿", "\uD800a", "𐏿"];
        const boxed = input.map(s => ({ toString: () => s }));
        [hex(input.toSorted()), hex(boxed.sort()) === hex(input.sort())].join("|")
    "#);
    assert_eq!(got, "7a,d7ff,d800,d800+61,d800+dfff,d83d+de00,dc00,e000,fffd|true");
}

#[test]
fn json_nests_as_deep_as_memory_allows() {
    let mut rt = JsRuntime::new();
    let got = show(&mut rt, r#"
        const depth = 20000;
        const text = "[".repeat(depth) + "1.50" + "]".repeat(depth);
        let calls = 0, source = "", firstKey;
        const value = JSON.parse(text, (key, v, context) => {
            if (calls++ === 0) { firstKey = key; source = context.source; return 7; }
            return v;
        });
        let levels = 0, inner = value;
        while (Array.isArray(inner)) { levels++; inner = inner[0]; }
        const mixed = '{"a":[0,'.repeat(6000) + "null" + "]}".repeat(6000);
        const gone = JSON.parse(mixed, (key, v) => key === "0" ? undefined : v);
        [calls, firstKey, source, levels, inner, JSON.stringify(value) === text.replace("1.50", "7"),
         JSON.stringify(JSON.parse(mixed)) === mixed, 0 in gone.a, gone.a.length].join()
    "#);
    assert_eq!(got, "20001,0,1.50,20000,7,true,true,false,2");
    assert_eq!(show(&mut rt, "try { JSON.parse('['.repeat(100000)) } catch (e) { e.name }"), "SyntaxError");

    // Nesting without end, which a reviver can make, runs out of memory.
    let mut rt = with_room(4 << 20);
    let got = show(&mut rt, r#"
        let calls = 0;
        try { JSON.parse("[0,0]", function (k, v) { calls++; if (k === "0") this[1] = this; return v; }) }
        catch (e) { [e.name, calls > 100, "cycle: " + (() => { const a = []; a[0] = {a}; try { JSON.stringify(a) } catch (e) { return e.name } })()].join() }
    "#);
    assert_eq!(got, "RangeError,true,cycle: TypeError");
}

#[test]
fn wide_json_reviver_counts_only_its_stack() {
    // 70,000 source objects and their keys alone take over 1 MiB of roots.
    // The live array, objects and text leave less than that much room.
    let mut rt = with_room(6 << 20);
    let text = rt.new_string(&format!("[{}{{\"a\":1}}]", "{\"a\":1},".repeat(69_999)));
    rt.set_global("text", text);
    let before = rt.heap_stats().gc_runs;
    let got = show(&mut rt, r#"
        let calls = 0;
        const array = JSON.parse(text, (key, value) => {
            calls++;
            return key === "a" ? value + 1 : value;
        });
        [array.length, calls, array[0].a, array[69999].a].join()
    "#);
    assert_eq!(got, "70000,140001,2,2");
    assert!(rt.heap_stats().gc_runs > before);
}

#[test]
fn stringify_roots_replacer_keys_during_boxed_conversion() {
    let mut rt = JsRuntime::new();
    let collect = rt.register_native_fn("collect", 0, |cx, _, _| {
        cx.collect_garbage();
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("collect", JsValue::from_obj(collect));
    let got = show(&mut rt, r#"
        const next = new String("second");
        next.toString = () => { collect(); return "second"; };
        // The target has no own keys that could keep the first atom alive.
        const target = new Proxy({}, { get: (_, k) => k === "toJSON" ? undefined : k.length });
        JSON.stringify(target, ["dynamic" + String(42), next])
    "#);
    assert_eq!(got, r#"{"dynamic42":9,"second":6}"#);
}

#[test]
fn stringify_leaves_the_fast_walk_anywhere() {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    let got = show(&mut rt, r#"
        const late = { a: 1, b: [1, { c: [, 2, { toJSON: () => ({ z: [undefined] }) }], d: undefined }, 3], e: { get f() { return [4] } }, g: () => 1, h: "x" };
        [JSON.stringify(late), JSON.stringify(late, null, 1) === JSON.stringify(JSON.parse(JSON.stringify(late)), null, 1),
         JSON.stringify([[], {}, { a: undefined }], null, 2)].join("|")
    "#);
    assert_eq!(got, "{\"a\":1,\"b\":[1,{\"c\":[null,2,{\"z\":[null]}]},3],\"e\":{\"f\":[4]},\"h\":\"x\"}|true|[\n  [],\n  {},\n  {}\n]");
}

#[test]
fn counts_past_sixteen_bits_are_syntax_errors() {
    let names = |n: usize| (0..n).map(|i| format!("a{i}")).collect::<Vec<_>>().join(",");
    let many = names(65_536);
    let mut rt = JsRuntime::new();
    for (src, reason) in [
        (format!("function f({many}) {{}}"), "Too many parameters"),
        (format!("(({many}) => 1)"), "Too many parameters"),
        (format!("({{ m({many}) {{ 'use strict'; }} }})"), "Too many parameters"),
        (format!("new Function('{many}', '')"), "Too many parameters"),
        (format!("(function () {{ var {many}; }})()"), "Too many local variables"),
        (format!("(function ({}) {{ var x, y; }})()", names(65_535)), "Too many local variables"),
    ] {
        let got = show(&mut rt, &src);
        assert!(got.starts_with("Uncaught SyntaxError") && got.contains(reason), "{}...: {got}", &src[..24]);
    }
    let fits = names(60_000);
    assert_eq!(show(&mut rt, &format!("(function ({fits}) {{ return a59999 === undefined; }}).length")), "60000");
}

#[test]
fn weak_collections_hold_symbol_keys_weakly() {
    let mut rt = JsRuntime::new();
    assert_eq!(show(&mut rt, r#"
        const wm = new WeakMap, ws = new WeakSet, log = [];
        for (const key of [Symbol.for("registered"), 1, "s"]) {
            try { wm.set(key, 1); log.push("set"); } catch (e) { log.push(e.name); }
            try { ws.add(key); log.push("add"); } catch (e) { log.push(e.name); }
        }
        wm.set(Symbol.iterator, "known"); ws.add(Symbol.iterator);
        var kept = Symbol("kept"), shape = { [Symbol("shape")]: 1 };
        wm.set(kept, { value: "kept" }); ws.add(kept);
        wm.set(Object.getOwnPropertySymbols(shape)[0], { value: "shape" });
        log.join()
    "#), "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError");
    rt.collect_garbage(None);
    let objects = rt.heap_stats().objects;
    // A dead key goes with its value, also one only its own value names.
    show(&mut rt, r#"
        for (let i = 0; i < 2000; i++) { const s = Symbol(); wm.set(s, { s, i }); ws.add(s); wm.set(Symbol(), [i]); }
    "#);
    rt.collect_garbage(None);
    rt.collect_garbage(None);
    assert!(rt.heap_stats().objects <= objects + 4, "{} objects, {objects} before the dead entries", rt.heap_stats().objects);
    assert_eq!(show(&mut rt, r#"
        [wm.get(kept).value, ws.has(kept), wm.get(Object.getOwnPropertySymbols(shape)[0]).value, wm.get(Symbol.iterator), ws.has(Symbol.iterator)].join()
    "#), "kept,true,shape,known,true");
    // A chain of entries, each value naming the next key as a value or as a
    // property key, lives and dies with its first key.
    show(&mut rt, r#"
        var first = Symbol(), last;
        (() => { let key = first; for (let i = 0; i < 3000; i++) { const next = Symbol(); wm.set(key, i % 2 ? { next } : { [next]: i }); key = next; } wm.set(key, "end"); })();
        function walk() { let key = first, n = 0; for (;;) { const v = wm.get(key); if (typeof v !== "object") return n + ":" + v; key = v.next ?? Object.getOwnPropertySymbols(v)[0]; n++; } }
    "#);
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "walk()"), "3000:end");
    show(&mut rt, "first = undefined");
    rt.collect_garbage(None);
    rt.collect_garbage(None);
    assert!(rt.heap_stats().objects <= objects + 8, "{} objects, {objects} before the chain", rt.heap_stats().objects);
}

#[test]
fn segment_data_shares_its_input() {
    // A copy of the input per segment would be some 10 GB.
    let mut rt = with_room(64 << 20);
    let got = show(&mut rt, r#"
        const text = "漢字😀か".repeat(12500);
        const all = [...new Intl.Segmenter("ja", { granularity: "grapheme" }).segment(text)];
        const at = new Intl.Segmenter("ja", { granularity: "word" }).segment(text).containing(62000);
        const lone = [...new Intl.Segmenter().segment("a\uD800b")].map(s => s.segment.charCodeAt(0).toString(16)).join("+");
        [all.length, all.map(s => s.segment).join("") === text, all[49999].index, all.every(s => s.input === text), at.input === text, lone].join()
    "#);
    assert_eq!(got, "50000,true,62499,true,true,61+d800+62");
}

#[test]
fn allocations_collect_before_they_fail() {
    let mut rt = with_room(12 << 20);
    let limit = rt.budget().max_heap_bytes;
    let runs = rt.heap_stats().gc_runs;
    // The first block is garbage when only its room is left for the second.
    assert_eq!(show(&mut rt, "const size = n => new ArrayBuffer(n).byteLength; size(8 << 20) + size(9 << 20)"), "17825792");
    assert!(rt.heap_stats().gc_runs > runs);
    assert_eq!(show(&mut rt, "'x'.repeat(9 << 20).length + [7].concat(Array(1 << 18).fill(1)).length"), "9699329");
    assert!(rt.heap_stats().allocated_bytes <= limit);

    let got = show(&mut rt, r#"
        var keep = new ArrayBuffer(5 << 20, { maxByteLength: 1 << 30 }), log = [];
        new Uint8Array(keep)[9] = 9;
        for (const f of [
            () => new ArrayBuffer(8 << 20), () => new Float64Array(1 << 20), () => keep.resize(14 << 20),
            () => keep.transfer(14 << 20), () => keep.slice().byteLength + keep.slice(0, 4 << 20).byteLength + new Uint8Array(8 << 20).length,
            () => "x".repeat(8 << 20), () => "é".padEnd(3 << 20, "ab"), () => new Array(1 << 20).fill(0).toReversed(),
        ]) {
            try { f(); log.push("ok"); } catch (e) { log.push(e.name); }
        }
        log.join() + "|" + keep.byteLength + keep.detached + new Uint8Array(keep)[9];
    "#);
    assert_eq!(got, format!("{}|5242880false9", ["RangeError"; 8].join(",")));
    // No failure left a charge behind.
    show(&mut rt, "keep = log = undefined");
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "new ArrayBuffer(11 << 20).byteLength"), "11534336");

    // Failing in a loop costs fuel: it ends like any other.
    rt.set_budget(JsBudget { ops_remaining: 3_000_000, ..rt.budget() });
    assert_eq!(
        rt.eval("keep = new ArrayBuffer(8 << 20); for (;;) try { new ArrayBuffer(8 << 20) } catch {}", "loop.js"),
        Err(JsException::BudgetExceeded)
    );
}

#[test]
fn every_rejection_reaches_the_host() {
    let mut rt = JsRuntime::new();
    show(&mut rt, "var all = Array.from({ length: 5000 }, (_, i) => Promise.reject(i));");
    show(&mut rt, "all.forEach((p, i) => { if (i % 2) p.catch(() => {}); }); Promise.reject().catch(() => {});");
    assert!(rt.has_pending_rejections());
    let (unhandled, handled) = rt.take_promise_rejections();
    assert_eq!((unhandled.len(), handled.len()), (2500, 0));
    assert!(unhandled.iter().enumerate().all(|(i, (_, v))| v.as_number() == Some(2.0 * i as f64)));
    show(&mut rt, "all.forEach(p => p.catch(() => {}))");
    assert_eq!(rt.take_promise_rejections().1.len(), 2500);
    show(&mut rt, "all = Array.from({ length: 3000 }, () => Promise.reject()); all.forEach(p => p.catch(() => {}))");
    assert!(!rt.has_pending_rejections());
}

/// Two agents on one block: a spin on `Atomics.load` sees the other's store,
/// and a `waitAsync` settles by the other's notify or by its own timeout.
#[test]
fn shared_memory_agents_spin_and_wait() {
    let mut rt = JsRuntime::new();
    rt.set_budget(JsBudget { enable_shared_array_buffer: true, ..rt.budget() });
    rt.set_abort_flag(Some(Default::default()));
    let got = show(&mut rt, r#"
        var sab = new SharedArrayBuffer(16), view = new Int32Array(sab), log = [];
        view[3] = 1;
        let loads = 0;
        for (let i = 0; i < 20000; i++) loads += Atomics.load(view, 3);
        for (const [at, timeout] of [[1, 60000], [2, 1]])
            Atomics.waitAsync(view, at, 0, timeout).value.then(v => log.push(v));
        loads + ":" + Atomics.waitAsync(view, 1, 5, 10).value
    "#);
    assert_eq!(got, "20000:not-equal");
    let block = rt.with_context(None, |cx| Ok(cx.vm.shared_block(cx.vm.shared_buffers()[0]).unwrap())).unwrap();
    let (ready, go) = channel::<()>();
    let other = std::thread::spawn(move || {
        let mut rt = JsRuntime::new();
        rt.set_budget(JsBudget { enable_shared_array_buffer: true, ..rt.budget() });
        let sab = rt.with_context(None, |cx| Ok(cx.vm.wrap_shared_buffer(block))).unwrap();
        rt.set_global("sab", makepad_js::JsValue::from_obj(sab));
        go.recv().unwrap();
        show(&mut rt, "const v = new Int32Array(sab); Atomics.store(v, 0, 1); Atomics.store(v, 1, 1); Atomics.notify(v, 1)")
    });
    ready.send(()).unwrap();
    assert_eq!(show(&mut rt, "let spins = 0; while (Atomics.load(view, 0) === 0) spins++; spins >= 0"), "true");
    assert_eq!(other.join().unwrap(), "1");
    let start = std::time::Instant::now();
    while rt.has_pending_atomic_waiters() && start.elapsed().as_secs() < 20 {
        rt.poll_async_waiters();
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    rt.run_microtasks(None).unwrap();
    assert_eq!(show(&mut rt, "log.sort().join()"), "ok,timed-out");
}

#[test]
fn shared_waiters_keep_notify_order_across_partial_wakes() {
    let mut rt = JsRuntime::new();
    rt.set_budget(JsBudget { enable_shared_array_buffer: true, ..rt.budget() });
    let count = show(&mut rt, r#"
        const view = new Int32Array(new SharedArrayBuffer(8)), log = [];
        for (const [at, id] of [[1, 'b'], [0, 'a'], [0, 'c'], [1, 'd'], [0, 'f'], [1, 'e']])
            Atomics.waitAsync(view, at, 0).value.then(value => log.push(id + value));
        [Atomics.notify(view, 0, 1), Atomics.notify(view, 1, 1)].join()
    "#);
    assert_eq!(count, "1,1");
    // Same-agent notifications enqueue their own promise jobs immediately.
    assert!(rt.has_pending_atomic_waiters());
    assert!(!rt.poll_async_waiters());
    rt.run_microtasks(None).unwrap();
    assert_eq!(show(&mut rt, "log.join()"), "aok,bok");
    // External notifications are observed together at the next poll.
    let block = rt.with_context(None, |cx| Ok(cx.vm.shared_block(cx.vm.shared_buffers()[0]).unwrap())).unwrap();
    assert_eq!(block.notify(4, 1), 1);
    assert_eq!(block.notify(0, 1), 1);
    assert!(rt.poll_async_waiters());
    assert!(!rt.poll_async_waiters());
    rt.run_microtasks(None).unwrap();
    assert_eq!(show(&mut rt, "log.join()"), "aok,bok,dok,cok");
    let count = show(&mut rt, "[Atomics.notify(view, 1), Atomics.notify(view, 0, -1), Atomics.notify(view, 0, 2 ** 80)].join()");
    assert_eq!(count, "1,0,1");
    assert!(!rt.poll_async_waiters());
    assert!(!rt.has_pending_atomic_waiters());
    rt.run_microtasks(None).unwrap();
    assert_eq!(show(&mut rt, "log.join()"), "aok,bok,dok,cok,eok,fok");
}

#[test]
fn weak_map_wakes_a_symbol_value_used_as_a_key() {
    let mut rt = JsRuntime::new();
    // Only the shape names s1, so both maps are waiting when s1 is marked.
    rt.eval(r#"
        let s2 = Symbol("b"), s1 = Symbol("a");
        const holder = { [s1]: 1 }, wm1 = new WeakMap, wm2 = new WeakMap;
        wm1.set(s1, s2);
        wm2.set(s2, { secret: 42 });
        s1 = s2 = null;
    "#, "limits.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "wm2.get(wm1.get(Object.getOwnPropertySymbols(holder)[0])).secret === 42"), "true");
}

#[test]
fn weak_map_symbol_chain_lives_only_with_its_root() {
    let mut rt = JsRuntime::new();
    rt.eval(r#"
        let s3 = Symbol("c");
        // Put successive keys in earlier words of the atom bitset.
        for (let i = 0; i < 64; i++) Symbol();
        let s2 = Symbol("b");
        for (let i = 0; i < 64; i++) Symbol();
        let s1 = Symbol("a"), holder = { [s1]: 1 };
        const wm1 = new WeakMap, wm2 = new WeakMap, wm3 = new WeakMap;
        wm1.set(s1, s2);
        wm2.set(s2, s3);
        wm3.set(s3, { secret: 99 });
        const refs = [new WeakRef(s1), new WeakRef(s2), new WeakRef(s3), new WeakRef(wm3.get(s3))];
        s1 = s2 = s3 = null;
    "#, "limits.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "wm3.get(wm2.get(wm1.get(Object.getOwnPropertySymbols(holder)[0]))).secret === 99"), "true");
    rt.eval("holder = null", "limits.js").unwrap();
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, "refs.every(ref => ref.deref() === undefined)"), "true");
}
