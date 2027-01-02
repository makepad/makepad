//! CacheStorage and service workers: the `caches` API with its matching options, registration
//! with its scope rules, the install/activate lifecycle, and fetch interception.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

const ORIGIN: &str = "https://app.example";

/// The mock transport, recording the path of every request it sees.
struct Recording {
    mock: MockTransport,
    paths: Arc<Mutex<Vec<String>>>,
    /// Requests of `/together` are answered once this many wait at once.
    together: Barrier,
}

const TOGETHER: usize = 8;

impl NetTransport for Recording {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.paths.lock().unwrap().push(req.url.path().to_string());
        if req.url.path() == "/together" { self.together.wait(); }
        self.mock.round_trip(req, limits)
    }
}

/// A page at `url` whose transport serves `routes` (path or URL, content type, extra headers,
/// body), and the paths the transport was asked for.
fn open_page(url: &str, routes: &[(&str, &str, &[(&str, &str)], &str)]) -> (PageSession, Arc<Mutex<Vec<String>>>) {
    let mut mock = MockTransport::default();
    let html: &[(&str, &str, &[(&str, &str)], &str)] = &[(url, "text/html", &[], "<!doctype html><body></body>")];
    for (path, mime, extra, body) in html.iter().chain(routes) {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers = vec![("content-type".into(), (*mime).into())];
        response.headers.extend(extra.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        let url = if path.starts_with('/') { format!("{ORIGIN}{path}") } else { path.to_string() };
        mock.insert("GET", &Url::parse(&url).unwrap(), response);
    }
    let paths = Arc::new(Mutex::new(Vec::new()));
    let transport = Recording { mock, paths: paths.clone(), together: Barrier::new(TOGETHER) };
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), transport);
    page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    (page, paths)
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

