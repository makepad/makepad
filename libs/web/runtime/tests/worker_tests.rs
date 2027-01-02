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
            ("content-type".into(), (*mime).into()),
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
        ("/sub/frame.html", "text/html", "<script>new Worker('w.js').onmessage = e =>
            parent.postMessage([e.data, e instanceof MessageEvent, Object.isFrozen(e.ports)].join(), '*');</script>"),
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
    wait_for(&mut page, "near", "beside the frame,true,true");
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
fn worker_module_redirect_referrers_and_response_policy() {
    use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest};
    struct Site;
    impl NetTransport for Site {
        fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            let referer = req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.as_str()).unwrap_or("");
            let mut response = match req.url.path() {
                "/popup" => {
                    let mut html = RawHttpResponse::new(200, "<script>new Worker('/ref.js', {type:'module'}).onmessage = e => opener.postMessage(e.data, '*')</script>");
                    html.headers.push(("Content-Type".into(), "text/html".into()));
                    html.headers.push(("Referrer-Policy".into(), "same-origin".into()));
                    return Ok(html);
                }
                "/ref.js" => RawHttpResponse::new(200, format!("postMessage('{referer}')")),
                "/start.js" => {
                    let mut redirect = RawHttpResponse::new(302, "");
                    redirect.headers.push(("Location".into(), "/lib/main.js".into()));
                    redirect
                }
                "/lib/main.js" => {
                    let mut main = RawHttpResponse::new(200, "import './dep.js';
                        import('./dynamic.js').then(() => postMessage('ran'), e =>
                            postMessage([location.pathname, self.dep, self.leaf, e.name].join()));");
                    main.headers.push(("Content-Security-Policy".into(), "script-src 'none'".into()));
                    main
                }
                "/lib/dep.js" => RawHttpResponse::new(200, format!("import './leaf.js'; self.dep = '{referer}';")),
                "/lib/leaf.js" => RawHttpResponse::new(200, format!("self.leaf = '{referer}';")),
                "/lib/dynamic.js" => RawHttpResponse::new(200, "export default 1;"),
                _ => RawHttpResponse::new(404, ""),
            };
            response.headers.push(("Content-Type".into(), "text/javascript".into()));
            Ok(response)
        }
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Site);
    page.handle_command(PageCommand::LoadHtml { base_url: format!("{ORIGIN}/"), html: "<!doctype html>".into() }, &mut FixedTextMeasurer);
    eval(&mut page, "window.result = ''; new Worker('/start.js', {type: 'module'}).onmessage = e => result = e.data;");
    wait_for(&mut page, "result", &format!("/lib/main.js,{ORIGIN}/lib/main.js,{ORIGIN}/lib/dep.js,TypeError"));
    page.set_hosted_popups(true);
    eval(&mut page, "onmessage = e => result = e.data; window.open('/popup#suffix');");
    wait_for(&mut page, "result", &format!("{ORIGIN}/popup"));
}

#[test]
fn worker_fetch_keepalive_survives_close_but_respects_abort() {
    use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest};
    struct Site(std::sync::mpsc::Sender<String>);
    impl NetTransport for Site {
        fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            self.0.send(req.url.path().to_string()).unwrap();
            Ok(RawHttpResponse::new(204, ""))
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Site(tx));
    page.handle_command(PageCommand::LoadHtml { base_url: format!("{ORIGIN}/"), html: "<!doctype html>".into() }, &mut FixedTextMeasurer);
    eval(&mut page, &format!(r#"{BLOB_URL}
        window.w = new Worker(blobUrl(`
            const ctrl = new AbortController();
            fetch('{ORIGIN}/aborted', {{keepalive: true, signal: ctrl.signal}}).catch(() => {{}});
            ctrl.abort();
            fetch('{ORIGIN}/report', {{keepalive: true}});
            close();
        `));
    "#));
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "/report");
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
fn worker_scripts_pin_blob_urls_and_keep_data_origins_opaque() {
    let mut page = page(RuntimeConfig::default(), &[]);
    eval(&mut page, r#"
        window.replies = [];
        for (const type of ["classic", "module"]) {
            const url = URL.createObjectURL(new Blob(["postMessage(self.name)"],
                {type: type === "classic" ? "text/plain" : "text/javascript"}));
            const worker = new Worker(url, {type, name: type});
            URL.revokeObjectURL(url);
            worker.onmessage = e => replies.push(e.data);
        }
        const shared = new SharedWorker("data:,onconnect = e => e.source.postMessage([origin,location.origin].join())");
        shared.port.onmessage = e => replies.push(e.data);
    "#);
    wait_for(&mut page, "replies.slice().sort().join('|')", "classic|module|null,null");
}

#[test]
fn sandboxed_srcdoc_loads_relative_script_and_its_blob_worker_graph() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/dir/start.js", "text/javascript", r#"
            const script = text => URL.createObjectURL(new Blob([text], {type:'text/javascript'}));
            const dep = script('postMessage("loaded")');
            const root = script('import ' + JSON.stringify(dep));
            const worker = new Worker(root, {type:'module'});
            URL.revokeObjectURL(root);
            worker.onmessage = e => parent.postMessage(e.data, '*');
        "#),
    ]);
    eval(&mut page, r#"
        window.reply = '';
        const frame = document.createElement('iframe');
        frame.setAttribute('sandbox', 'allow-scripts');
        frame.srcdoc = '<base href="/dir/"><script src="start.js"></script>';
        document.body.appendChild(frame);
        const child = frame.contentWindow;
        onmessage = e => { if (e.source === child) reply = e.origin + ':' + e.data; };
    "#);
    wait_for(&mut page, "reply", "null:loaded");
}

