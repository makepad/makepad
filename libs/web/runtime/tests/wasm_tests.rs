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
        response.headers = vec![
            ("content-type".into(), mime.into()),
            ("cross-origin-opener-policy".into(), "same-origin".into()),
            ("cross-origin-embedder-policy".into(), "require-corp".into()),
        ];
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
fn async_compilation_uses_bounded_workers_and_the_calling_realm() {
    use std::collections::HashSet;
    use std::sync::{mpsc, Arc};
    let site = std::thread::current().id();
    let (tx, rx) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || {
            let worker = std::thread::current();
            if worker.name() == Some("web-wasm") { let _ = tx.send(worker.id()); }
        })),
        ..Default::default()
    };
    let mut p = PageSession::with_transport(Size::new(320.,200.), config, MockTransport::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://app.example/".into(),
        html: "<!doctype html><iframe id=child></iframe>".into() }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
    eval(&mut p, r#"
        window.result = '';
        window.A = document.getElementById('child').contentWindow.WebAssembly;
        window.bytes = new Uint8Array([0,97,115,109,1,0,0,0]);
        window.response = () => new Response(bytes, {headers:{'Content-Type':'application/wasm'}});
        A.compileStreaming(response()).then(
            m => window.result = String(m instanceof A.Module && !(m instanceof WebAssembly.Module)),
            e => window.result = String(e));
    "#);
    p.collect_garbage();
    assert_eq!(completed(&mut p), "true");
    let mut workers = HashSet::from([rx.recv_timeout(Duration::from_secs(1)).expect("compileStreaming worker wake")]);
    eval(&mut p, &format!("window.kernel = new Uint8Array({:?})", fixture()));
    eval(&mut p, r#"
        window.result = '';
        (async () => {
            if (A.JSTag === WebAssembly.JSTag || !(A.JSTag instanceof A.Tag)) throw Error('JSTag realm');
            const child = new A.Instance(new A.Module(kernel), {env:{hook:n => n}});
            try { child.exports.trap(); throw Error('missing trap'); }
            catch (err) { if (!(err instanceof A.RuntimeError) || err instanceof WebAssembly.RuntimeError) throw err; }
            const jobs = [A.instantiateStreaming(response()), A.compile(bytes.subarray(1)).catch(e => e)];
            for (let i = 0; i < 12; i++) jobs.push(WebAssembly.compile(bytes));
            jobs.push(WebAssembly.instantiate(kernel, {env:{hook:n => n + 2n}}));
            const [pair, error, ...modules] = await Promise.all(jobs);
            const last = modules.pop();
            window.result = String(pair.module instanceof A.Module && pair.instance instanceof A.Instance &&
                error instanceof A.CompileError && modules.every(m => m instanceof WebAssembly.Module) &&
                last.instance.exports.roundtrip(5n) === 7n);
        })().catch(e => window.result = String(e));
    "#);
    p.collect_garbage();
    assert_eq!(completed(&mut p), "true");
    workers.extend(rx.try_iter());
    assert!(!workers.contains(&site));
    assert!(workers.len() <= 2, "workers must be reused across requests");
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
            const imports = {get env(){
                check(!window.event, 'private compiler channel must stay hidden');
                reads++;
                return {hook: n => n};
            }};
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
fn wasm_tag_imports_and_exceptions_preserve_identity_across_js_callbacks_and_gc() {
    let bytes = makepad_web_wasm::wast::wat_to_wasm(r#"(module
        (import "env" "tag" (tag $tag (param i32)))
        (import "env" "hook" (func $hook))
        (import "env" "js" (tag $js (param externref)))
        (export "event" (tag $tag))
        (func (export "raise") (param i32) local.get 0 throw $tag)
        (tag $local (export "local") (param i64 externref))
        (func (export "raiseLocal") (param i64 externref) local.get 0 local.get 1 throw $local)
        (func (export "raiseJS") (param externref) local.get 0 throw $js)
        (func (export "read") (result i32) (try_table (catch $tag 0) (call $hook)) unreachable)
        (func (export "readJS") (result externref) (try_table (catch $js 0) (call $hook)) unreachable)
        (global $held (mut exnref) (ref.null noexn))
        (func (export "stash")
            (block $caught (result exnref) (try_table (catch_all_ref $caught) (call $hook)) unreachable)
            global.set $held)
        (func (export "restore") global.get $held throw_ref)
        (func (export "rethrow")
            (block $caught (result exnref) (try_table (catch_all_ref $caught) (call $hook)) unreachable)
            throw_ref))"#).unwrap();
    let mut p = page();
    eval(&mut p, &format!("window.module = new WebAssembly.Module(new Uint8Array({bytes:?}))"));
    let result = eval(&mut p, r#"(() => {
        const W = WebAssembly;
        const check = (v, s) => { if (!v) throw Error(s); };
        const thrown = fn => { try { fn(); } catch (e) { return e; } throw Error('missing exception'); };
        const tag = new W.Tag({parameters: ['i32']});
        const other = new W.Tag({parameters: ['i32']});
        const jsError = {message: 'plain JS exception'};
        let next = new W.Exception(tag, [91], {traceStack: true});
        check(next.is(tag) && !next.is(other) && next.getArg(tag, 0) === 91, 'tag identity');
        check(typeof next.stack === 'string', 'exception trace');
        check(thrown(() => next.getArg(other, 0)) instanceof TypeError, 'wrong tag');
        check(thrown(() => next.getArg(tag, 1)) instanceof RangeError, 'payload bound');
        check(thrown(() => new W.Exception(tag, [])) instanceof TypeError, 'arity');
        check(thrown(() => new W.Exception(W.JSTag, [1])) instanceof TypeError, 'reserved tag');
        check(W.Module.imports(module).map(i => i.kind).join() === 'tag,function,tag', 'import order');
        check(W.Module.exports(module).slice(0, 3).map(i => i.kind).join() === 'tag,function,tag', 'export order');
        const env = {tag, hook(){ throw next; }, js: W.JSTag};
        const e = new W.Instance(module, {env}).exports;
        check(e.event === tag && e.local instanceof W.Tag, 'exported tags');
        check(e.local !== new W.Instance(module, {env}).exports.local, 'fresh definitions');
        check(e.read() === 91 && thrown(e.rethrow) === next, 'JS to Wasm');
        next.note = {code: 19};
        e.stash();
        window.restore = e.restore;
        next = jsError;
        check(e.readJS() === jsError && thrown(e.rethrow) === jsError, 'JSTag catch and rethrow');
        check(thrown(() => e.raiseJS(jsError)) === jsError, 'JSTag throw');
        const raised = thrown(() => e.raise(73));
        check(raised instanceof W.Exception && raised.is(tag) && raised.getArg(tag, 0) === 73, 'Wasm to JS');
        env.tag = W.JSTag;
        check(thrown(() => new W.Instance(module, {env})) instanceof W.LinkError, 'signature mismatch');
        window.localTag = e.local;
        window.savedException = thrown(() => e.raiseLocal(9007199254740993n, {code: 37}));
        return 'ok';
    })()"#);
    assert_eq!(result, "ok");
    p.collect_garbage();
    assert_eq!(eval(&mut p, r#"savedException.is(localTag) &&
        savedException.getArg(localTag, 0) === 9007199254740993n &&
        savedException.getArg(localTag, 1).code === 37"#), "true");
    assert_eq!(eval(&mut p, r#"(() => {
        try { restore(); } catch (e) { return e.note.code === 19 && typeof e.stack === 'string'; }
    })()"#), "true", "Wasm's exnref keeps the original JS wrapper and properties");
}

#[test]
fn an_exposed_memory_buffer_keeps_its_transfer_rules_after_collection() {
    let mut p = page();
    eval(&mut p, r#"
        window.b = new WebAssembly.Memory({initial:1}).buffer;
        Object.freeze(b);
        new Uint8Array(b)[0] = 23;
        window.rejected = buffer => {
            try { structuredClone(buffer, {transfer:[buffer]}); return "accepted"; }
            catch (e) { return e.name; }
        };
    "#);
    assert_eq!(eval(&mut p, "rejected(b)"), "DataCloneError");
    p.collect_garbage();
    assert_eq!(eval(&mut p, r#"(() => {
        const other = new WebAssembly.Memory({initial:1}).buffer;
        new Uint8Array(other)[0] = 17;
        const copy = structuredClone(b);
        return [rejected(b), rejected(other), Object.isFrozen(b), Reflect.ownKeys(b).length, new Uint8Array(b)[0],
            new Uint8Array(other)[0], new Uint8Array(copy)[0], rejected(copy), copy.byteLength].join();
    })()"#), "DataCloneError,DataCloneError,true,0,23,17,23,accepted,0");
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

#[test]
fn memory_descriptor_with_i64_addresses_reads_bigint_limits() {
    let mut p = page();
    let kind = |p: &mut PageSession, desc: &str| eval(p, &format!(
        "(() => {{ try {{ new WebAssembly.Memory({desc}); return 'made'; }} catch (e) {{ return e.constructor.name; }} }})()"));
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 262144n}"), "RangeError", "16 GiB is over the page limit");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 1}"), "TypeError", "an i64 limit is a BigInt");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: -1n}"), "TypeError");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 2n, maximum: 1n}"), "RangeError");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 1n, maximum: 281474976710656n}"), "made");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 1n, maximum: 281474976710657n}"), "RangeError");
    assert_eq!(kind(&mut p, "{address: 'i64', initial: 4294967297n}"), "RangeError", "must not wrap to one page");
    assert_eq!(kind(&mut p, "{address: 'i16', initial: 1}"), "TypeError");
    assert_eq!(kind(&mut p, "{address: 'i32', initial: 1, maximum: 65536}"), "made");
    assert_eq!(kind(&mut p, "{address: 'i32', initial: 1, maximum: 65537}"), "RangeError");
    assert_eq!(kind(&mut p, "{address: 'i32', initial: 65536}"), "RangeError", "over this page's heap budget");

    let bytes = makepad_web_wasm::wast::wat_to_wasm(r#"(module
        (import "env" "mem" (memory i64 1))
        (func (export "size") (result i64) memory.size)
        (func (export "read") (param i64) (result i32) local.get 0 i32.load8_u)
        (func (export "grow") (param i64) (result i64) local.get 0 memory.grow))"#).unwrap();
    assert_eq!(eval(&mut p, &format!(r#"
        (() => {{
            const W = WebAssembly;
            const mem = new W.Memory({{address:'i64', initial:1n, maximum:4294967297n}});
            const first = mem.buffer;
            new Uint8Array(first)[0] = 77;
            const mod = new W.Module(new Uint8Array({bytes:?}));
            const e = new W.Instance(mod, {{env:{{mem}}}}).exports;
            if (e.size() !== 1n || e.read(0n) !== 77) return 'import';
            try {{ mem.grow(1); return 'number'; }} catch (err) {{ if (!(err instanceof TypeError)) throw err; }}
            try {{ mem.grow(4294967296n); return 'overflow'; }} catch (err) {{ if (!(err instanceof RangeError)) throw err; }}
            if (e.grow(4294967296n) !== -1n || mem.buffer !== first) return 'failed growth';
            if (mem.grow(1n) !== 1n || first.byteLength !== 0 || e.size() !== 2n) return 'JS growth';
            const second = mem.buffer;
            if (e.grow(1n) !== 2n || second.byteLength !== 0 || e.size() !== 3n) return 'Wasm growth';
            if (e.read(0n) !== 77 || e.read(131072n) !== 0) return 'grown bytes';
            return 'ok';
        }})()
    "#)), "ok");
}

/// A module with no imports exporting `fib(n)`: recursive, so its calls go through the store's
/// call path, where a JIT backend takes them.
fn fib_module() -> String {
    let fib: &[u8] = &[0, 0x20,0, 0x41,2, 0x48, 4,0x7f, 0x20,0, 5,
        0x20,0, 0x41,1, 0x6b, 0x10,0, 0x20,0, 0x41,2, 0x6b, 0x10,0, 0x6a, 11, 11];
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    let mut code = vec![1, fib.len() as u8];
    code.extend(fib);
    for (id, payload) in [(1, &[1, 0x60, 1, 0x7f, 1, 0x7f][..]), (3, &[1, 0]), (7, &b"\x01\x03fib\x00\x00"[..]), (10, code.as_slice())] {
        m.extend([id, payload.len() as u8]);
        m.extend(payload);
    }
    m.iter().map(u8::to_string).collect::<Vec<_>>().join(",")
}

/// The JIT switch is off by default: no backend is made and nothing is mapped, however hot the
/// code. On, hot Wasm and hot JS (past the calls that pay for compiling) run as native code with the
/// interpreters' results; the Wasm instance made while it was off takes it up too. Off again,
/// both runtimes release every mapping before the backends go, and the interpreters run on. A
/// document installed while it is on starts with it.
#[test]
fn jit_toggle_default_off_allocates_zero_code_mappings_and_on_executes_both_wasm_and_js_jit() {
    use makepad_web_runtime::{JitStats, JIT_SUPPORTED};
    // The stack of a site thread, which the JIT's own stack guard measures.
    std::thread::Builder::new().stack_size(8 << 20).spawn(|| {
        assert!(!RuntimeConfig::default().jit_enabled, "off by default");
        let mut p = PageSession::with_transport(Size::new(320., 200.), RuntimeConfig::default(), MockTransport::default());
        let load = |p: &mut PageSession| p.handle_command(PageCommand::LoadHtml {
            base_url: "https://app.example/".into(), html: "<!doctype html><body></body>".into() }, &mut FixedTextMeasurer);
        load(&mut p);
        let off = JitStats { supported: JIT_SUPPORTED, ..JitStats::default() };
        assert_eq!(p.jit_stats(), off, "off: no backend and no mapping");
        eval(&mut p, &format!(r#"
            window.fib = new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([{}])), {{}}).exports.fib;
            function mix(h, i) {{ return (h * 31 + i) | 0; }}
            window.hot = () => {{ let h = 7; for (let i = 0; i < 2000; i++) h = mix(h, i); return fib(18) + ',' + h; }};
        "#, fib_module()));
        let expected = format!("2584,{}", (0..2000).fold(7i32, |h, i| h.wrapping_mul(31).wrapping_add(i)));
        assert_eq!(eval(&mut p, "hot()"), expected, "the interpreters");
        assert_eq!(p.jit_stats(), off, "hot code with the JIT off maps nothing");

        assert_eq!(p.set_jit_enabled(true), None, "turning it on releases nothing");
        let on = p.jit_stats();
        assert!(on.enabled && on.js_backend_active == JIT_SUPPORTED && on.wasm_backend_active == JIT_SUPPORTED, "{on:?}");
        assert_eq!(eval(&mut p, "hot()"), expected, "native code computes what the interpreters did");
        let hot = p.jit_stats();
        if JIT_SUPPORTED {
            for (what, c) in [("Wasm", hot.wasm), ("JS", hot.js)] {
                assert!(c.compiled_funcs > 0 && c.jit_calls > 0 && c.live_code_mappings > 0, "{what} ran natively: {c:?}");
            }
        } else {
            assert_eq!(hot, JitStats { enabled: true, ..off }, "a build without the JIT stays in the interpreters");
        }

        let released = p.set_jit_enabled(false);
        if JIT_SUPPORTED {
            let r = released.expect("both backends were released");
            assert!(!r.enabled && !r.js_backend_active && !r.wasm_backend_active, "{r:?}");
            assert_eq!((r.js.live_code_mappings, r.wasm.live_code_mappings), (0, 0), "every mapping released: {r:?}");
            assert_eq!((r.js.code_mappings_created, r.wasm.code_mappings_created), (hot.js.code_mappings_created, hot.wasm.code_mappings_created));
        } else {
            assert_eq!(released, None);
        }
        assert_eq!(p.jit_stats(), off, "off again: the backends are gone");
        assert_eq!(eval(&mut p, "hot()"), expected, "and the interpreters run on");
        assert_eq!(p.jit_stats(), off, "mapping nothing");

        p.set_jit_enabled(true);
        load(&mut p);
        let next = p.jit_stats();
        assert_eq!((next.enabled, next.js_backend_active, next.wasm_backend_active), (true, JIT_SUPPORTED, JIT_SUPPORTED),
            "a new document starts with the JIT on");
        assert_eq!((next.js, next.wasm), Default::default(), "its own backends, nothing compiled yet");
        assert!(p.set_jit_enabled(false).is_some() == JIT_SUPPORTED && p.jit_stats() == off);
    }).unwrap().join().unwrap();
}

/// Live dedicated workers and service workers receive `SetJitEnabled` transitions, and a
/// shared `jit_gate` keeps newly spawned workers off once the gate is lowered.
#[test]
fn jit_toggle_propagates_to_dedicated_and_service_workers() {
    use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
    let mut mock = MockTransport::default();
    let worker_js = b"onmessage = e => { let h = e.data; for (let i = 0; i < 60; i++) h = ((h * 31) + i) | 0; postMessage(h); };";
    let sw_js = b"self.addEventListener('install', () => self.skipWaiting());
        self.addEventListener('activate', e => e.waitUntil(clients.claim()));
        self.addEventListener('message', e => {
            let h = e.data; for (let i = 0; i < 60; i++) h = ((h * 31) + i) | 0;
            e.source.postMessage(h);
        });";
    for (path, mime, body) in [
        ("/", "text/html", b"<!doctype html><body></body>".as_slice()),
        ("/w.js", "text/javascript", worker_js.as_slice()),
        ("/sw.js", "text/javascript", sw_js.as_slice()),
    ] {
        let mut r = RawHttpResponse::new(200, body.to_vec());
        r.headers.push(("content-type".into(), mime.into()));
        mock.insert("GET", &Url::parse(&format!("https://app.example{path}")).unwrap(), r);
    }
    let gate = Arc::new(AtomicBool::new(false));
    let config = RuntimeConfig { jit_gate: Some(gate.clone()), ..Default::default() };
    assert!(!config.effective_jit_enabled(), "gate starts off");
    let mut p = PageSession::with_transport(Size::new(320., 200.), config, mock);
    p.handle_command(PageCommand::Navigate { url: "https://app.example/".into() }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));

    eval(&mut p, r#"
        window.result = 'pending';
        window.w = new Worker('/w.js');
        window.wReplies = [];
        w.onmessage = e => wReplies.push(e.data);
        (async () => {
            await navigator.serviceWorker.register('/sw.js');
            await navigator.serviceWorker.ready;
            if (!navigator.serviceWorker.controller) {
                await new Promise(r => navigator.serviceWorker.addEventListener('controllerchange', r, { once: true }));
            }
            window.swReplies = [];
            navigator.serviceWorker.onmessage = e => swReplies.push(e.data);
            window.result = 'ready';
        })().catch(e => window.result = String(e));
    "#);
    assert_eq!(completed(&mut p), "ready");

    let expect = |seed: i32| (0..60).fold(seed, |h, i| h.wrapping_mul(31).wrapping_add(i));
    let wait_len = |p: &mut PageSession, expr: &str, want: usize| {
        eval(p, "window.result = 'pending';");
        eval(p, &format!("window._poll = setInterval(() => {{ if ({expr} >= {want}) {{ clearInterval(window._poll); window.result = 'ok'; }} }}, 1);"));
        assert_eq!(completed(p), "ok");
    };

    // Toggle ON -> both live workers handle hot JS loops -> toggle OFF -> both + new worker stay interpreter-safe.
    gate.store(true, Ordering::Release);
    p.set_jit_enabled(true);
    eval(&mut p, "w.postMessage(3); navigator.serviceWorker.controller.postMessage(3);");
    wait_len(&mut p, "wReplies.length + swReplies.length", 2);

    gate.store(false, Ordering::Release);
    p.set_jit_enabled(false);
    assert!(!gate.load(Ordering::Acquire) && !p.jit_enabled());
    eval(&mut p, "w.postMessage(5); navigator.serviceWorker.controller.postMessage(5); window.w2 = new Worker('/w.js'); w2.onmessage = e => wReplies.push(e.data); w2.postMessage(9);");
    wait_len(&mut p, "wReplies.length + swReplies.length", 5);
    assert_eq!(eval(&mut p, "wReplies.join() + '|' + swReplies.join()"),
        format!("{},{},{}|{},{}", expect(3), expect(5), expect(9), expect(3), expect(5)));
    eval(&mut p, "w.terminate(); w2.terminate();");
}
