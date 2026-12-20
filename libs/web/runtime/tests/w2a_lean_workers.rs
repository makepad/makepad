#![forbid(unsafe_code)]
//! Real worker agents and MessagePorts with a closed set of script responses.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{OriginWorkerQuota, PageSession, RuntimeConfig, RuntimeEvent, ServiceWorkerRegistry};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://workers.example";
const SHARED: &str = r#"
    const ports = [];
    onconnect = e => {
        if (typeof document !== 'undefined' || typeof Node !== 'undefined' || !(self instanceof SharedWorkerGlobalScope)) return;
        const port = e.ports[0];
        if (e.source !== port || !Object.isFrozen(e.ports)) return;
        ports.push(port);
        port.onmessage = m => ports.forEach(p => { if (p !== port) p.postMessage(m.data); });
        port.postMessage(name + ':' + ports.length);
    };
"#;
const SERVICE: &str = r#"
    let installed = false;
    self.addEventListener('install', e => e.waitUntil(new Promise(resolve => {
        setTimeout(() => { installed = true; resolve(); }, 1);
    })));
    self.addEventListener('activate', e => e.waitUntil(clients.claim()));
    self.addEventListener('fetch', e => {
        if (!installed || typeof document !== 'undefined' || !(self instanceof ServiceWorkerGlobalScope)
            || !e.request.url.endsWith('/synthetic')) return;
        e.waitUntil(clients.matchAll().then(list => {
            for (const client of list) {
                client.postMessage((client.id === e.clientId ? 'sender' : 'peer') + ':' + list.length);
            }
        }));
        e.respondWith(new Response(new ReadableStream({
            start(controller) {
                controller.enqueue(new TextEncoder().encode('inter'));
                setTimeout(() => {
                    controller.enqueue(new TextEncoder().encode('cepted'));
                    controller.close();
                }, 0);
            }
        })));
    });
"#;

fn tab(config: RuntimeConfig, path: &str) -> PageSession {
    let mut transport = MockTransport::default();
    for (script, source) in [
        ("compute.js", "onmessage=e=>postMessage(typeof document === 'undefined' && self instanceof DedicatedWorkerGlobalScope ? e.data**2 : -1)"),
        ("shared.js", SHARED),
        ("sw.js", SERVICE),
    ] {
        let mut response = RawHttpResponse::new(200, source.as_bytes().to_vec());
        response.headers = vec![("content-type".into(), "text/javascript".into())];
        transport.insert("GET", &Url::parse(&format!("{ORIGIN}/{script}")).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(320., 200.), config, transport);
    page.handle_command(PageCommand::LoadHtml { base_url: format!("{ORIGIN}/{path}"), html: "<body>".into() }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => { assert!(ok, "{value}"); Some(value) }
            _ => None,
        }).unwrap()
}

fn wait(page: &mut PageSession, wake: &mpsc::Receiver<()>, expression: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        page.poll(&mut FixedTextMeasurer);
        let got = eval(page, expression);
        if got == expected { return; }
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "{expression}: {got} != {expected}");
        let _ = wake.recv_timeout(page.next_wakeup().map_or(left, |d| d.min(left)));
    }
}

