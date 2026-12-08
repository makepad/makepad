//! Modern web platform essentials: Web Locks (in a document and across a worker), the origin
//! private file system (directory handles, writable streams, a worker's sync access handle),
//! the Permissions API over the runtime's policies, and View Transitions' promise lifecycle.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{MediaDevicePolicy, PageSession, RuntimeConfig, RuntimeEvent, WebAudioPolicy};
use makepad_web_types::{ClipboardPayload, FixedTextMeasurer, MemoryClipboardHost, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://app.example";

/// A page at `ORIGIN/` whose transport serves `routes` (path, body) as JavaScript.
fn page(config: RuntimeConfig, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    let html = [("/", "<!doctype html><body></body>")];
    for (path, body) in html.iter().chain(routes) {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        let mime = if *path == "/" { "text/html" } else { "text/javascript" };
        response.headers = vec![("content-type".into(), mime.into())];
        mock.insert("GET", &Url::parse(&format!("{ORIGIN}{path}")).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, mock);
    page.handle_command(PageCommand::Navigate { url: format!("{ORIGIN}/") }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

/// Turns the page's event loop until `expr` reads `want`.
fn wait_for(page: &mut PageSession, expr: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while eval(page, expr) != want {
        assert!(Instant::now() < deadline, "timed out waiting for {expr} == {want} (got {})", eval(page, expr));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::sleep(Duration::from_millis(1));
    }
}

const QUERY: &str = "window.q = ''; navigator.locks.query().then(r => q = ['held', ...r.held.map(l => l.name + ':' + l.mode), 'pending', ...r.pending.map(l => l.name + ':' + l.mode)].join(' '));";

#[test]
fn web_locks_exclusive_shared_if_available_steal_and_query() {
    let mut p = page(RuntimeConfig::default(), &[]);
    eval(&mut p, r#"
        window.log = []; window.rel = {}; {
        const L = navigator.locks;
        const hold = key => new Promise(r => rel[key] = r);
        L.request('ex', lock => { log.push('A:' + lock.name + ':' + lock.mode + ':' + (lock instanceof Lock)); return hold('A'); })
            .then(v => log.push('A-result:' + v));
        L.request('ex', () => { log.push('B'); return 'b'; }).then(v => log.push('B-result:' + v));
        L.request('sh', { mode: 'shared' }, l => { log.push('S1:' + l.mode); return hold('S1'); });
        L.request('sh', { mode: 'shared' }, () => { log.push('S2'); return hold('S2'); });
        L.request('sh', () => { log.push('X'); });
        L.request('ex', { ifAvailable: true }, l => { log.push('IA:' + l); return 'ia'; }).then(v => log.push('IA-result:' + v));
        const ac = new AbortController();
        window.aborted = L.request('ex', { signal: ac.signal }, () => log.push('never')).catch(e => log.push('abort:' + e.name));
        ac.abort(); }
    "#);
    wait_for(&mut p, "log.slice().sort().join()", "A:ex:exclusive:true,IA-result:ia,IA:null,S1:shared,S2,abort:AbortError");
    eval(&mut p, QUERY);
    wait_for(&mut p, "q", "held ex:exclusive sh:shared sh:shared pending ex:exclusive sh:exclusive");

    eval(&mut p, "log = []; rel.A('a');");
    wait_for(&mut p, "log.join()", "A-result:a,B,B-result:b");
    eval(&mut p, "rel.S1(); rel.S2();");
    wait_for(&mut p, "log.join()", "A-result:a,B,B-result:b,X");

    eval(&mut p, r#"
        log = [];
        navigator.locks.request('st', () => new Promise(() => {})).catch(e => log.push('victim:' + e.name));
        Promise.resolve().then(() => navigator.locks.request('st', { steal: true }, l => log.push('thief:' + l.mode)));
    "#);
    wait_for(&mut p, "log.slice().sort().join()", "thief:exclusive,victim:AbortError");

    eval(&mut p, r#"
        window.bad = ''; {
        const L = navigator.locks, f = () => 0, signal = new AbortController().signal;
        Promise.allSettled([L.request('-reserved', f), L.request('a', { steal: true, ifAvailable: true }, f),
            L.request('a', { steal: true, mode: 'shared' }, f), L.request('a', { signal, steal: true }, f),
            L.request('a', { signal, ifAvailable: true }, f), L.request('a', { mode: 'bogus' }, f), L.request('a', {})])
            .then(rs => bad = rs.map(r => r.status === 'rejected' ? r.reason.name : 'ok').join()); }
    "#);
    wait_for(&mut p, "bad", "NotSupportedError,NotSupportedError,NotSupportedError,NotSupportedError,NotSupportedError,TypeError,TypeError");
    eval(&mut p, QUERY);
    wait_for(&mut p, "q", "held pending");
}

#[test]
fn web_locks_cross_worker_exclusion_and_teardown_release() {
    let worker = r#"onmessage = async e => {
        const [cmd, name] = e.data;
        if (cmd === 'grab') navigator.locks.request(name, async () => {
            postMessage('worker-got:' + name);
            await new Promise(r => self.release = r);
            postMessage('worker-release:' + name);
        });
        if (cmd === 'release') self.release();
    };"#;
    let mut p = page(RuntimeConfig::default(), &[("/locks.js", worker)]);
    eval(&mut p, "window.log = []; window.w = new Worker('/locks.js'); w.onmessage = e => log.push(e.data); w.postMessage(['grab', 'res']);");
    wait_for(&mut p, "log.join()", "worker-got:res");
    eval(&mut p, "navigator.locks.request('res', () => log.push('main-got:res'));");
    eval(&mut p, "window.ids = ''; navigator.locks.query().then(r => ids = [r.held.length, r.pending.length, r.held[0].clientId !== r.pending[0].clientId].join());");
    wait_for(&mut p, "ids", "1,1,true");
    // The main thread's request waits however many turns pass while the worker holds the lock.
    for _ in 0..20 { p.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut p, "log.join()"), "worker-got:res", "the worker's exclusive lock keeps the document waiting");
    eval(&mut p, "w.postMessage(['release']);");
    wait_for(&mut p, "log.slice().sort().join()", "main-got:res,worker-got:res,worker-release:res");

    // A terminated worker's locks are released, and the next waiter is granted.
    eval(&mut p, "log = []; w.postMessage(['grab', 'td']);");
    wait_for(&mut p, "log.join()", "worker-got:td");
    eval(&mut p, "navigator.locks.request('td', () => log.push('main-got:td')); w.terminate();");
    wait_for(&mut p, "log.join()", "worker-got:td,main-got:td");
    eval(&mut p, QUERY);
    wait_for(&mut p, "q", "held pending");
}

#[test]
fn opfs_directory_file_writable_and_security_validation() {
    let mut p = page(RuntimeConfig::default(), &[]);
    eval(&mut p, r#"window.res = ''; (async () => {
        const root = await navigator.storage.getDirectory();
        const dir = await root.getDirectoryHandle('docs', { create: true });
        const fh = await dir.getFileHandle('a.txt', { create: true });
        const w = await fh.createWritable();
        await w.write('hello world');
        await w.seek(0);
        await w.write(new TextEncoder().encode('J'));
        await w.write({ type: 'write', position: 6, data: new Blob(['W']) });
        await w.truncate(8);
        await w.close();
        const file = await fh.getFile();
        const text = await file.text();
        const w2 = await fh.createWritable({ keepExistingData: true });
        await w2.seek(8); await w2.write('!'); await w2.close();
        const kept = await (await fh.getFile()).text();
        const w3 = await fh.createWritable(); await w3.write('zzz'); await w3.abort();
        const aborted = await (await fh.getFile()).text();
        await root.getFileHandle('top.bin', { create: true });
        const entries = []; for await (const [n, h] of root) entries.push(n + ':' + h.kind);
        const keys = []; for await (const k of root.keys()) keys.push(k);
        const rel = await root.resolve(fh), outside = await dir.resolve(root);
        const same = await fh.isSameEntry(await dir.getFileHandle('a.txt'));
        const errs = [];
        for (const f of [() => root.getFileHandle('../escape', { create: true }), () => root.getFileHandle('..'),
            () => root.getDirectoryHandle('a/b', { create: true }), () => root.getFileHandle('a\\b', { create: true }),
            () => root.getFileHandle(''), () => root.getFileHandle('missing'), () => root.getFileHandle('docs'), () => root.removeEntry('docs')]) {
            try { await f(); errs.push('ok'); } catch (e) { errs.push(e.name); }
        }
        await root.removeEntry('docs', { recursive: true });
        const after = []; for await (const n of root.keys()) after.push(n);
        let gone; try { await fh.getFile(); gone = 'ok'; } catch (e) { gone = e.name; }
        const est = await navigator.storage.estimate();
        res = [text, file.name, file.size, file instanceof File, kept, aborted, entries.join(' '), keys.join(' '), rel.join('/'),
            outside, same, errs.join(), after.join(), gone, est.usage, est.quota > 0, typeof fh.createSyncAccessHandle,
            root instanceof FileSystemDirectoryHandle, fh instanceof FileSystemHandle, w instanceof WritableStream, fh.name, root.name === ''].join('|');
    })().catch(e => res = 'ERR ' + e.name + ': ' + e.message);"#);
    wait_for(&mut p, "res", "Jello Wo|a.txt|8|true|Jello Wo!|Jello Wo!|docs:directory top.bin:file|docs top.bin|docs/a.txt|\
        |true|TypeError,TypeError,TypeError,TypeError,TypeError,NotFoundError,TypeMismatchError,InvalidModificationError|top.bin|NotFoundError|0|true|undefined|true|true|true|a.txt|true");

    // An insecure origin has no OPFS at all.
    let mut insecure = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), {
        let mut mock = MockTransport::default();
        let mut r = RawHttpResponse::new(200, b"<!doctype html>".to_vec());
        r.headers = vec![("content-type".into(), "text/html".into())];
        mock.insert("GET", &Url::parse("http://plain.example/").unwrap(), r);
        mock
    });
    insecure.handle_command(PageCommand::Navigate { url: "http://plain.example/".into() }, &mut FixedTextMeasurer);
    insecure.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert_eq!(eval(&mut insecure, "[typeof navigator.storage, typeof navigator.locks, typeof navigator.permissions].join()"), "undefined,undefined,object");
}

#[test]
fn opfs_worker_sync_access_handle_roundtrip_and_exclusive_lock() {
    let worker = r#"(async () => {
        const root = await navigator.storage.getDirectory();
        const fh = await root.getFileHandle('db.sqlite', { create: true });
        const h = await fh.createSyncAccessHandle();
        let second, writable, closed;
        try { await fh.createSyncAccessHandle(); second = 'ok'; } catch (e) { second = e.name; }
        try { await fh.createWritable(); writable = 'ok'; } catch (e) { writable = e.name; }
        const enc = new TextEncoder();
        const n1 = h.write(enc.encode('abcdef'));
        const n2 = h.write(enc.encode('XY'), { at: 2 });
        const n3 = h.write(enc.encode('!'));
        const buf = new Uint8Array(10);
        const r = h.read(buf, { at: 0 });
        const s1 = new TextDecoder().decode(buf.subarray(0, r));
        h.truncate(4); h.flush();
        const size = h.getSize();
        const view = new Uint8Array(new ArrayBuffer(8), 2, 4);
        const r2 = h.read(view, { at: 1 });
        h.close(); h.close();
        try { h.getSize(); closed = 'ok'; } catch (e) { closed = e.name; }
        const h2 = await fh.createSyncAccessHandle(); const size2 = h2.getSize(); h2.close();
        const text = await (await fh.getFile()).text();
        postMessage([n1, n2, n3, r, s1, size, r2, new TextDecoder().decode(view.subarray(0, r2)), second, writable, closed, size2, text,
            typeof FileSystemSyncAccessHandle].join('|'));
    })().catch(e => postMessage('ERR ' + e.name + ': ' + e.message));"#;
    let mut p = page(RuntimeConfig::default(), &[("/sah.js", worker)]);
    eval(&mut p, "window.res = ''; new Worker('/sah.js').onmessage = e => res = e.data;");
    wait_for(&mut p, "res", "6|2|1|6|abXY!f|4|3|bXY|NoModificationAllowedError|NoModificationAllowedError|InvalidStateError|4|abXY|function");
    eval(&mut p, r#"window.main = ''; (async () => {
        const fh = await (await navigator.storage.getDirectory()).getFileHandle('db.sqlite');
        main = [await (await fh.getFile()).text(), typeof fh.createSyncAccessHandle, typeof FileSystemSyncAccessHandle].join('|');
    })();"#);
    wait_for(&mut p, "main", "abXY|undefined|undefined");
}

