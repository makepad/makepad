//! Generational collection: a minor collection keeps every young value an
//! old cell holds, whatever path stored it, and frees the young garbage.
//! Weak references, finalization and host wrappers keep their meaning
//! across any mix of minor and full collections.

#![forbid(unsafe_code)]
use makepad_js::{GcTracer, HostClassDef, HostClassId, HostTraceHook, JsRuntime, JsValue, ObjId};

/// A runtime with `minorStress(on)`: while on, every allocation asks for
/// a collection, three of four minor. `minors()` counts the minor ones.
fn runtime() -> JsRuntime {
    let mut rt = JsRuntime::new();
    let stress = rt.register_native_fn("minorStress", 1, |cx, _, args| {
        cx.vm.heap.stress_minor_gc(args.first() == Some(&JsValue::TRUE));
        Ok(JsValue::UNDEFINED)
    });
    rt.set_global("minorStress", JsValue::from_obj(stress));
    let minors = rt.register_native_fn("minors", 0, |cx, _, _| Ok(JsValue::from_f64(cx.vm.heap.minor_gc_runs() as f64)));
    rt.set_global("minors", JsValue::from_obj(minors));
    let threshold = rt.register_native_fn("gcThreshold", 0, |cx, _, _| Ok(JsValue::from_f64(cx.vm.heap.next_gc_threshold as f64)));
    rt.set_global("gcThreshold", JsValue::from_obj(threshold));
    rt
}