#[test]
fn blob_worker_inherits_trusted_types_and_reports_to_its_global() {
    let mut page = page(RuntimeConfig::default(), &[]);
    eval(&mut page, r#"
        document.head.insertAdjacentHTML('beforeend', `<meta http-equiv="Content-Security-Policy" content="require-trusted-types-for 'script'">`);
        window.result = '';
        const url = URL.createObjectURL(new Blob([`
            const log = [];
            self.addEventListener('securitypolicyviolation', e => postMessage(log.concat(e.effectiveDirective, e.target === self).join()));
            try { importScripts('denied.js') } catch (e) { log.push(e.name) }
            trustedTypes.createPolicy('default', {
                createScriptURL(s, _, sink) { log.push(sink); return 'data:text/javascript,self.loaded=1'; },
                createScript(s, _, sink) { log.push(sink); return s; }
            });
            importScripts('url');
            clearTimeout(setTimeout('void 0')); clearInterval(setInterval('void 0'));
            log.push(self.loaded);
        `], {type: 'text/javascript'}));
        const policy = trustedTypes.createPolicy('launch', {createScriptURL: s => s});
        new Worker(policy.createScriptURL(url)).onmessage = e => result = e.data;
    "#);
    wait_for(&mut page, "result", "TypeError,WorkerGlobalScope importScripts,WorkerGlobalScope setTimeout,WorkerGlobalScope setInterval,1,require-trusted-types-for,true");
}

#[test]
fn worker_load_failures_are_distinct_from_runtime_errors() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/parse.js", "text/javascript", "const = ;"),
        ("/module.js", "text/javascript", "import './parse.js';"),
        ("/runtime.js", "text/javascript", "onerror = () => { throw new Error('again') };\nthrow new Error('first');"),
    ]);
    eval(&mut page, r#"
        window.reports = [];
        for (const w of [new Worker("/parse.js"), new SharedWorker("/module.js", {type: "module"})]) {
            w.onerror = e => reports.push([e.constructor.name, e.type, e.target === w].join());
        }
        window.onerror = (msg, file, line) => { reports.push("window:" + line); return true };
        new Worker("/runtime.js").onerror = e => {
            reports.push([e.constructor.name, new URL(e.filename).pathname, e.lineno, e.error === null].join());
            if (e.message.includes("again")) e.preventDefault();
        };
    "#);
    wait_for(&mut page, "reports.slice().sort().join('|')",
        "ErrorEvent,/runtime.js,1,true|ErrorEvent,/runtime.js,2,true|Event,error,true|Event,error,true|window:2");
}