/// Turns the page's event loop until the script has set `done`, then reads `log`.
fn run_log(page: &mut PageSession, script: &str) -> Vec<String> {
    eval(page, &format!("window.log = []; window.done = false; (async () => {{ {script} }})()\
        .catch(e => log.push('error:' + e.name + ':' + e.message)).finally(() => {{ done = true; }}); 0"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while eval(page, "String(done)") != "true" {
        assert!(Instant::now() < deadline, "timed out; log so far: {}", eval(page, "log.join(' | ')"));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::sleep(Duration::from_millis(2));
    }
    eval(page, "log.join('\\n')").lines().map(str::to_owned).collect()
}

fn hits(paths: &Mutex<Vec<String>>, path: &str) -> usize { paths.lock().unwrap().iter().filter(|p| *p == path).count() }

#[test]
fn cache_storage_crud_vary_and_options() {
    let (mut page, _) = open_page(&format!("{ORIGIN}/"), &[]);
    let log = run_log(&mut page, r#"
        const text = async r => r ? await r.text() : 'none';
        const fail = async p => { try { await p; return 'ok'; } catch (e) { return e.name; } };
        const c = await caches.open('v1');
        await caches.open('v2');
        log.push('has:' + await caches.has('v1') + ',' + await caches.has('nope'));
        log.push('names:' + (await caches.keys()).join());
        await c.put('/a?x=1', new Response('one', { headers: { 'Content-Type': 'text/plain' } }));
        await c.put('/enc', new Response('gz', { headers: { Vary: 'Accept-Encoding' } }));
        await c.put(new Request('/v', { headers: { 'X-Variant': 'red' } }), new Response('red', { headers: { Vary: 'X-Variant' } }));
        log.push('exact:' + await text(await c.match('/a?x=1#frag')));
        log.push('search:' + await text(await c.match('/a')) + '/' + await text(await c.match('/a?y=2', { ignoreSearch: true })));
        log.push('vary-encoding:' + await text(await c.match('/enc')));
        const variant = v => new Request('/v', { headers: { 'X-Variant': v } });
        log.push('vary:' + await text(await c.match(variant('blue'))) + '/' + await text(await c.match(variant('red')))
            + '/' + await text(await c.match(variant('blue'), { ignoreVary: true })));
        log.push('storage:' + await text(await caches.match('/enc')) + '/' + await text(await caches.match('/enc', { cacheName: 'v2' })));
        const keys = (await c.keys()).map(r => new URL(r.url).pathname);
        log.push('all:' + (await c.matchAll()).length + ':' + keys.join());
        const hit = await c.match('/a?x=1');
        log.push('response:' + hit.status + ',' + hit.headers.get('content-type') + ',' + (hit instanceof Response));
        log.push('rejects:' + [
            await fail(c.put('/star', new Response('x', { headers: { Vary: '*' } }))),
            await fail(c.put('/part', new Response('x', { status: 206 }))),
            await fail(c.put(new Request('/post', { method: 'POST', body: 'b' }), new Response('x'))),
        ].join());
        const post = new Request('/a?x=1', { method: 'POST', body: 'z' });
        log.push('method:' + await text(await c.match(post)) + '/' + await text(await c.match(post, { ignoreMethod: true })));
        log.push('delete:' + await c.delete('/a', { ignoreSearch: true }) + ',' + await c.delete('/a') + ',' + (await c.keys()).length);
        log.push('drop:' + await caches.delete('v2') + ',' + await caches.delete('v2') + ',' + (await caches.keys()).join());
    "#);
    assert_eq!(log, [
        "has:true,false", "names:v1,v2", "exact:one", "search:none/one", "vary-encoding:gz", "vary:none/red/red",
        "storage:gz/none", "all:3:/a,/enc,/v", "response:200,text/plain,true", "rejects:TypeError,TypeError,TypeError",
        "method:none/one", "delete:true,false,2", "drop:true,false,v1",
    ], "CacheStorage and Cache operations");
    let (mut plain, _) = open_page("http://plain.example/", &[]);
    assert_eq!(eval(&mut plain, "[typeof caches, typeof navigator.serviceWorker, isSecureContext].join()"), "undefined,undefined,false",
        "an insecure origin has neither caches nor service workers");
}

#[test]
fn cache_put_collects_a_live_branch_before_replacing_an_entry() {
    let (mut page, _) = open_page(&format!("{ORIGIN}/"), &[
        ("/a", "text/plain", &[], "first"), ("/b", "text/plain", &[], "second"),
    ]);
    let log = run_log(&mut page, r#"
        const c = await caches.open('stream');
        await c.addAll(['/a', '/b']);
        const read = async name => (await c.match(name)).text();
        log.push(await read('/a'), await read('/b'));
        const partial = new Response('range', { status: 206 });
        try { await c.put('/a', partial); } catch (e) { log.push(e.name, await partial.text()); }
        let source;
        const response = new Response(new ReadableStream({ start(s) { source = s } }), {
            headers: { 'X-Stream': 'yes' }, status: 201
        });
        const branch = response.clone();
        const written = c.put('/a', branch);
        source.enqueue(Uint8Array.of(65));
        log.push(String(branch.bodyUsed), await read('/a'));
        source.enqueue(Uint8Array.of(66));
        source.close();
        await written;
        const hit = await c.match('/a');
        log.push(await response.text(), hit.status + ':' + hit.headers.get('X-Stream') + ':' + await hit.text());
        const failed = c.put('/b', new Response(new ReadableStream({ start(s) { source = s } })));
        source.enqueue(Uint8Array.of(67));
        source.error(new Error('interrupted'));
        try { await failed; } catch (e) { log.push(e.message); }
        log.push(await read('/b'));
    "#);
    assert_eq!(log, ["first", "second", "TypeError", "range", "true", "first", "AB", "201:yes:AB", "interrupted", "second"]);
}

const APP_SW: &str = r#"
    self.addEventListener('install', e => {
        e.waitUntil(caches.open('app-v1')
            .then(c => c.put('/app/data.json', new Response('{"from":"cache"}', { headers: { 'Content-Type': 'application/json' } })))
            .then(() => self.skipWaiting()));
    });
    self.addEventListener('activate', e => e.waitUntil(clients.claim()));
    self.addEventListener('fetch', e => {
        if (new URL(e.request.url).pathname === '/app/data.json') {
            e.respondWith(caches.match(e.request).then(r => r || Response.error()));
        }
    });
    self.addEventListener('message', e => {
        if (e.ports.length) e.ports[0].postMessage(e.data + ':' + e.ports.length);
        else e.source.postMessage('echo:' + e.data + ':' + (e instanceof ExtendableEvent));
    });
"#;

#[test]
fn service_worker_register_install_activate_and_fetch_intercept() {
    let (mut page, paths) = open_page(&format!("{ORIGIN}/app/index.html"), &[("/app/sw.js", "text/javascript", &[], APP_SW)]);
    let log = run_log(&mut page, r#"
        const sw = navigator.serviceWorker;
        const reg = await sw.register('sw.js');
        log.push('registered:' + reg.scope + ',' + (reg instanceof ServiceWorkerRegistration) + ',' + (reg.installing || reg.waiting || reg.active).scriptURL);
        const ready = await sw.ready;
        log.push('ready:' + (ready === reg) + ',' + (await sw.getRegistration() === reg) + ',' + (await sw.getRegistrations()).length);
        if (!sw.controller) await new Promise(r => sw.addEventListener('controllerchange', r, { once: true }));
        log.push('controller:' + sw.controller.scriptURL + ',' + (sw.controller === reg.active));
        const res = await fetch('/app/data.json');
        log.push('fetch:' + res.status + ',' + res.headers.get('content-type') + ',' + (await res.json()).from);
        const echo = new Promise(r => { sw.onmessage = e => r(e.data); });
        sw.controller.postMessage('hi');
        log.push('message:' + await echo);
        const {port1, port2} = new MessageChannel();
        const reply = new Promise(resolve => { port1.onmessage = e => resolve(e.data); });
        sw.controller.postMessage('port', [port2]);
        log.push(await reply);
        port1.close();
        if (reg.active.state !== 'activated') await new Promise(r => reg.active.addEventListener('statechange', r, { once: true }));
        log.push('state:' + reg.active.state);
        log.push('cached:' + await (await caches.match('/app/data.json')).text());
    "#);
    assert_eq!(log, [
        "registered:https://app.example/app/,true,https://app.example/app/sw.js",
        "ready:true,true,1",
        "controller:https://app.example/app/sw.js,true",
        "fetch:200,application/json,cache",
        "message:echo:hi:true",
        "port:1",
        "state:activated",
        "cached:{\"from\":\"cache\"}",
    ], "the service worker installs, activates, claims the page and answers its fetch");
    assert_eq!(hits(&paths, "/app/data.json"), 0, "the service worker answered from its cache, not the network");
    assert_eq!(hits(&paths, "/app/sw.js"), 1, "the script is fetched once");
}

#[test]
fn service_worker_members_check_their_receiver() {
    let (mut page, _) = open_page(&format!("{ORIGIN}/app/index.html"), &[("/app/sw.js", "text/javascript", &[], APP_SW)]);
    let log = run_log(&mut page, r#"
        const sw = navigator.serviceWorker, C = ServiceWorkerContainer.prototype, forged = Object.create(C);
        const settled = p => p.then(() => 'resolved', e => e.name + ':' + e.message);
        const thrown = f => { try { f(); return 'nothing'; } catch (e) { return e.name + ':' + e.message; } };
        const getter = (proto, name) => Object.getOwnPropertyDescriptor(proto, name).get;
        log.push(await settled(C.register.call(forged, 'sw.js')), await settled(C.getRegistration.call({})),
            await settled(C.getRegistrations.call(new EventTarget())), await settled(getter(C, 'ready').call(forged)));
        log.push(thrown(() => getter(C, 'controller').call(forged)), thrown(() => C.startMessages.call({})));
        const reg = await sw.register('sw.js');
        log.push(thrown(() => getter(ServiceWorkerRegistration.prototype, 'updateViaCache').call(sw)), reg.updateViaCache);
        const frame = document.body.appendChild(document.createElement('iframe')).contentWindow;
        log.push(await settled(C.getRegistrations.call(frame.navigator.serviceWorker)), String(C.startMessages.call(sw)));
    "#);
    let illegal = "TypeError:Illegal invocation";
    assert_eq!(log, [illegal, illegal, illegal, illegal, illegal, illegal, illegal, "imports", "resolved", "undefined"],
        "promise members reject and the others throw for a receiver that is no window's container");
}

const WIDE_SW: &str = r#"
    self.addEventListener('install', () => self.skipWaiting());
    self.addEventListener('activate', e => e.waitUntil(clients.claim()));
    self.addEventListener('fetch', e => { if (e.request.url.endsWith('/made')) e.respondWith(new Response('from-sw')); });
"#;

/// A worker that proxies every load asks for them all at once, and one load it never answers
/// holds up no other.
#[test]
fn service_worker_proxies_loads_at_once_beside_one_it_never_answers() {
    let loads: Vec<_> = (0..TOGETHER).map(|i| format!("/together?{i}")).collect();
    let mut routes: Vec<(&str, &str, &[(&str, &str)], &str)> = loads.iter().map(|path| (&**path, "text/plain", &[][..], "net")).collect();
    routes.extend([
        ("/sw.js", "text/javascript", &[][..], r#"
            self.addEventListener('install', () => self.skipWaiting());
            self.addEventListener('activate', e => e.waitUntil(clients.claim()));
            self.addEventListener('fetch', e => e.respondWith(e.request.url.endsWith('/never') ? new Promise(() => {}) : fetch(e.request)));
        "#),
        ("/never", "text/plain", &[][..], "net"),
    ]);
    let (mut page, paths) = open_page(&format!("{ORIGIN}/"), &routes);
    let log = run_log(&mut page, &format!(r#"
        const sw = navigator.serviceWorker;
        await sw.register('/sw.js');
        if (!sw.controller) await new Promise(r => sw.addEventListener('controllerchange', r, {{ once: true }}));
        fetch('/never').catch(() => 0);
        const all = await Promise.all(Array.from({{ length: {TOGETHER} }}, (_, i) => fetch('/together?' + i).then(r => r.text())));
        log.push(all.join());
    "#));
    assert_eq!(log, [vec!["net"; TOGETHER].join(",")]);
    assert_eq!((hits(&paths, "/together"), hits(&paths, "/never")), (TOGETHER, 0), "each load went through the worker once");
}

#[test]
fn service_worker_scope_security_and_fallthrough() {
    let (mut page, paths) = open_page(&format!("{ORIGIN}/index.html"), &[
        ("/sub/sw.js", "text/javascript", &[], WIDE_SW),
        ("/wide/sw.js", "text/javascript", &[("Service-Worker-Allowed", "/")], WIDE_SW),
        ("/text/sw.js", "text/plain", &[], WIDE_SW),
        ("/made", "text/plain", &[], "from-net"),
        ("/net.txt", "text/plain", &[], "network"),
    ]);
    let log = run_log(&mut page, r#"
        const sw = navigator.serviceWorker;
        const outcome = p => p.then(r => 'ok:' + r.scope, e => e.name);
        log.push('narrow:' + await outcome(sw.register('/sub/sw.js', { scope: '/' })));
        log.push('cross-origin:' + await outcome(sw.register('https://other.example/sw.js')));
        log.push('mime:' + await outcome(sw.register('/text/sw.js', { scope: '/text/' })));
        log.push('none:' + (await sw.getRegistrations()).length);
        const reg = await sw.register('/wide/sw.js', { scope: '/' });
        log.push('wide:' + reg.scope);
        await sw.ready;
        if (!sw.controller) await new Promise(r => sw.addEventListener('controllerchange', r, { once: true }));
        log.push('intercepted:' + await (await fetch('/made')).text());
        log.push('fallthrough:' + await (await fetch('/net.txt')).text());
        log.push('unregister:' + await reg.unregister() + ',' + (await sw.getRegistrations()).length);
        log.push('after:' + await (await fetch('/made')).text());
    "#);
    assert_eq!(log, [
        "narrow:SecurityError", "cross-origin:SecurityError", "mime:SecurityError", "none:0",
        "wide:https://app.example/", "intercepted:from-sw", "fallthrough:network", "unregister:true,0", "after:from-net",
    ], "scope rules, network fallthrough and unregistration");
    assert_eq!(hits(&paths, "/made"), 1, "only the request after unregister() reached the network");
    assert_eq!(hits(&paths, "/net.txt"), 1, "a fetch the worker does not answer goes to the network");
}
