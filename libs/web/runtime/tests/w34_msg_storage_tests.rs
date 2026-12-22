#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, PortEnvelope, PortHub, PortId, RuntimeConfig, RuntimeEvent, WirePayload, WireValue};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn message(n: i32, ports: Vec<PortId>) -> PortEnvelope {
    PortEnvelope::new(WirePayload { root: WireValue::Int(n), nodes: vec![], ports, stream_ports: 0 }, String::new())
}

#[test]
fn concurrent_producers_keep_fifo_past_the_old_queue_limit() {
    let hub = PortHub::new();
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    let (a, b) = hub.create_entangled_pair(None, Some(Arc::new(move || { count.fetch_add(1, Ordering::Relaxed); })));
    std::thread::scope(|scope| {
        for producer in 0..4 {
            let hub = hub.clone();
            scope.spawn(move || {
                for n in 0..1200 { assert!(hub.post(a, message(n * 4 + producer, vec![]))); }
            });
        }
    });
    assert_eq!(wakes.load(Ordering::Relaxed), 0);
    hub.set_enabled(b, true);
    assert_eq!(wakes.load(Ordering::Relaxed), 1);
    let mut next = [0; 4];
    while let Some(item) = hub.pop_ready(b) {
        let WireValue::Int(value) = item.payload.root else { panic!("unexpected payload") };
        let index = value as usize % 4;
        assert_eq!(value / 4, next[index]);
        next[index] += 1;
    }
    assert_eq!(next, [1200; 4]);
    assert!(!hub.has_ready(b));
}

#[test]
fn undelivered_transfers_close_on_rejection_and_discard() {
    let hub = PortHub::new();
    let (a, b) = hub.create_entangled_pair(None, None);
    let (c, d) = hub.create_entangled_pair(None, None);
    let (e, f) = hub.create_entangled_pair(None, None);
    assert!(hub.post(c, message(1, vec![e])));
    assert!(hub.post(a, message(2, vec![d])));
    assert!(hub.is_entangled(f));
    hub.close(b);
    assert!(!hub.is_entangled(f));
    assert!(!hub.is_entangled(c));
    let (g, h) = hub.create_entangled_pair(None, None);
    assert!(!hub.post(a, message(3, vec![g])));
    assert!(!hub.is_entangled(h));
    let (i, j) = hub.create_entangled_pair(None, None);
    assert!(!hub.post(i, message(4, vec![j])));
    assert!(!hub.is_entangled(i));
    // Sending b into d and then d into b must not create an Arc cycle.
    let (a, b) = hub.create_entangled_pair(None, None);
    let (c, d) = hub.create_entangled_pair(None, None);
    assert!(hub.post(c, message(5, vec![b])));
    assert!(!hub.post(a, message(6, vec![d])));
    assert!(!hub.is_entangled(a));
    assert!(!hub.is_entangled(c));
}

#[test]
fn closing_deeply_nested_transfers_releases_every_inbox() {
    let hub = PortHub::new();
    let (other, mut receiver) = hub.create_entangled_pair(None, None);
    for _ in 0..2048 {
        let (sender, next) = hub.create_entangled_pair(None, None);
        assert!(hub.post(sender, message(0, vec![receiver])));
        hub.close(sender);
        receiver = next;
    }
    assert!(hub.is_entangled(other));
    hub.close(receiver);
    assert!(!hub.is_entangled(other));
}

fn page(service_worker: &str) -> PageSession {
    let mut mock = MockTransport::default();
    for (url, mime, body) in [
        ("https://messages.example/", "text/html", "<!doctype html><body>"),
        ("https://messages.example/sw.js", "text/javascript", service_worker),
    ] {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers = vec![
            ("content-type".into(), mime.into()),
            ("cross-origin-opener-policy".into(), "same-origin".into()),
            ("cross-origin-embedder-policy".into(), "require-corp".into()),
        ];
        mock.insert("GET", &Url::parse(url).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(320., 240.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: "https://messages.example/".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(3));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}");
            Some(value)
        }
        _ => None,
    }).expect("EvalResult")
}

fn storage_page(url: &str, config: RuntimeConfig) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(320., 240.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: "<!doctype html><body>".into() }, &mut FixedTextMeasurer);
    page
}