#[test]
fn permissions_query_reflects_real_policies_and_rejects_unknown() {
    const QUERY_ALL: &str = r#"window.res = ''; (async () => {
        const names = ['camera', 'microphone', 'clipboard-read', 'clipboard-write', 'persistent-storage', 'web-audio', 'notifications', 'display-capture'];
        const states = [];
        for (const name of names) states.push((await navigator.permissions.query({ name })).state);
        const s = await navigator.permissions.query({ name: 'camera' });
        let changed = 0; s.onchange = () => changed++;
        const errs = [];
        for (const d of [{ name: 'bogus-permission' }, {}, 'camera']) {
            try { await navigator.permissions.query(d); errs.push('ok'); } catch (e) { errs.push(e.name); }
        }
        res = [states.join(), s.name, s instanceof PermissionStatus, s instanceof EventTarget, typeof s.onchange, errs.join()].join('|');
    })().catch(e => res = 'ERR ' + e);"#;
    let mut p = page(RuntimeConfig::default(), &[]);
    eval(&mut p, QUERY_ALL);
    wait_for(&mut p, "res", "denied,denied,denied,denied,granted,denied,denied,denied|camera|true|true|function|TypeError,TypeError,TypeError");

    let clip = Arc::new(MemoryClipboardHost::new(ClipboardPayload::text("x")));
    let config = RuntimeConfig {
        media_device_policy: MediaDevicePolicy::AllowAllForTests, web_audio_policy: WebAudioPolicy::AllowAll,
        clipboard_host: Some(clip), clipboard_read_policy: makepad_web_types::ClipboardReadPolicy::PromptPerOrigin,
        ..RuntimeConfig::default()
    };
    let mut p = page(config, &[]);
    eval(&mut p, QUERY_ALL);
    let rtc = if cfg!(feature = "rtc") { "granted" } else { "denied" };
    let audio = if cfg!(feature = "audio") { "granted" } else { "denied" };
    wait_for(&mut p, "res", &format!("{rtc},{rtc},prompt,granted,granted,{audio},denied,denied|camera|true|true|function|TypeError,TypeError,TypeError"));
}

