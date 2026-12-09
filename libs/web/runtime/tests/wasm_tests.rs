#![cfg(feature = "wasm")]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

/// A module with a bounded memory, an i64 JS import, and small functions which cross the
/// host boundary, grow memory, read a byte, trap, and produce a vector.
fn fixture() -> Vec<u8> {
    fn section(out: &mut Vec<u8>, id: u8, data: &[u8]) {
        assert!(data.len() < 128);
        out.extend([id, data.len() as u8]);
        out.extend(data);
    }
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    section(&mut m, 1, &[4, 0x60,1,0x7e,1,0x7e, 0x60,0,1,0x7f, 0x60,1,0x7f,1,0x7f, 0x60,0,1,0x7b]);
    section(&mut m, 2, &[1, 3,b'e',b'n',b'v', 4,b'h',b'o',b'o',b'k', 0,0]);
    section(&mut m, 3, &[7,0,1,2,3,1,1,1]);
    section(&mut m, 5, &[1,1,1,4]);
    let mut exports = vec![8];
    for (name, kind, i) in [("memory",2,0),("roundtrip",0,1),("load",0,2),("grow",0,3),
        ("vector",0,4),("trap",0,5),("callThenLoad",0,6),("spin",0,7)] {
        exports.push(name.len() as u8);
        exports.extend(name.bytes());
        exports.extend([kind,i]);
    }
    section(&mut m, 7, &exports);
    let mut vector = vec![0xfd,12];
    vector.extend([0;16]);
    let bodies: &[&[u8]] = &[&[0x20,0,0x10,0], &[0x41,0,0x2d,0,0], &[0x20,0,0x40,0], &vector,
        &[0], &[0x42,1,0x10,0,0x1a,0x41,0,0x2d,0,0], &[3,0x40,12,0,11,0]];
    let mut code = vec![bodies.len() as u8];
    for body in bodies {
        code.extend([(body.len()+2) as u8, 0]);
        code.extend(*body);
        code.push(11);
    }
    section(&mut m, 10, &code);
    m
}

fn page() -> PageSession {
    let mut mock = MockTransport::default();
    for (path, mime, body) in [
        ("/", "text/html", b"<!doctype html><body></body>".to_vec()),
        ("/kernel.wasm", "application/wasm", fixture()),
        ("/echo.js", "text/javascript", b"onmessage = e => postMessage(e.data.length);".to_vec()),
    ] {
        let mut response = RawHttpResponse::new(200, body);
        response.headers = vec![("content-type".into(), mime.into())];
        mock.insert("GET", &Url::parse(&format!("https://app.example{path}")).unwrap(), response);
    }
    let mut p = PageSession::with_transport(Size::new(320.,200.), RuntimeConfig { script_ops_budget: 50_000, ..Default::default() }, mock);
    p.handle_command(PageCommand::Navigate { url: "https://app.example/".into() }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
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

fn completed(p: &mut PageSession) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = eval(p, "window.result || 'pending'");
        if result != "pending" { return result; }
        assert!(Instant::now() < deadline, "async JS did not finish");
        p.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::park_timeout(Duration::from_millis(1));
    }
}