fn show(rt: &mut JsRuntime, src: &str) -> String {
    match rt.eval(src, "w2.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

/// Old cells (promoted by a first round of collections) get young values
/// through every store path, while young garbage churns around them.
#[test]
fn minor_collections_keep_young_values_stored_in_old_cells() {
    let mut rt = runtime();
    let got = show(&mut rt, r#"
        minorStress(true);
        class Base { constructor() { this.tag = "base"; } hello() { return "hi " + this.tag; } }
        var old = { a: 0, b: 0, c: 0, d: 0, e: 0, f: 0, g: 0 };   // inline and overflow slots
        var dense = [0, 1, 2];
        var holey = []; holey[50] = 0;
        var protoHolder = {};
        var map = new Map(), set = new Set();
        var counter = (function () { var cell = null; return { put(v) { cell = v; }, get() { return cell; } }; })();
        var acc = {};
        function* gen() { var got = []; for (;;) { var v = yield got.length; got.push(v); if (got.length == 3) return got; } }
        var it = gen(); it.next();
        var bound = null, genOut = null;
        var promise = new Promise(function () {});
        // Promote all of the above.
        for (let i = 0; i < 200; i++) ({ churn: i });
        var m0 = minors();
        for (let i = 0; i < 300; i++) {
            old.a = { i };                       // inline slot
            old.g = "g" + i;                     // overflow slot, young string
            dense[i % 3] = [i];                  // dense element
            holey[50] = { i };                   // holey element
            Object.setPrototypeOf(protoHolder, { which: i });
            map.set("k", { i }); set.add({ i });
            counter.put({ i });                  // closed upvalue
            Object.defineProperty(acc, "x", { get: () => i, configurable: true });
            if (i == 100 || i == 200 || i == 299) genOut = it.next({ i });
            bound = Base.prototype.hello.bind(new Base());
            promise.then(function () { return i; });
            let junk = []; for (let j = 0; j < 8; j++) junk.push({ j, s: "j" + j });
        }
        var setLast = 0; set.forEach(function (v) { setLast = v.i; });
        [old.a.i, old.g, dense[0][0] + dense[1][0] + dense[2][0], holey[50].i, protoHolder.which,
         map.get("k").i, setLast, counter.get().i, acc.x, bound(), genOut.value.map(v => v.i).join("/"),
         minors() - m0 > 100].join()
    "#);
    assert_eq!(got, "299,g299,894,299,299,299,299,299,299,hi base,100/200/299,true");
}

/// Evaluating the next initializer can promote the unfinished literal before
/// a cached definition stores its value in either inline or overflow slots.
#[test]
fn cached_literal_definitions_keep_young_values_after_reentry() {
    let mut rt = runtime();
    let young = rt.register_native_fn("young", 1, |cx, _, args| {
        let value = args[0];
        cx.collect_garbage();
        Ok(JsValue::from_obj(cx.vm.new_array(vec![value])))
    });
    rt.set_global("young", JsValue::from_obj(young));
    assert_eq!(show(&mut rt, r#"
        var proto = { set first(v) { throw "setter"; } };
        function row(i) {
            return { __proto__: proto, first: young(i), b: i, c: i, d: i,
                     last: young(i + 1), dup: young(i + 2), dup: young(i + 3) };
        }
        var rows = [row(0)];
        minorStress(true);
        for (let i = 1; i < 16; ++i) rows.push(row(i));
        minorStress(false);
        minors() > 0
    "#), "true");
    rt.collect_garbage(None);
    assert_eq!(show(&mut rt, r#"
        rows.every((r, i) => Object.getPrototypeOf(r) === proto &&
            r.first[0] === i && r.last[0] === i + 1 && r.dup[0] === i + 3)
    "#), "true");
}

/// A generator suspended while old resumes with young values on its saved
/// frame; a lazily compiled inner function's constants are young.
#[test]
fn minor_collections_keep_suspended_frames_and_lazy_functions() {
    let mut rt = runtime();
    let got = show(&mut rt, r#"
        minorStress(true);
        function outer() { return function inner(n) { return "lazy-" + n + `-${n}-tail`; }; }
        var inner = outer();
        function* walk() { let acc = []; for (let i = 0; i < 50; i++) { acc.push({ i, s: "w" + i }); yield i; } return acc; }
        var g = walk();
        for (let i = 0; i < 100; i++) ({ churn: i });
        var r; while (!(r = g.next()).done) { let junk = { r }; }
        var tagged = (s => s)`a${1}b`;
        [inner(7), r.value.length, r.value[49].s, tagged.raw.join("|")].join()
    "#);
    assert_eq!(got, "lazy-7-7-tail,50,w49,a|b");
}

/// Dead young keys leave weak maps and sets, dead young targets reach
/// their registry's cleanup, and old keys and targets stay.
#[test]
fn minor_collections_keep_weak_semantics() {
    let mut rt = runtime();
    show(&mut rt, r#"
        minorStress(true);
        var keep = { name: "keep" };
        var wm = new WeakMap([[keep, "kept"]]), ws = new WeakSet([keep]);
        var cleaned = [];
        var registry = new FinalizationRegistry(function (held) { cleaned.push(held); });
        registry.register(keep, "never");
        var oldRef = new WeakRef(keep);
        for (let i = 0; i < 100; i++) ({ churn: i });
        var youngRef;
        (function () {
            for (let i = 0; i < 40; i++) {
                let k = { i };
                wm.set(k, { v: i }); ws.add(k);
                registry.register(k, "young" + i);
            }
            youngRef = new WeakRef({ gone: true });
        })();
    "#);
    // A new job: what `deref` kept alive for the last one is weak again.
    show(&mut rt, "for (let i = 0; i < 400; i++) ({ churn: i });");
    rt.run_microtasks(None).expect("cleanup jobs run");
    let got = show(&mut rt, r#"
        [wm.get(keep), ws.has(keep), oldRef.deref() === keep, youngRef.deref(),
         cleaned.length == 40, cleaned.indexOf("never"), cleaned.indexOf("young39") >= 0].join()
    "#);
    assert_eq!(got, "kept,true,true,,true,-1,true");
}

/// An old iterator a minor collection does not trace keeps its place in
/// an old map that lost most of its entries: only a full collection, which
/// sees every iterator, compacts a table.
#[test]
fn minor_collections_leave_iterated_maps_in_place() {
    let mut rt = runtime();
    let got = show(&mut rt, r#"
        minorStress(true);
        var m = new Map(); for (let i = 0; i < 100; i++) m.set(i, "v" + i);
        var it = m.keys(); for (let i = 0; i < 60; i++) it.next();
        for (let i = 0; i < 100; i++) ({ churn: i });
        for (let i = 0; i < 56; i++) m.delete(i);
        for (let i = 70; i < 91; i++) m.delete(i);
        for (let i = 0; i < 100; i++) ({ churn: i });
        var rest = []; for (let k of it) rest.push(k);
        rest.join()
    "#);
    let expected: Vec<String> = (60..70).chain(91..100).map(|k| k.to_string()).collect();
    assert_eq!(got, expected.join(","));
}

#[derive(Default)]
struct Host {
    /// (host object, script callback only the host holds)
    listeners: Vec<(u64, ObjId)>,
    finalized: Vec<u64>,
}

impl HostTraceHook for Host {
    fn mark_host_roots(&mut self, _tracer: &mut GcTracer<'_>) {}

    fn trace_host_object(&mut self, _class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        for (owner, callback) in &self.listeners {
            if *owner == data_id {
                tracer.mark_obj(*callback);
            }
        }
    }

    fn finalize_host_object(&mut self, _class_id: HostClassId, data_id: u64) {
        self.finalized.push(data_id);
    }
}

/// An old host wrapper gets a young listener through Rust state the heap
/// never sees written: minor collections must trace it again.
#[test]
fn minor_collections_trace_old_host_wrappers_again() {
    let mut rt = runtime();
    let mut host = Host::default();
    let class = rt.register_host_class(HostClassDef { name: "Node".into() });
    let node = rt.create_host_object(class, 7, None);
    rt.set_global("node", JsValue::from_obj(node));
    // A full collection makes the wrapper old; the listener is made young,
    // with no collection in between.
    rt.collect_garbage(Some(&mut host));
    let listener = rt
        .eval_with_host("(function () { var state = { clicks: 0 }; return function () { state.clicks++; return 'clicked ' + state.clicks; }; })()", "w2.js", &mut host)
        .expect("builds a listener")
        .as_obj()
        .expect("a function");
    host.listeners.push((7, listener));
    let churn = "minorStress(true); var m0 = minors(); for (let i = 0; i < 300; i++) ({ churn: [i] }); minors() - m0 > 50";
    let many = rt.eval_with_host(churn, "w2.js", &mut host).expect("churns");
    assert_eq!(many, JsValue::TRUE, "minor collections ran");
    let got = rt.call_function(listener, JsValue::UNDEFINED, &[], Some(&mut host)).expect("the listener still runs");
    assert_eq!(rt.to_rust_string(got).as_deref(), Ok("clicked 1"));
    rt.eval_with_host("node = undefined; minorStress(false);", "w2.js", &mut host).expect("drops the node");
    host.listeners.clear();
    rt.collect_garbage(Some(&mut host));
    assert_eq!(host.finalized, vec![7], "the wrapper is finalized once, by whichever collection finds it dead");
}

/// Many rounds of minor and full collections free all the garbage: the
/// live object count comes back to where it started.
#[test]
fn minor_and_full_collections_leave_no_garbage_behind() {
    let mut rt = runtime();
    show(&mut rt, "var keep = []; for (let i = 0; i < 100; i++) keep.push({ i });");
    rt.collect_garbage(None);
    let before = rt.heap_stats().objects;
    let got = show(&mut rt, r#"
        minorStress(true);
        for (let round = 0; round < 20; round++) {
            let tree = null;
            for (let i = 0; i < 30; i++) tree = { left: tree, right: { i, s: "n" + i }, arr: [i, i + 1] };
            keep[round] = { i: round };
        }
        minorStress(false);
        keep[19].i + keep[99].i
    "#);
    assert_eq!(got, "118");
    rt.collect_garbage(None);
    rt.collect_garbage(None);
    let after = rt.heap_stats().objects;
    assert!(after <= before + 8, "objects {before} -> {after}: the collections freed every dead young cell");
}

/// Without stress, the pacing alone runs minor collections between full
/// ones once the old generation is large, and the heap stays within the
/// full trigger.
#[test]
fn pacing_runs_minor_collections_over_a_large_old_generation() {
    let mut rt = runtime();
    show(&mut rt, "var big = []; for (let i = 0; i < 20; i++) big.push(String.fromCharCode(65 + i).repeat(1 << 20));");
    rt.collect_garbage(None);
    let live = rt.heap_stats().allocated_bytes;
    let trigger: usize = show(&mut rt, "gcThreshold()").parse().expect("a byte count");
    let got = show(&mut rt, r#"
        var live = [];
        var m0 = minors();
        for (let i = 0; i < 100000; i++) { let t = { i, a: [i, i, i, i, i, i, i, i], s: "t" + i }; if (i % 64 == 0) live[i % 2000] = t; }
        [minors() - m0 >= 2, live[1984].i, big[19].length].join()
    "#);
    assert_eq!(got, "true,97984,1048576");
    let stats = rt.heap_stats();
    assert!(stats.allocated_bytes <= trigger + (1 << 20), "{} bytes allocated, live {live}, full trigger {trigger}", stats.allocated_bytes);
}