#[test]
fn view_transitions_lifecycle_order_and_skip() {
    let mut p = page(RuntimeConfig::default(), &[]);
    eval(&mut p, r#"
        window.order = []; {
        const t = document.startViewTransition(() => { order.push('cb'); document.body.dataset.state = 'new'; });
        t.updateCallbackDone.then(() => order.push('done'));
        t.ready.then(() => order.push('ready'));
        t.finished.then(() => order.push('finished:' + document.body.dataset.state));
        order.push('sync:' + (t instanceof ViewTransition)); }
    "#);
    wait_for(&mut p, "order.join()", "sync:true,cb,done,ready,finished:new");

    eval(&mut p, r#"
        window.failed = []; {
        const t = document.startViewTransition({ update: async () => { throw new Error('boom'); } });
        t.updateCallbackDone.catch(e => failed.push('done:' + e.message));
        t.ready.catch(e => failed.push('ready:' + e.message));
        t.finished.catch(e => failed.push('finished:' + e.message)); }
    "#);
    wait_for(&mut p, "failed.join()", "done:boom,ready:boom,finished:boom");

    eval(&mut p, r#"
        window.skipped = []; {
        const a = document.startViewTransition(() => skipped.push('cb-a'));
        a.skipTransition();
        a.ready.catch(e => skipped.push('ready-a:' + e.name));
        a.updateCallbackDone.then(() => skipped.push('done-a'));
        a.finished.then(() => skipped.push('finished-a'));
        const b = document.startViewTransition(() => skipped.push('cb-b'));
        b.ready.catch(e => skipped.push('ready-b:' + e.name));
        const c = document.startViewTransition();
        c.ready.then(() => skipped.push('ready-c'));
        c.finished.then(() => skipped.push('finished-c')); }
    "#);
    wait_for(&mut p, "skipped.slice().sort().join()", "cb-a,cb-b,done-a,finished-a,finished-c,ready-a:AbortError,ready-b:AbortError,ready-c");
    assert_eq!(eval(&mut p, "skipped.indexOf('done-a') < skipped.indexOf('finished-a') && skipped.indexOf('ready-c') < skipped.indexOf('finished-c')"), "true",
        "finished follows the update even when skipped, and ready precedes finished");
}
