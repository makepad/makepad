#![cfg(feature = "wasm")]
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use makepad_web_wasm::wast::wat_to_wasm;

fn page(module: &str) -> PageSession {
    let mut p = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), MockTransport::default());
    p.handle_command(PageCommand::LoadHtml {
        base_url: "https://app.example/".into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    let bytes = wat_to_wasm(module).unwrap();
    eval(&mut p, &format!("window.mod = new WebAssembly.Module(new Uint8Array({bytes:?})); 'ok'"));
    p
}

fn eval(p: &mut PageSession, js: &str) -> String {
    p.handle_command(PageCommand::EvalJs { id: 1, source: js.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "script threw {value}");
                Some(value)
            }
            _ => None,
        }).expect("script result")
}

#[test]
fn managed_references_cross_js_gc_and_reentrant_calls() {
    let mut p = page(r#"(module
        (type $s (struct (field i32 externref)))
        (type $a (array i32))
        (import "env" "reenter" (func $reenter))
        (global (export "slot") (mut anyref) (ref.null any))
        (table (export "keep") 10 anyref)
        (func (export "make") (param i32 externref) (result (ref $s))
            local.get 0 local.get 1 struct.new $s)
        (func (export "array") (param i32) (result (ref $a))
            local.get 0 i32.const 1 array.new $a)
        (func (export "read") (param (ref $s)) (result i32)
            local.get 0 struct.get $s 0)
        (func (export "object") (param (ref $s)) (result externref)
            local.get 0 struct.get $s 1)
        (func (export "first") (param (ref $a)) (result i32)
            local.get 0 i32.const 0 array.get $a)
        (func $churn (export "churn") (param i32)
            (loop $again
                local.get 0 ref.null extern struct.new $s drop
                local.get 0 i32.const 1 array.new $a drop
                local.get 0 i32.const 1 i32.sub local.tee 0 br_if $again))
        (func (export "suspend") (result i32) (local $a (ref $a))
            i32.const 19 i32.const 1 array.new $a local.set $a
            i32.const 23 ref.null extern struct.new $s
            i32.const 5000 call $churn
            call $reenter
            struct.get $s 0 local.get $a i32.const 0 array.get $a i32.add))"#);
    eval(&mut p, r#"
        window.e = new WebAssembly.Instance(mod, {env:{reenter(){ e.churn(5000); }}}).exports;
        window.saved = [];
        for (let i = 0; i < 50; i++) {
            const v = i % 2 ? e.array(i+1000) : e.make(i+1000, {index:i});
            saved.push(v);
            if (i < 10) e.keep.set(i, v);
        }
        e.slot.value = saved[10];
        e.churn(50001);
    "#);
    assert!(p.wasm_gc_stats().collected > 0, "pressure collection inside a single invocation");
    p.collect_garbage();
    let stats = p.wasm_gc_stats();
    assert_eq!((stats.live, stats.collected), (50, 100_002));
    assert_eq!(eval(&mut p, r#"
        saved.every((v,i) => (i%2 ? e.first(v) : e.read(v)) === i+1000 &&
            (i%2 || e.object(v).index === i) && (i >= 10 || e.keep.get(i) === v))
    "#), "true");
    eval(&mut p, "saved = null");
    p.collect_garbage();
    p.set_stress_gc(true);
    assert_eq!(eval(&mut p, "e.suspend()"), "42", "stack and local survive a reentrant collection");
    p.set_stress_gc(false);
    p.collect_garbage();
    assert_eq!(p.wasm_gc_stats().live, 11, "only table and global roots remain");
    assert_eq!(eval(&mut p, "e.object(e.slot.value).index + e.first(e.keep.get(9))"), "1019");
    eval(&mut p, "e.slot.value = null; for (let i=0;i<10;i++) e.keep.set(i,null)");
    p.collect_garbage();
    assert_eq!(p.wasm_gc_stats().live, 0);
}

#[test]
fn calls_borrow_one_array_buffer_regardless_of_other_instances() {
    let mut p = page(r#"(module
        (memory (export "mem") 1)
        (func $read (result i32) i32.const 0 i32.load8_u)
        (func (export "load") (result i32) call $read))"#);
    eval(&mut p, r#"
        window.modules = [];
        for (let i=0;i<32;i++) {
            const e = new WebAssembly.Instance(mod).exports;
            modules.push(e);
            new Uint8Array(e.mem.buffer)[0] = i;
        }
    "#);
    let before = p.wasm_buffer_borrows();
    assert_eq!(eval(&mut p, "modules.reduce((sum,e) => sum + e.load(),0)"), "496");
    assert_eq!(p.wasm_buffer_borrows() - before, 32);
}

#[test]
fn nested_calls_read_exposed_memory() {
    let mut p = page(r#"(module
        (memory (export "mem") 1)
        (func $index (param i32) (result i32) local.get 0 i32.const 255 i32.and)
        (func $read (param i32) (result i32) local.get 0 call $index i32.load8_u)
        (func (export "sum") (param i32) (result i32) (local i32)
            (loop $again
                local.get 1 local.get 0 call $read i32.add local.set 1
                local.get 0 i32.const 1 i32.sub local.tee 0 br_if $again)
            local.get 1))"#);
    eval(&mut p, r#"
        const e = new WebAssembly.Instance(mod).exports;
        const data = new Uint8Array(e.mem.buffer);
        for (let i=0; i<256; ++i) data[i] = i;
    "#);
    let before = p.wasm_buffer_borrows();
    let start = std::time::Instant::now();
    assert_eq!(eval(&mut p, "e.sum(32768)"), "4177920");
    let borrows = p.wasm_buffer_borrows() - before;
    println!("32768 nested loads: {:?}, {borrows} borrows", start.elapsed());
    // At most the two execution windows in $read need access to the exposed memory.
    assert!(borrows <= 2 * 32768);
    assert_eq!(eval(&mut p, "data[0] = 7; e.sum(256)"), "32647");
}

#[test]
fn aliased_imports_and_bulk_copies_use_the_live_views() {
    let mut p = page(r#"(module
        (import "env" "a" (memory $a 1))
        (import "env" "b" (memory $b 1))
        (data (memory $a) (i32.const 0) "abc")
        (func (export "lane") (result i32)
            i32.const 65535 i32.const -127 i32.store8 $b
            i32.const 65535 v128.const i32x4 0 0 0 0 v128.load8_lane $a 15 i8x16.extract_lane_s 15)
        (func (export "copy") i32.const 1 i32.const 0 i32.const 3 memory.copy $b $a))"#);
    assert_eq!(eval(&mut p, r#"
        const a = new WebAssembly.Memory({initial:1}), b = new WebAssembly.Memory({initial:1});
        const x = new Uint8Array(a.buffer), y = new Uint8Array(b.buffer);
        const distinct = new WebAssembly.Instance(mod, {env:{a,b}}).exports;
        distinct.copy();
        const aliased = new WebAssembly.Instance(mod, {env:{a,b:a}}).exports;
        aliased.copy();
        [x[0],x[1],x[2],x[3],y[1],y[2],y[3]].join()
    "#), "97,97,98,99,97,98,99");
    assert_eq!(eval(&mut p, "[distinct.lane(), aliased.lane()].join()"), "0,-127");
}

#[test]
fn shared_memory_import_and_atomic_js_views_alias_across_growth() {
    let mut p = page("(module)");
    assert_eq!(eval(&mut p, r#"
        const W = WebAssembly;
        const desc = {initial:1, maximum:2, shared:true};
        const mem = new W.Memory(desc);
        const first = mem.buffer, a = new Int32Array(first);
        const flags = [first === mem.buffer, first.growable, first.byteLength];
        // Import m.b as a shared memory and export i32.atomic.rmw.add(0,1).
        const add = new W.Module(new Uint8Array([
            0,97,115,109,1,0,0,0, 1,5,1,96,0,1,127,
            2,9,1,1,109,1,98,2,3,1,2, 3,2,1,0,
            7,7,1,3,97,100,100,0,0,
            10,12,1,10,0,65,0,65,1,254,30,2,0,11
        ]));
        const f = new W.Instance(add,{m:{b:mem}}).exports.add;
        Atomics.store(a,0,41);
        flags.push(f(),Atomics.load(a,0),mem.grow(1),first.byteLength,mem.buffer.byteLength);
        const b = new Int32Array(mem.buffer);
        flags.push(Atomics.compareExchange(b,0,42,99),a[0],f(),b[0]);
        try { new W.Instance(add,{m:{b:new W.Memory({initial:1,maximum:2})}}); }
        catch(e) { flags.push(e instanceof W.LinkError); }
        try { new W.Memory({initial:1,shared:true}); } catch(e) { flags.push(e instanceof TypeError); }
        flags.join()
    "#), "true,false,65536,41,42,1,65536,131072,42,99,99,100,true,true");
}

#[test]
fn promising_exports_settle_results_and_import_errors_once() {
    let mut p = page(r#"(module
        (import "m" "f" (func $f (param i32) (result i32)))
        (func (export "run") (param i32) (result i32) local.get 0 call $f i32.const 1 i32.add)
    )"#);
    assert_eq!(eval(&mut p, r#"
        const W = WebAssembly;
        var count=0, events=[];
        let f = new W.Suspending(x=>{ ++count; if (!x) throw 17; return x; });
        let run = new W.Instance(mod,{m:{f}}).exports.run;
        let promise = W.promising(run);
        promise(41).then(v=>events.push(v));
        promise(0).catch(e=>events.push(e));
        try { W.promising(()=>0); } catch(e) { events.push(e instanceof TypeError); }
        [typeof f,promise.length,count].join()
    "#), "object,1,2");
    assert_eq!(eval(&mut p, "events.join()"), "true,42,17");
}