#[test]
fn storage_checks_the_receiver_and_arity_before_domstring_conversion() {
    let mut page = storage_page("https://storage.test/", RuntimeConfig::default());
    assert_eq!(eval(&mut page, r#"
        function check(s) {
            let conversions = 0;
            const arg = {toString() { conversions++; return "state" }};
            for (const invalid of [() => s.key(), () => s.getItem(), () => s.removeItem(),
                    () => s.setItem(), () => s.setItem(arg), () => s.setItem.call({}, arg, arg)]) {
                try { invalid(); return "accepted" } catch (e) { if (!(e instanceof TypeError)) throw e }
            }
            if (conversions || s.length) return "coerced";
            if (s.getItem("state") !== null || s.state !== undefined || "state" in s) return "absent";
            s.setItem(undefined, undefined);
            if (s.key(0) !== "undefined" || s.getItem("undefined") !== "undefined") return "explicit";
            s.clear();
            s.setItem(arg, null);
            s[9] = false;
            s.length = "count";
            s.getItem = "get";
            s.toString = "str";
            const keys = [];
            for (const k in s) if (Object.hasOwn(s, k)) keys.push(k);
            if (Object.keys(s).sort().join() !== "9,state" || keys.sort().join() !== "9,state") return "keys";
            if (s.length !== 5 || s.getItem("getItem") !== "get" || s.getItem("length") !== "count"
                || s.getItem("toString") !== "str" || typeof s.toString !== "function") return "shadowed";
            if (s.state !== "null" || s[9] !== "false" || !("state" in s) || conversions !== 1) return "value";
            delete s.state;
            return s.key(s.length) === null && s.getItem("state") === null && !("state" in s);
        }
        [check(localStorage), check(sessionStorage)].join()
    "#), "true,true");
}

#[test]
fn storage_events_follow_the_receiving_area_including_named_deletes() {
    let mut page = storage_page("https://storage.test/", RuntimeConfig::default());
    eval(&mut page, r#"
        const frame = document.body.appendChild(document.createElement("iframe"));
        const area = frame.contentWindow.localStorage;
        const seen = [];
        onstorage = e => seen.push([e.key, e.oldValue, e.newValue, e.url, e.storageArea === localStorage].join("|"));
        Storage.prototype.setItem.call(area, "k", "v");
        delete area.k;
        delete area.k;
    "#);
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "seen.join()"), "k||v|about:blank|true,k|v||about:blank|true");
    // A queued task belongs to the old document, even if its iframe element is reused.
    eval(&mut page, r#"
        seen.length = 0;
        localStorage.first = "old";
        frame.remove();
        document.body.appendChild(frame);
        frame.contentWindow.addEventListener("storage", e => seen.push(e.key));
        localStorage.second = "current";
    "#);
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "seen.join()"), "second");
}