#[test]
fn js_wasm_instantiate_streaming_memory_grow_detach_and_i64_bigint() {
    let mut p = page();
    eval(&mut p, r#"
        window.result = '';
        (async () => {
            const W = WebAssembly;
            const {instance, module} = await W.instantiateStreaming(fetch('/kernel.wasm'), {env:{hook: n => n+1n}});
            const e = instance.exports;
            const check = (v, s) => { if (!v) throw Error(s); };
            check(module instanceof W.Module && instance instanceof W.Instance, 'wrapper prototypes');
            check(W.Module.imports(module)[0].name === 'hook' && W.Module.exports(module).length === 8, 'reflection');
            let reads = 0;
            const imports = {get env(){ reads++; return {hook: n => n}; }};
            const wire = new Uint8Array(await (await fetch('/kernel.wasm')).arrayBuffer());
            const fromBytes = W.instantiate(wire, imports);
            wire[0] = 255;
            check(reads === 0, 'byte overload defers import lookup');
            check((await fromBytes).instance.exports.roundtrip(5n) === 5n && reads === 1, 'source bytes snapshotted');
            const fromModule = W.instantiate(module, imports);
            check(reads === 2 && (await fromModule) instanceof W.Instance, 'module overload captures imports');
            try { await W.instantiate(module, {env:{hook:42}}); throw Error('accepted bad import'); }
            catch (x) { check(x instanceof W.LinkError, 'link error'); }
            check(e.roundtrip(9007199254740993n) === 9007199254740994n, 'BigInt import/export');
            const old = e.memory.buffer, view = new Uint8Array(old);
            view[0] = 117;
            check(e.load() === 117 && e.memory.buffer === old, 'initial shared bytes and identity');
            check(e.grow(1) === 1 && old.byteLength === 0 && view.byteLength === 0, 'Wasm grow detaches');
            const fresh = e.memory.buffer;
            check(fresh.byteLength === 131072 && new Uint8Array(fresh)[0] === 117, 'grown bytes');
            check(e.grow(5) === -1 && e.memory.buffer === fresh, 'failed Wasm grow');
            try { e.memory.grow(5); throw Error('grow succeeded'); } catch (x) { check(x instanceof RangeError, 'JS grow'); }
            check(e.memory.buffer === fresh, 'failed JS grow preserves views');
            try { e.trap(); throw Error('missing trap'); } catch (x) { check(x instanceof W.RuntimeError, 'trap'); }
            check(new Uint8Array(fresh)[0] === 117, 'trap restores bytes');
            try { e.vector(); throw Error('returned v128'); } catch (x) { check(x instanceof TypeError, 'v128 boundary'); }
            check(e.memory.grow(0) === 2 && fresh.byteLength === 0, 'JS grow zero detaches');
            const bytes = new Uint8Array([0,97,115,109,1,0,0,0]);
            const response = () => new Response(bytes, {headers:{'Content-Type':'application/wasm; charset=binary'}});
            const once = response();
            check((await W.compileStreaming(once)) instanceof W.Module, 'compileStreaming');
            const spoof = new Response(bytes, {status:404, headers:{'Content-Type':'application/wasm'}});
            Object.defineProperty(spoof, 'ok', {value:true});
            const wrong = new Response(bytes);
            Object.defineProperty(wrong, 'headers', {value:response().headers});
            for (const bad of [once, wrong, spoof, {}]) {
                try { await W.compileStreaming(bad); throw Error('accepted bad Response'); }
                catch (x) { check(x instanceof TypeError, 'Response validation'); }
            }
            check(W.validate(bytes) && !W.validate(bytes.subarray(1)), 'validate');
            const sharedBytes = new SharedArrayBuffer(12);
            new Uint8Array(sharedBytes, 4).set(bytes);
            check(W.validate(new DataView(sharedBytes, 4)) && !W.validate(sharedBytes), 'shared BufferSource range');
            try { await W.compile(bytes.subarray(1)); throw Error('compiled bad module'); }
            catch (x) { check(x instanceof W.CompileError, 'compile error'); }
            const table = new W.Table({element:'anyfunc', initial:1});
            table.set(0, e.roundtrip);
            check(table.get(0) === e.roundtrip && table.get(0)(1n) === 2n, 'funcref identity');
            const g = new W.Global({value:'externref', mutable:true}, table);
            check(g.value === table, 'externref');
            g.value = e;
            check(g.valueOf() === e, 'global setter');
            check(new Uint8Array(e.memory.buffer)[0] === 117, 'buffer parked before GC');
            window.savedFunctions = [e.load, e.spin];
            window.result = 'ok';
        })().catch(e => window.result = String(e));
    "#);
    assert_eq!(completed(&mut p), "ok");
    p.collect_garbage();
    let events = p.handle_command(PageCommand::EvalJs { id: 2, source: "savedFunctions[1]()".into() }, &mut FixedTextMeasurer);
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. })
        if value.contains("budget exceeded"))), "Wasm consumes the JS turn's fuel");
    assert_eq!(eval(&mut p, "savedFunctions[0]()"), "117", "export keeps memory alive and restores bytes after fuel exhaustion");
}