#[test]
fn w2a_lean_workers_shared_worker_and_sw() {
    let quota = OriginWorkerQuota::new(16);
    let (wake, ready) = mpsc::channel();
    let config = RuntimeConfig {
        worker_quota: Some(quota.clone()), wake: Some(Arc::new(move || { let _ = wake.send(()); })),
        ..Default::default()
    };
    let mut first = tab(config.clone(), "a");
    let mut second = tab(config.clone(), "b");
    let connect = r#"
        window.heard = [];
        window.shared = new SharedWorker('/shared.js', 'relay');
        shared.port.onmessage = m => heard.push(m.data);
        shared.port instanceof MessagePort
    "#;
    assert_eq!(eval(&mut first, connect), "true");
    wait(&mut first, &ready, "heard.join()", "relay:1");
    assert_eq!(eval(&mut second, connect), "true");
    wait(&mut second, &ready, "heard.join()", "relay:2");
    eval(&mut first, r#"
        shared.port.postMessage("from-a");
        window.replies = [];
        window.workers = Array.from({length:10}, (_, i) => {
            const worker = new Worker('/compute.js');
            worker.onmessage = e => replies.push(e.data);
            worker.postMessage(i+1);
            return worker;
        });
    "#);
    wait(&mut second, &ready, "heard.join()", "relay:2,from-a");
    eval(&mut second, "shared.port.postMessage('from-b')");
    wait(&mut first, &ready, "heard.join()", "relay:1,from-b");
    wait(&mut first, &ready, "replies.sort((a,b)=>a-b).join()", "1,4,9,16,25,36,49,64,81,100");
    assert_eq!(quota.active(ORIGIN), 11);
    for tab in [&mut first, &mut second] {
        eval(tab, "window.notes = []; navigator.serviceWorker.onmessage = e => notes.push(e.data)");
    }
    eval(&mut first, r#"
        window.reply = 'pending';
        (async () => {
            const sw = navigator.serviceWorker;
            const [reg, duplicate] = await Promise.all([sw.register('/sw.js'), sw.register('/sw.js')]);
            if (reg !== duplicate || reg.installing) throw new Error('registration jobs ran out of order');
            await sw.ready;
            if (!sw.controller) await new Promise(resolve => sw.addEventListener('controllerchange', resolve, {once:true}));
            reply = await (await fetch('https://cdn.example/synthetic')).text();
            window.registration = reg;
        })().catch(e => reply = e.message);
    "#);
    wait(&mut first, &ready, "reply", "intercepted");
    wait(&mut first, &ready, "notes.join()", "sender:2");
    wait(&mut second, &ready, "notes.join()", "peer:2");
    eval(&mut first, "registration.unregister().then(result => reply = result)");
    wait(&mut first, &ready, "reply", "true");
    eval(&mut first, "shared.port.close(); workers.forEach(w=>w.terminate())");
    assert_eq!(eval(&mut first, connect), "true");
    wait(&mut first, &ready, "heard.join()", "relay:3");
    eval(&mut first, "shared.port.close()");
    let mut other = tab(RuntimeConfig { profile_id: RuntimeConfig::default().profile_id, ..config }, "private");
    assert_eq!(eval(&mut other, connect), "true");
    wait(&mut other, &ready, "heard.join()", "relay:1");
    eval(&mut second, "shared.port.close()");
    eval(&mut other, "shared.port.close()");
    assert_eq!(eval(&mut first, connect), "true");
    wait(&mut first, &ready, "heard.join()", "relay:1");
    eval(&mut first, "shared.port.close()");
}

#[test]
fn w2a_cold_controller_handles_cross_origin_subresource() {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("makepad-sw-cold-{}-{nonce}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("sw_registrations.json"), br#"[{
        "scope":"https://workers.example/",
        "script":"https://workers.example/cold.js",
        "source":"onfetch = e => e.respondWith(new Response(e.clientId ? 'subresource' : '<title>navigation</title>', {headers:{'content-type':'text/html'}}))"
    }]"#).unwrap();
    let (wake, ready) = mpsc::channel();
    let cold = || RuntimeConfig {
        shared_sw_registry: Arc::new(ServiceWorkerRegistry::profile(dir.clone())),
        wake: Some(Arc::new({ let wake = wake.clone(); move || { let _ = wake.send(()); } })),
        ..Default::default()
    };
    let mut tab = tab(cold(), "controlled");
    let mut navigation = PageSession::with_transport(Size::default(), cold(), MockTransport::default());
    fs::remove_dir_all(&dir).unwrap();
    eval(&mut tab, r#"
        window.body = '';
        fetch('https://cdn.example/resource').then(r => r.text()).then(t => body = t);
    "#);
    wait(&mut tab, &ready, "body", "subresource");
    navigation.handle_command(PageCommand::Navigate { url: format!("{ORIGIN}/start") }, &mut FixedTextMeasurer);
    wait(&mut navigation, &ready, "document.title", "navigation");
}