#[test]
fn opaque_documents_cannot_obtain_storage() {
    let mut page = storage_page("data:text/html,opaque", RuntimeConfig::default());
    assert_eq!(eval(&mut page, r#"
        ["localStorage", "sessionStorage"].map(key => {
            try { return typeof window[key] } catch (e) { return e.name }
        }).join()
    "#), "SecurityError,SecurityError");
}

#[test]
fn local_storage_json_round_trips_verbatim_on_disk() {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let root = std::env::temp_dir().join(format!("storage-json-{}-{nonce}", std::process::id()));
    let open = || storage_page("https://storage.test/", RuntimeConfig {
        shared_storage: Some(Arc::new(makepad_web_runtime::OriginStorage::profile(&root))),
        ..Default::default()
    });
    let payload = r#"JSON.stringify({s:'\0\t\n"\\☕🚀\ud800', nested:[null, true]})"#;
    let mut page = open();
    assert_eq!(eval(&mut page, &format!("localStorage.state = {payload}; sessionStorage.temp = 1; true")), "true");
    drop(page);
    let mut page = open();
    assert_eq!(eval(&mut page, &format!(r#"
        const raw = localStorage.getItem('state');
        raw === {payload} && raw === localStorage.state && JSON.stringify(JSON.parse(raw)) === raw && sessionStorage.temp === undefined
    "#)), "true");
    drop(page);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn document_cookie_checks_its_receiver_and_applies_cookie_attributes() {
    let url = "https://cookies.test/path/page";
    let jar = Arc::new(makepad_web_runtime::SharedCookieJar::in_memory());
    assert!(jar.lock().unwrap().set_cookie(&Url::parse(url).unwrap(), "hidden=secret; Path=/; HttpOnly"));
    let mut page = storage_page(url, RuntimeConfig { shared_cookies: Some(jar.clone()), ..Default::default() });
    assert_eq!(eval(&mut page, r#"
        const desc = Object.getOwnPropertyDescriptor(Document.prototype, "cookie");
        let calls = 0;
        const invalid = [desc.get, desc.set].map(fn => {
            try { fn.call(document.body, {toString() { calls++; return "bad=1" }}); return "accepted" }
            catch (e) { return e.name }
        });
        const detached = document.implementation.createHTMLDocument();
        detached.cookie = "no=context";
        [invalid.join(), calls, detached.cookie, document.cookie].join("|")
    "#), "TypeError,TypeError|0||");
    assert_eq!(eval(&mut page, r#"
        document.cookie = "token=a=b==; dOmAiN=cookies.test; SeCuRe; PaTh=/path";
        document.cookie = "empty=; path=/";
        document.cookie = "hidden=leaked; path=/";
        document.cookie = "other=1; domain=other.test";
        document.cookie = "invalid=\0";
        document.cookie = "too=" + "a".repeat(4096);
        document.cookie = "different=1; path=/other";
        document.cookie
    "#), "token=a=b==; empty=");
    let mut http = storage_page("http://cookies.test/path/page", RuntimeConfig { shared_cookies: Some(jar), ..Default::default() });
    assert_eq!(eval(&mut http, "document.cookie = 'rejected=1; Secure'; document.cookie"), "empty=");
    assert_eq!(eval(&mut page, r#"
        document.cookie = "token=gone; path=/path; domain=cookies.test; mAx-AgE=0";
        document.cookie = "empty=; path=/; eXpIrEs=Thu, 01 Jan 1970 00:00:00 GMT";
        document.cookie
    "#), "");
}

#[test]
fn shared_indexed_db_keys_copy_the_selected_bytes_without_script_hooks() {
    let mut page = page("");
    assert_eq!(eval(&mut page, r#"
        const buffer = new SharedArrayBuffer(4096);
        const all = new Uint8Array(buffer);
        all[4] = 37; all[5] = 255; all[4095] = 9;
        const short = new Uint8Array([37, 255]);
        const copy = new Uint8Array(4096);
        copy.set(all);
        const part = new Uint16Array(buffer, 4, 1);
        const dv = new DataView(buffer, 4, 2);
        Uint8Array.prototype[Symbol.iterator] = () => { throw Error('iterator'); };
        window.Uint8Array = () => { throw Error('constructor'); };
        [indexedDB.cmp(part, short), indexedDB.cmp(dv, short), indexedDB.cmp(buffer, copy)].join()
    "#), "0,0,0");
}

#[test]
fn shared_buffers_preserve_views_and_aliases_on_port_and_window() {
    let mut page = page("");
    assert_eq!(eval(&mut page, r#"
        window.memory = new SharedArrayBuffer(12);
        const view = new Uint8Array(memory, 4, 3);
        const data = {memory, view, dv: new DataView(memory, 4, 3)};
        const receive = e => {
            const m = e.data;
            if (m.view.buffer === m.memory && m.dv.buffer === m.memory && m.memory instanceof SharedArrayBuffer)
                m.view[1] = m.dv.getUint8(1) + 1;
        };
        window.ch = new MessageChannel();
        ch.port1.onmessage = receive;
        window.onmessage = receive;
        ch.port2.postMessage(data);
        window.postMessage(data, '*');
        const ab = new ArrayBuffer(16);
        try { ch.port2.postMessage(memory, [ab, memory]); } catch (e) { window.err = e.name; }
        [err, ab.byteLength].join()
    "#), "DataCloneError,16");
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "new Uint8Array(memory)[5]"), "2");
}

#[test]
fn service_worker_client_transfers_a_live_port_with_queued_data() {
    let mut page = page(r#"
        self.addEventListener('install', () => self.skipWaiting());
        self.addEventListener('activate', e => e.waitUntil(clients.claim()));
        self.addEventListener('message', e => {
            const ch = new MessageChannel();
            ch.port1.postMessage('queued');
            ch.port1.onmessage = m => ch.port1.postMessage('echo:' + m.data);
            e.source.postMessage({port: ch.port2}, {transfer: [ch.port2]});
        });
    "#);
    eval(&mut page, r#"
        window.log = [];
        const sw = navigator.serviceWorker;
        sw.onmessage = e => {
            log.push(e.data.port === e.ports[0], e.ports.length, Object.isFrozen(e.ports));
            const p = e.ports[0];
            p.onmessage = m => log.push(m.data);
            p.postMessage('live');
        };
        sw.register('/sw.js').then(() => sw.ready).then(reg => reg.active.postMessage('start'))
            .catch(e => log.push(e.name));
        0
    "#);
    let deadline = Instant::now() + Duration::from_secs(3);
    while eval(&mut page, "log.length") != "5" {
        assert!(Instant::now() < deadline, "received {}", eval(&mut page, "log.join()"));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::yield_now();
    }
    assert_eq!(eval(&mut page, "log.join()"), "true,1,true,queued,echo:live");
}
