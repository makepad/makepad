//! Dedicated Web Workers: blob, module and classic workers, transfers and shared memory, the
//! worker global scope's APIs, the origin policy and quotas, and termination.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{OriginWorkerQuota, PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://app.example";

/// A page at `ORIGIN/` whose transport serves `routes` (path or URL, content type, body).
fn page(config: RuntimeConfig, routes: &[(&str, &str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    let html: &[(&str, &str, &str)] = &[("/", "text/html", "<!doctype html><body></body>")];
    for (path, mime, body) in html.iter().chain(routes) {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers = vec![
            ("content-type".into(), mime.to_string()),
            ("cross-origin-opener-policy".into(), "same-origin".into()),
            ("cross-origin-embedder-policy".into(), "require-corp".into()),
            ("cross-origin-resource-policy".into(), "cross-origin".into()),
        ];
        let url = if path.starts_with('/') { format!("{ORIGIN}{path}") } else { path.to_string() };
        mock.insert("GET", &Url::parse(&url).unwrap(), response);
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
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// How long until `quota` counts no live worker of `ORIGIN`.
fn until_released(quota: &OriginWorkerQuota) -> Duration {
    let start = Instant::now();
    while quota.active(ORIGIN) > 0 && start.elapsed() < Duration::from_secs(5) { std::thread::sleep(Duration::from_millis(1)); }
    start.elapsed()
}

const BLOB_URL: &str = "const blobUrl = s => URL.createObjectURL(new Blob([s], { type: 'text/javascript' }));";

#[test]
fn worker_blob_url_roundtrip_and_arraybuffer_transfer() {
    let mut page = page(RuntimeConfig::default(), &[]);
    let sent = eval(&mut page, &format!(r#"{BLOB_URL}
        window.log = [];
        const src = `onmessage = e => {{
            const u8 = new Uint8Array(e.data.buf);
            for (let i = 0; i < u8.length; i++) u8[i] *= 2;
            const scope = [self instanceof DedicatedWorkerGlobalScope, self instanceof WorkerGlobalScope, self === globalThis,
                typeof importScripts, typeof window, typeof document, location.protocol, self.name].join();
            postMessage({{ buf: e.data.buf, tag: e.data.tag + '!', scope }}, [e.data.buf]);
        }};`;
        window.w = new Worker(blobUrl(src), {{ name: 'doubler' }});
        w.onmessage = e => log.push([new Uint8Array(e.data.buf).join(':'), e.data.buf.byteLength, e.data.tag, e.data.scope].join('|'));
        const buf = new Uint8Array([1, 2, 3, 250]).buffer;
        w.postMessage({{ buf, tag: 'x' }}, [buf]);
        [buf.byteLength, w instanceof Worker, w instanceof EventTarget, typeof w.terminate].join()
    "#));
    assert_eq!(sent, "0,true,true,function", "the sender's transferred buffer is detached at once");
    wait_for(&mut page, "log.join(';')", "2:4:6:244|4|x!|true,true,true,function,undefined,undefined,blob:,doubler");
    assert_eq!(eval(&mut page, "w.terminate(); w.postMessage('after'); typeof w.onmessage"), "function",
        "posting to a terminated worker is a no-op");
}

#[test]
fn transferred_offscreen_canvas_presents_worker_pixels_on_the_document() {
    let (wake, ready) = std::sync::mpsc::sync_channel(1);
    let config = RuntimeConfig { wake: Some(std::sync::Arc::new(move || { let _ = wake.try_send(()); })),
        ..Default::default() };
    let mut page = page(config, &[("/draw.js", "text/javascript", "
        onmessage = e => {
            const ctx = e.data.getContext('2d');
            ctx.fillStyle = '#112233';
            ctx.fillRect(1, 0, 1, 1);
        };")]);
    let start = page.handle_command(PageCommand::EvalJs { id: 1, source: "
        const c = document.body.appendChild(document.createElement('canvas'));
        c.width = 2; c.height = 1;
        const control = c.transferControlToOffscreen();
        window.painter = new Worker('/draw.js');
        painter.postMessage(control, [control]);
        control.width".into() }, &mut FixedTextMeasurer);
    assert!(start.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) if value == "0")));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = start;
    loop {
        for event in events {
            if let RuntimeEvent::Resource(ResourceOp::PutCanvasRgba { width, height, rgba, .. }) = event {
                assert_eq!((width, height), (2, 1));
                assert_eq!(rgba, [0, 0, 0, 0, 17, 34, 51, 255]);
                return;
            }
        }
        ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("worker frame wake");
        events = page.poll(&mut FixedTextMeasurer);
    }
}

#[test]
fn worker_animation_frames_bitmap_transfer_and_frame_relative_url() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/sub/frame.html", "text/html", "<script>new Worker('w.js').onmessage = e => parent.postMessage(e.data, '*');</script>"),
        ("/sub/w.js", "text/javascript", "postMessage('beside the frame');"),
    ]);
    eval(&mut page, &format!(r#"{BLOB_URL}
        window.got = ''; window.near = '';
        window.w = new Worker(blobUrl(`onmessage = e => requestAnimationFrame(() => postMessage(e.data, [e.data]));`));
        w.onmessage = e => {{
            const g = document.createElement('canvas').getContext('2d');
            g.drawImage(e.data, 0, 0);
            got = [e.data.width, g.getImageData(0, 0, 1, 1).data.join(), sent.width].join('|');
        }};
        createImageBitmap(new ImageData(new Uint8ClampedArray([7, 11, 13, 255]), 1, 1)).then(b => {{ window.sent = b; w.postMessage(b, [b]); }});
        window.addEventListener('message', e => near = e.data);
        document.body.appendChild(Object.assign(document.createElement('iframe'), {{ src: '/sub/frame.html' }}));
    "#));
    wait_for(&mut page, "got", "1|7,11,13,255|0");
    wait_for(&mut page, "near", "beside the frame");
}

#[test]
fn worker_module_type_and_import_scripts() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/mod.js", "text/javascript", "import { twice } from './lib.js';\n\
            let err = 'none';\n\
            try { importScripts('/a.js'); } catch (e) { err = e.name; }\n\
            onmessage = e => postMessage(twice(e.data) + ':' + err + ':' + (typeof self.order));"),
        ("/lib.js", "text/javascript", "export const twice = x => x * 2;"),
        ("/classic.js", "text/javascript", "importScripts('/a.js', 'b.js', 'https://cdn.example/c.js'); postMessage(self.order.join('>'));"),
        ("https://cdn.example/c.js", "text/javascript", "self.order.push('c');"),
        ("/a.js", "text/javascript", "self.order = ['a'];"),
        ("/b.js", "application/javascript", "self.order.push('b');"),
        ("/bad.js", "text/html", "<!doctype html>"),
    ]);
    eval(&mut page, r#"
        window.out = [];
        const m = new Worker('/mod.js', { type: 'module' });
        m.onmessage = e => out.push('module:' + e.data);
        m.postMessage(21); // queued until the module graph has run
        const c = new Worker('/classic.js');
        c.onmessage = e => out.push('classic:' + e.data);
        const bad = new Worker('/bad.js');
        bad.onerror = e => { out.push('bad:' + e.type); e.preventDefault(); };
    "#);
    wait_for(&mut page, "out.slice().sort().join(' ')", "bad:error classic:a>b>c module:42:TypeError:undefined");
}

#[test]
fn worker_fetch_sync_xhr_timers_and_crypto() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/data.json", "application/json", r#"{"v": 7}"#),
        ("/sync.txt", "text/plain", "sync-body"),
        ("/w.js", "text/javascript", r#"(async () => {
            const j = await (await fetch('/data.json')).json();
            const x = new XMLHttpRequest();
            x.open('GET', '/sync.txt', false);
            x.send();
            const t0 = performance.now();
            await new Promise(r => setTimeout(r, 5));
            const waited = performance.now() - t0 >= 4;
            const bytes = crypto.getRandomValues(new Uint8Array(16));
            const uuid = crypto.randomUUID();
            postMessage([j.v, x.status, x.responseText, waited, bytes.length, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(uuid),
                typeof Headers, typeof AbortController, typeof TextEncoder, typeof WebSocket, typeof FileReaderSync, typeof MessageChannel, typeof BroadcastChannel].join());
        })().catch(e => postMessage('ERR ' + e));"#),
    ]);
    eval(&mut page, "window.res = ''; new Worker('/w.js').onmessage = e => res = e.data;");
    wait_for(&mut page, "res", "7,200,sync-body,true,16,true,function,function,function,function,function,function,function");
}

#[test]
fn worker_cross_origin_blocked_and_quota_enforced() {
    let quota = OriginWorkerQuota::new(4);
    let config = RuntimeConfig { worker_quota: Some(quota.clone()), max_workers_per_document: 3, ..Default::default() };
    let routes = [("/idle.js", "text/javascript", "onmessage = () => {};")];
    let mut a = page(config.clone(), &routes);
    let errors = eval(&mut a, r#"
        window.err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        [err(() => new Worker('https://other.example/w.js')), err(() => new Worker('ftp://app.example/w.js')),
         err(() => new Worker('/idle.js', { type: 'bogus' })), err(() => new Worker('http://[bad'))].join()
    "#);
    assert_eq!(errors, "SecurityError,SecurityError,TypeError,SyntaxError");
    eval(&mut a, r#"
        window.res = [];
        window.dw = new Worker("data:text/javascript,postMessage(self.origin + '|' + location.protocol)");
        dw.onmessage = e => res.push(e.data);
        res.push(err(() => dw.postMessage(new SharedArrayBuffer(4))));
    "#);
    wait_for(&mut a, "res.join()", "DataCloneError,null|data:");
    assert_eq!(eval(&mut a, "window.ws = [new Worker('/idle.js'), new Worker('/idle.js')]; err(() => new Worker('/idle.js'))"),
        "QuotaExceededError", "three workers per document");
    let mut b = page(config, &routes);
    assert_eq!(eval(&mut b, "window.w = new Worker('/idle.js'); try { new Worker('/idle.js'); 'ok' } catch (e) { e.name }"),
        "QuotaExceededError", "four workers per origin across the profile's tabs");
    assert_eq!(quota.active(ORIGIN), 4);
    eval(&mut a, "ws[0].terminate()");
    let start = Instant::now();
    while quota.active(ORIGIN) > 3 { assert!(start.elapsed() < Duration::from_secs(2)); std::thread::sleep(Duration::from_millis(1)); }
    assert_eq!(eval(&mut b, "typeof new Worker('/idle.js')"), "object", "a terminated worker gives its place back");
}

#[test]
fn worker_terminate_interrupts_infinite_loop_and_atomics_wait() {
    let quota = OriginWorkerQuota::new(32);
    let mut page = page(RuntimeConfig { worker_quota: Some(quota.clone()), ..Default::default() }, &[]);
    eval(&mut page, &format!(r#"{BLOB_URL}
        window.got = [];
        window.spin = blobUrl(`postMessage('spinning'); while (true) {{}}`);
        window.w1 = new Worker(spin);
        w1.onmessage = e => got.push(e.data);
        window.w2 = new Worker(blobUrl(`onmessage = e => {{
            const ia = new Int32Array(e.data);
            Atomics.store(ia, 1, 7);
            postMessage('waiting');
            Atomics.wait(ia, 0, 0);
            postMessage('woke');
        }};`));
        w2.onmessage = e => got.push(e.data);
        window.sab = new SharedArrayBuffer(8);
        w2.postMessage(sab);
    "#));
    wait_for(&mut page, "got.slice().sort().join()", "spinning,waiting");
    assert_eq!(eval(&mut page, "new Int32Array(sab)[1]"), "7", "the worker writes the page's shared memory");
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(quota.active(ORIGIN), 2, "both workers are still running");
    eval(&mut page, "w1.terminate(); w2.terminate();");
    let took = until_released(&quota);
    assert!(took < Duration::from_millis(200), "terminate took {took:?}");
    page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "got.length"), "2", "nothing arrives from a terminated worker");

    eval(&mut page, "window.got = []; window.w3 = new Worker(spin); w3.onmessage = e => got.push(e.data);");
    wait_for(&mut page, "got.join()", "spinning");
    page.handle_command(PageCommand::LoadHtml { base_url: format!("{ORIGIN}/next"), html: "<p>next".into() }, &mut FixedTextMeasurer);
    let took = until_released(&quota);
    assert!(took < Duration::from_millis(200), "navigation teardown took {took:?}");
}

#[test]
fn worker_shared_array_buffer_requires_cross_origin_isolation() {
    // 1. Without COOP + COEP, SharedArrayBuffer is unavailable in Window, Worker, and nested Worker.
    let mut mock = MockTransport::default();
    for (path, mime, body) in [
        ("/", "text/html", "<!doctype html><body></body>"),
        ("/outer.js", "text/javascript", r#"
            const inner = new Worker('/inner.js');
            inner.onmessage = e => postMessage([self.crossOriginIsolated, typeof SharedArrayBuffer, e.data].join('|'));
        "#),
        ("/inner.js", "text/javascript", "postMessage([self.crossOriginIsolated, typeof SharedArrayBuffer].join(','));"),
    ] {
        let mut res = RawHttpResponse::new(200, body.as_bytes().to_vec());
        res.headers = vec![("content-type".into(), mime.to_string())];
        mock.insert("GET", &Url::parse(&format!("{ORIGIN}{path}")).unwrap(), res);
    }
    let mut non_iso = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    non_iso.handle_command(PageCommand::Navigate { url: format!("{ORIGIN}/") }, &mut FixedTextMeasurer);
    non_iso.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert_eq!(eval(&mut non_iso, "[self.crossOriginIsolated, typeof SharedArrayBuffer].join(',')"), "false,undefined");
    eval(&mut non_iso, "window.res = ''; new Worker('/outer.js').onmessage = e => res = e.data;");
    wait_for(&mut non_iso, "res", "false|undefined|false,undefined");

    // 2. With COOP + COEP, SharedArrayBuffer is exposed in Window, Worker, and nested Worker,
    // and shared memory, growable with its maxByteLength, traverses postMessage across both hops.
    let mut iso = page(RuntimeConfig::default(), &[
        ("/outer.js", "text/javascript", r#"
            onmessage = e => {
                const inner = new Worker('/inner.js');
                inner.onmessage = r => postMessage([self.crossOriginIsolated, typeof SharedArrayBuffer, r.data].join('|'));
                inner.postMessage(e.data);
            };
        "#),
        ("/inner.js", "text/javascript", r#"
            onmessage = e => {
                const ia = new Int32Array(e.data);
                Atomics.store(ia, 0, 99);
                e.data.grow(8);
                postMessage([self.crossOriginIsolated, typeof SharedArrayBuffer, e.data.growable, e.data.maxByteLength].join(','));
            };
        "#),
    ]);
    assert_eq!(eval(&mut iso, "[self.crossOriginIsolated, typeof SharedArrayBuffer].join(',')"), "true,function");
    eval(&mut iso, "window.sab = new SharedArrayBuffer(4, { maxByteLength: 16 }); window.res = ''; const w = new Worker('/outer.js'); w.onmessage = e => res = e.data; w.postMessage(sab);");
    wait_for(&mut iso, "res", "true|function|true,function,true,16");
    assert_eq!(eval(&mut iso, "[new Int32Array(sab)[0], sab.byteLength].join()"), "99,8");
    assert_eq!(eval(&mut iso, "(c => [c.growable, c.maxByteLength, c.byteLength].join())(structuredClone(sab))"), "true,16,8");
}