#[test]
fn wasm_memory_buffer_rejects_transfer_during_import_callout() {
    let mut p = page();
    eval(&mut p, r#"
        window.result = '';
        (async () => {
            let exports, pending, throwNext = false;
            const tag = Error('import exception');
            const channel = new MessageChannel();
            const check = (v, s) => { if (!v) throw Error(s); };
            const hook = () => {
                const b = exports.memory.buffer;
                for (const [name, action] of [
                    ['TypeError', () => b.transfer()], ['TypeError', () => b.transferToFixedLength()],
                    ['TypeError', () => b.transferToImmutable()],
                    ['DataCloneError', () => structuredClone(b, {transfer:[b]})],
                    ['DataCloneError', () => channel.port1.postMessage(b, [b])]
                ]) {
                    try { action(); throw Error('transfer succeeded'); }
                    catch (e) { check(e.name === name, 'transfer rejected with ' + e.name); }
                }
                check(exports.load() === 13, 'nested Wasm sees live JS bytes');
                const copy = structuredClone(b);
                check(copy !== b && new Uint8Array(copy)[0] === 13, 'copy');
                if (throwNext) { new Uint8Array(b)[0] = 29; throw tag; }
                const stream = new ReadableStream({type:'bytes', start(c){ c.enqueue(new Uint8Array([1,2,3,4])); c.close(); }});
                const reader = stream.getReader({mode:'byob'});
                pending = reader.read(new Uint8Array(b, 0, 4)).then(() => 'accepted', e => e.name);
                exports.memory.grow(1);
                check(b.byteLength === 0, 'reentrant grow detaches');
                new Uint8Array(exports.memory.buffer)[0] = 41;
                return 1n;
            };
            const instance = (await WebAssembly.instantiateStreaming(fetch('/kernel.wasm'), {env:{hook}})).instance;
            exports = instance.exports;
            new Uint8Array(exports.memory.buffer)[0] = 13;
            check(exports.callThenLoad() === 41, 'Wasm resumes with grown, edited bytes');
            check((await pending) === 'TypeError', 'BYOB rejection');
            throwNext = true;
            const live = exports.memory.buffer;
            new Uint8Array(live)[0] = 13;
            try { exports.callThenLoad(); throw Error('missing exception'); }
            catch (e) { check(e === tag, 'preserve thrown identity'); }
            check(exports.memory.buffer === live && new Uint8Array(live)[0] === 29, 'exception restores memory');
            window.result = 'ok';
        })().catch(e => window.result = String(e));
    "#);
    assert_eq!(completed(&mut p), "ok");
}

#[test]
fn worker_wire_gc_during_postmessage_preserves_wasm_memory_buffer() {
    let mut p = page();
    eval(&mut p, r#"
        window.result = '';
        window.worker = new Worker('/echo.js');
        window.shared = new SharedArrayBuffer(4);
        window.weakBuffer = new WeakRef(shared);
        window.worker.onmessage = e => window.result = String(e.data);
    "#);
    p.set_stress_gc(true);
    let before = p.js_heap_stats().unwrap().gc_runs;
    eval(&mut p, r#"
        worker.postMessage({
            get length() {
                window.memory = new WebAssembly.Memory({initial:1});
                const bytes = new Uint8Array(memory.buffer);
                bytes[0] = 37;
                bytes[65535] = 91;
                window.shared = null;
                // The loop back-edge is a collection safepoint in stress mode.
                let sum = 0;
                for (let i = 0; i < 2; i++) sum += bytes[i];
                if (!weakBuffer.deref() || sum !== 37) throw Error('serializer lost a root');
                return bytes.byteLength;
            }
        });
    "#);
    assert!(p.js_heap_stats().unwrap().gc_runs > before, "collection during the send turn");
    p.set_stress_gc(false);
    assert_eq!(completed(&mut p), "65536", "worker received the serialized message");
    p.collect_garbage();
    assert_eq!(eval(&mut p, "weakBuffer.deref() === undefined"), "true", "temporary roots released after send");
    assert_eq!(eval(&mut p, "const bytes = new Uint8Array(memory.buffer); [bytes.length, bytes[0], bytes[65535]].join()"),
        "65536,37,91", "cached linear memory survives serialization and collection");
    eval(&mut p, "worker.terminate()");
}