#[test]
fn import_scripts_preserves_local_errors_and_mutes_cross_origin_errors() {
    let mut page = page(RuntimeConfig::default(), &[
        ("/import.js", "text/javascript", r#"
            const result = [];
            for (const url of ["/bad.js", "https://cdn.example/bad.js"]) {
                try { importScripts(url) } catch (e) { result.push(e.name) }
            }
            const make = s => URL.createObjectURL(new Blob([s], {type:'text/javascript'}));
            const run = make("result.push('ran')");
            importScripts(make("URL.revokeObjectURL(" + JSON.stringify(run) + ")"), run);
            postMessage(result.join());
        "#),
        ("/bad.js", "text/javascript", "const = ;"),
        ("https://cdn.example/bad.js", "text/javascript", "throw new Error('hidden');"),
    ]);
    eval(&mut page, "window.result = ''; new Worker('/import.js').onmessage = e => result = e.data;");
    wait_for(&mut page, "result", "SyntaxError,NetworkError,ran");
}

#[test]
fn worker_cross_origin_blocked_and_quota_enforced() {
    let quota = OriginWorkerQuota::new(4);
    let config = RuntimeConfig { worker_quota: Some(quota.clone()), max_workers_per_document: 3, ..Default::default() };
    let routes = [("/idle.js", "text/javascript", "onmessage = () => {};")];
    let mut a = page(config.clone(), &routes);
    let errors = eval(&mut a, r#"
        window.err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        window.blocked = [];
        for (const url of ['https://other.example/w.js', 'ftp://app.example/w.js']) {
            const worker = new Worker(url);
            worker.onerror = e => blocked.push([e.type, e.constructor.name, e.isTrusted, e.target === worker].join());
        }
        [err(() => new Worker('/idle.js', { type: 'bogus' })), err(() => new Worker('http://[bad')), blocked.length].join()
    "#);
    assert_eq!(errors, "TypeError,SyntaxError,0");
    wait_for(&mut a, "blocked.join('|')", "error,Event,true,true|error,Event,true,true");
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
        res.headers = vec![("content-type".into(), mime.into())];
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


#[test]
fn worker_global_and_location_webidl_receivers() {
    let mut page = page(RuntimeConfig::default(), &[("/realm.js", "text/javascript", r#"
        const descriptor = Object.getOwnPropertyDescriptor(WorkerLocation.prototype, "href");
        const base = WorkerGlobalScope.prototype;
        const errors = [];
        for (const call of [() => descriptor.get.call({}), () => postMessage(),
            () => close.call({}), () => importScripts.call({})]) {
            try { call() } catch (e) { errors.push(e.name) }
        }
        self = 4;
        postMessage([self === globalThis, Object.hasOwn(base, "self"), Object.hasOwn(self, "onmessage"),
            typeof HTMLCanvasElement, typeof NodeList, typeof SharedWorker, typeof requestIdleCallback,
            clearTimeout.length, clearInterval.length, location.pathname,
            String(location) === location.href, Object.hasOwn(location, "href"), errors.join("/")].join());
    "#)]);
    assert_eq!(eval(&mut page, r#"
        const list = location.ancestorOrigins;
        const length = Object.getOwnPropertyDescriptor(DOMStringList.prototype, "length");
        let thrown;
        try { length.get.call({}) } catch (e) { thrown = e.name }
        [list.length, Object.hasOwn(list, "length"), length.enumerable, thrown].join()
    "#), "0,false,true,TypeError");
    assert_eq!(eval(&mut page, r#"
        window.result = "";
        const order = [];
        const worker = new Worker("/realm.js", {
            get name() { order.push("n"); return "realm" },
            get credentials() { order.push("c"); return "same-origin" },
            get type() { order.push("t"); return "classic" }
        });
        worker.onmessage = e => result = e.data;
        for (const call of [() => new Worker(), () => new SharedWorker(), () => worker.postMessage(),
            () => Worker.prototype.terminate.call(new EventTarget())]) {
            try { call() } catch (e) { order.push(e.name) }
        }
        [Worker.length, SharedWorker.length, ...order].join()
    "#), "1,1,c,n,t,TypeError,TypeError,TypeError,TypeError");
    wait_for(&mut page, "result", "true,true,true,undefined,undefined,undefined,undefined,0,0,/realm.js,true,false,TypeError/TypeError/TypeError/TypeError");
}

#[test]
fn shared_worker_option_mismatch_reports_an_async_connection_error() {
    let mut page = page(RuntimeConfig::default(), &[("/shared.js", "text/javascript", r#"
        onconnect = e => {
            const port = e.ports[0];
            port.onmessage = m => port.postMessage(m.data);
        };
    "#)]);
    eval(&mut page, r#"
        window.replies = [];
        const first = new SharedWorker("/shared.js");
        const other = new SharedWorker("/shared.js", {credentials: "omit"});
        other.onerror = e => {
            replies.push([e.constructor.name, e.type, e.target === other, e.isTrusted].join());
            first.port.postMessage("still connected");
        };
        first.port.onmessage = e => replies.push(e.data);
        other.port.onmessage = () => replies.push("unexpected connection");
        other.port.postMessage("test");
    "#);
    wait_for(&mut page, "replies.join('|')", "Event,error,true,true|still connected");
}
