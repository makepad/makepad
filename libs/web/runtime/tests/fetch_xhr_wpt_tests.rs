//! Script-visible `fetch()` and XMLHttpRequest behaviour exercised by the WPT `fetch/` and
//! `xhr/` suites, through the real bindings, event loop and worker over an in-memory server.
use makepad_web_net::{BodyWriter, CancelToken, IncomingBody, NetError, NetLimits, NetTransport,
    OutgoingBody, RawHttpRequest, RawHttpResponse, StreamHead, StreamRequest, StreamResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(4);

struct Server {
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}
impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.requests.lock().unwrap().push(req.clone());
        let mut res = RawHttpResponse::new(200, b"ok");
        let mut field = |k: &str, v: &str| res.headers.push((k.into(), v.into()));
        // The other origin allows everyone, so redirects through it stay readable.
        field("Access-Control-Allow-Origin", "*");
        match req.url.path() {
            "/away" => {
                field("Location", "https://other.test/back");
                res.status = 302;
            }
            "/back" => {
                field("Location", "https://page.test/data");
                res.status = 302;
            }
            "/replay" | "/refuse" => {
                let target = if req.url.path() == "/replay" { "https://other.test/data" } else { "https://other.test/denied" };
                field("Location", target);
                res.status = 307;
            }
            "/denied" => res.headers.clear(),
            "/cached" => field("Cache-Control", "max-age=3600"),
            "/changing.css" | "/fresh.css" => {
                let path = req.url.path();
                field("Content-Type", "text/css");
                field("Cache-Control", if path == "/fresh.css" { "max-age=3600" } else { "no-store" });
                let count = self.requests.lock().unwrap().iter().filter(|r| r.url.path() == path).count();
                res.body = format!("p {{ width: {}px }}", count * 10).into_bytes();
            }
            "/record" => {
                field("Content-Type", "application/json");
                res.body = br#"{"value":1}"#.to_vec();
            }
            "/cookie" => field("Set-Cookie", "seen=yes; Path=/"),
            "/worker.js" => {
                field("Content-Type", "text/javascript");
                res.body = b"var x = new XMLHttpRequest(); x.responseType = 'document';
                    postMessage([x.responseType === '', 'responseXML' in x].join());".to_vec();
            }
            "/slow" => std::thread::sleep(Duration::from_millis(100)),
            "/fields" => {
                field("__b", "1");
                field("Z-a", "2");
            }
            "/bad-gzip" => field("Content-Encoding", "gzip"),
            "/control" | "/retry" => {
                field("Content-Type", "application/vnd.yt-ump");
                // Three short UMP parts. Substitute a synthetic opaque state for the
                // session data and cross the two-byte varint boundary on retry.
                let retry = req.url.path() == "/retry";
                let time: &[u8] = if retry { &[157,134,1] } else { &[192,117] };
                let mut bytes = vec![47,12,10,5,8,0,16,176,9,18,3,16,240,46, 58,4,8,3,16,10,
                    35,if retry { 101 } else { 99 },8];
                bytes.extend_from_slice(time);
                bytes.push(16);
                bytes.extend_from_slice(time);
                bytes.extend_from_slice(&[24,224,212,3,32,208,15,58,84,8,224,3,16,0,58,12,8,141,3,16]);
                bytes.extend_from_slice(&[128,128,128,128,128,128,128,1]);
                bytes.extend_from_slice(&[66,28,8,251,1,16,128,128,128,128,128,128,128,1,26,14]);
                bytes.extend_from_slice(b"synthetic-data");
                bytes.extend_from_slice(&[162,1,32]);
                bytes.extend(0..32);
                res.body = bytes;
            }
            "/data" => {}
            _ => return Err(NetError::NoMockRoute),
        }
        Ok(res)
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}
impl Tab {
    fn new(base: &str) -> Self {
        let requests = Arc::default();
        Self::with_server(base, Server { requests: Arc::clone(&requests) }, requests)
    }

    fn with_server(base: &str, server: impl NetTransport + 'static, requests: Arc<Mutex<Vec<RawHttpRequest>>>) -> Self {
        Self::configured(base, server, requests, RuntimeConfig::default())
    }

    fn configured(base: &str, server: impl NetTransport + 'static, requests: Arc<Mutex<Vec<RawHttpRequest>>>, config: RuntimeConfig) -> Self {
        let (notify, wake) = mpsc::channel();
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || {
                let _ = notify.send(());
            })),
            ..config
        };
        let mut page = PageSession::with_transport(Size::new(400., 200.), config, server);
        page.handle_command(
            PageCommand::LoadHtml { base_url: base.into(), html: "<!doctype html><title>t</title>".into() },
            &mut FixedTextMeasurer,
        );
        Self { page, wake, requests }
    }
    fn eval(&mut self, source: &str) -> String {
        self.page
            .handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer)
            .into_iter()
            .find_map(|e| match e {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "{value} while evaluating {source}");
                    Some(value)
                }
                _ => None,
            })
            .unwrap()
    }
    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.page.poll(&mut FixedTextMeasurer);
            if self.eval(expr) == "true" {
                return;
            }
            self.wake
                .recv_timeout(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(20)))
                .ok();
            assert!(Instant::now() < deadline, "waiting for {expr}");
        }
    }
    /// The result of an async script body.
    fn run(&mut self, body: &str) -> String {
        self.eval(&format!("var out = undefined; (async () => {{ {body} }})().then(v => out = String(v), e => out = 'threw ' + e.name); 0"));
        self.until("out !== undefined");
        self.eval("out")
    }
    fn sent(&self, path: &str) -> Vec<RawHttpRequest> {
        self.requests.lock().unwrap().iter().filter(|r| r.url.path() == path).cloned().collect()
    }
}

fn header<'a>(request: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn opening_a_navigating_document_aborts_its_outstanding_requests() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run(r#"
        function xhr(w) {
            return new Promise(resolve => {
                const req = new w.XMLHttpRequest();
                req.open('GET', '/data');
                req.onabort = req.onerror = req.onload = e => resolve(e.type);
                req.send();
            });
        }
        function get(w) { return w.fetch('/data').then(r => r.status, e => e.name); }
        const results = [xhr(window), get(window)];
        for (const kind of ['src', 'location', 'link', 'stop', 'idle']) {
            const frame = document.createElement('iframe');
            if (kind === 'src') frame.src = '/slow';
            document.body.appendChild(frame);
            const w = frame.contentWindow;
            results.push(xhr(w), get(w));
            if (kind === 'location') w.location.href = 'https://page.test/slow';
            if (kind === 'link') {
                const link = w.document.body.appendChild(w.document.createElement('a'));
                link.href = '/slow';
                link.click();
            }
            if (kind === 'stop') w.stop();
            else w.document.open();
            results.push(get(w));
        }
        return Promise.all(results);
    "#), "load,200,abort,AbortError,200,abort,AbortError,200,abort,AbortError,200,abort,AbortError,200,load,200,200");
    assert!(t.sent("/slow").is_empty());
}

#[test]
fn get_form_replaces_query_of_opaque_action_in_the_selected_encoding() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run(r#"
        const frame = document.createElement('iframe');
        frame.name = 'result';
        document.body.appendChild(frame);
        const form = document.body.appendChild(document.createElement('form'));
        form.acceptCharset = 'iso-2022-jp';
        form.target = frame.name;
        const script = '<script>parent.postMessage(location.search + location.hash, "*")</script>';
        form.action = 'data:text/html;charset=iso-2022-jp,' + encodeURIComponent(script) + '?old#result';
        const field = form.appendChild(document.createElement('input'));
        field.name = 'q';
        field.value = '星🌟';
        return new Promise(resolve => {
            onmessage = e => { if (e.source === frame.contentWindow) resolve(e.data); };
            form.submit();
        });
    "#), "?q=%1B%24B%401%1B%28B%26%23127775%3B#result");
}

#[test]
fn stylesheet_links_consult_http_cache_and_keep_their_own_response() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run(r#"
        function link(href) {
            return new Promise((resolve, reject) => {
                const node = document.createElement('link');
                node.rel = 'stylesheet';
                node.href = href;
                node.onload = () => resolve(node);
                node.onerror = reject;
                document.head.appendChild(node);
            });
        }
        const target = document.body.appendChild(document.createElement('p'));
        const width = () => getComputedStyle(target).width;
        const first = await link('/changing.css');
        const second = await link('/changing.css');
        const after = width();
        second.remove();
        const before = width();
        const a = await link('/fresh.css');
        const b = await link('/fresh.css');
        a.sheet.insertRule('body { height: 7px }', 1);
        return [after, before, first.sheet.cssRules.length, a.sheet.cssRules.length, b.sheet.cssRules.length];
    "#), "20px,10px,1,2,1");
    assert_eq!(t.sent("/changing.css").len(), 2);
    assert_eq!(t.sent("/fresh.css").len(), 1);
}

#[test]
fn a_buffered_fetch_reports_timing_before_the_body_is_consumed() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run(r#"
        performance.setResourceTimingBufferSize(0);
        const timing = new Promise(resolve => {
            new PerformanceObserver((list, observer, options) => {
                observer.disconnect();
                resolve([list.getEntries()[0].initiatorType, options.droppedEntriesCount]);
            }).observe({type:'resource'});
        });
        const response = await fetch('/record');
        const result = await timing;
        return [...result, response.bodyUsed, (await response.json()).value].join();
    "#), "fetch,1,false,1");
}

#[test]
fn fetch_response_type_body_and_url() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const r = await fetch('/away'); return [r.type, r.redirected].join()"), "cors,true");
    assert_eq!(t.run("const r = await fetch('/data#part', {method: 'HEAD'}); return [r.type, r.body, r.url].join()"),
        "basic,,https://page.test/data");
    assert_eq!(t.run("return (await fetch('https://other.test/record', {mode:'no-cors'})).type"), "threw TypeError");
    assert_eq!(t.run("return (await fetch('https://other.test/record')).json().then(r => r.value)"), "1");
    assert_eq!(t.run("return (await fetch('https://other.test/data', {mode:'no-cors'})).type"), "opaque");
}

#[test]
fn seek_control_reply_reaches_the_reader_and_its_state_survives_the_next_post() {
    let mut tab = Tab::new("https://page.test/");
    let result = tab.run(r#"
        // Client playback time (field 28) in a subarray of a larger backing store.
        let body = new Uint8Array([255,10,5,224,1,195,205,11,255]).subarray(1,8);
        const log = [];
        for (const path of ['/control','/retry']) {
            const request = new Request(path, {method:'POST', credentials:'include', body});
            body.fill(0);
            const response = await fetch(request);
            const reader = response.body.getReader(), data = [];
            for (;;) {
                const {done, value} = await reader.read();
                if (done) break;
                data.push(...value);
            }
            await reader.closed;
            log.push(response.status, data.length);
            const bytes = Uint8Array.from(data);
            let p = 0;
            const read = () => {
                let n = 0, shift = 0;
                while (p < bytes.length) {
                    const v = bytes[p++];
                    n += (v & 127) * 2 ** shift;
                    if (v < 128) return n;
                    shift += 7;
                }
                throw Error('truncated integer');
            };
            while (p < bytes.length) {
                const part = read(), size = read(), end = p + size;
                log.push(part, size);
                if (part === 47) {
                    while (p < end) {
                        const tag = read(), length = read(), stop = p + length;
                        log.push(tag >> 3);
                        while (p < stop) log.push(read() >> 3, read());
                        if (p !== stop) throw Error('bad nested size');
                    }
                } else if (part === 58 || part === 35) {
                    while (p < end) {
                        const tag = read(), value = read();
                        if (tag === 58) {
                            // Echo policy field 7 in request field 19.3.
                            body = Uint8Array.of(154,1,value + 2,26,value,...bytes.subarray(p, p + value));
                            p += value;
                        } else log.push(tag >> 3, value);
                    }
                    if (p !== end) throw Error('bad part size');
                }
                p = end;
            }
        }
        return log.join();
    "#);
    assert_eq!(result, concat!("200,121,47,12,1,1,0,2,1200,2,2,6000,58,4,1,3,2,10,35,99,1,15040,2,15040,3,60000,4,2000,",
        "200,123,47,12,1,1,0,2,1200,2,2,6000,58,4,1,3,2,10,35,101,1,17181,2,17181,3,60000,4,2000"));
    let first = tab.sent("/control");
    let retry = tab.sent("/retry");
    assert_eq!((first.len(), retry.len()), (1, 1));
    assert_eq!(first[0].body, [10,5,224,1,195,205,11]);
    assert_eq!(header(&first[0], "Content-Type"), None);
    assert_eq!(retry[0].body.len(), 89);
    assert_eq!(&retry[0].body[..5], &[154,1,86,26,84]);
    assert_eq!(&retry[0].body[57..], &(0..32).collect::<Vec<_>>());
}

#[test]
fn request_init_referrer_priority_and_keepalive_quota() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.eval("new Request('/data', {referrer: 'https://other.test/x'}).referrer"), "about:client");
    assert_eq!(t.run("new Request('/data', {priority: 'urgent'})"), "threw TypeError");
    assert_eq!(t.run("await fetch('/data', {priority: 'low'}); return 'sent'"), "sent");
    assert_eq!(t.run("const big = 'a'.repeat(40000), init = {method: 'POST', body: big, keepalive: true};
        const first = fetch('/data', init);
        const second = await fetch('/data', init).then(() => 'sent', e => e.name);
        await first; await fetch('/data', init); return second"), "TypeError");
}

#[test]
fn inspecting_a_request_body_preserves_its_bytes_and_keepalive_charge() {
    let mut tab = Tab::new("https://page.test/");
    assert_eq!(tab.run(r#"
        const bytes = new Uint8Array(65539);
        bytes.set([42, 17], 1);
        const make = length => new Request('/data', {
            method: 'POST', keepalive: true, body: new DataView(bytes.buffer, 1, length)
        });
        const fits = make(65536), over = make(65537);
        bytes.fill(0);
        const view = fits.body;
        const clone = fits.clone();
        const first = fetch(fits);
        const blocked = await fetch(clone).then(() => 'sent', e => e.name);
        await first;
        const second = over.body;
        const large = await fetch(over).then(() => 'sent', e => e.name);
        return [view.locked, fits.bodyUsed, blocked, second.locked, large].join()
    "#), "true,true,TypeError,true,TypeError");
    let sent = tab.sent("/data");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body.len(), 65536);
    assert_eq!(&sent[0].body[..2], &[42, 17]);
    assert_eq!(tab.run(r#"
        const res = await fetch('data:,local', {method:'POST', keepalive:true, body:new Uint8Array(65537)});
        return res.text()
    "#), "local");
}

#[test]
fn fetch_integrity_selects_only_the_strongest_supported_algorithm() {
    let mut t = Tab::new("https://page.test/");
    let sha384 = "sha384-xGY5+2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz+5roxSCgi6m1";
    let sha512 = "sha512-n7u7Wg8yn5eC4jVvpB2Jz5s2lDJ8GpNNavKp3y1_k2zoNxf7UTGWpM5VSEcXCM1xNMKumbPDV7yrsur8e5t1cA";
    let mut fetch = |integrity: &str| t.run(&format!("return (await fetch('/data', {{integrity: '{integrity}'}})).status"));
    assert_eq!(fetch(&format!("sha256-AAAA {sha384}")), "200");
    assert_eq!(fetch(&format!("{sha384} sha512-AAAA")), "threw TypeError");
    assert_eq!(fetch(&format!("sha512-AAAA {sha512}?opt")), "200");
    assert_eq!(fetch("unknown-AAAA sha384- SHA256-AAAA"), "200");
}

#[test]
fn fetch_integrity_cache_mode_and_blob_range_unit() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("return (await fetch('/data', {integrity: 'sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8='})).status"), "200");
    assert_eq!(t.run("await fetch('/data', {integrity: 'sha256-AAAA'})"), "threw TypeError");
    assert_eq!(t.run("const get = async cache => (await fetch('/cached', {cache})).text();
        return [await get(), await get(), await get('force-cache'), await get('no-store')].join()"), "ok,ok,ok,ok");
    let sent = t.sent("/cached");
    assert_eq!(sent.len(), 2);
    assert_eq!(header(&sent[1], "cache-control"), Some("no-cache"));
    assert_eq!(t.run("return (await fetch('/cached', {cache: 'only-if-cached', mode: 'same-origin'})).text()"), "ok");
    assert_eq!(t.run("const u = URL.createObjectURL(new Blob(['abc']));
        return (await fetch(u, {headers: {Range: 'bytes=0-1'}})).status + ' ' +
            await fetch(u, {headers: {Range: 'Bytes=0-1'}}).then(r => r.status, e => e.name)"), "206 TypeError");
}

#[test]
fn xhr_request_headers_keep_their_spelling_and_fix_the_charset() {
    let mut t = Tab::new("https://page.test/");
    t.run("const send = (body, type) => new Promise(done => {
            const x = new XMLHttpRequest(); x.open('POST', '/data'); x.onloadend = done;
            if (type !== undefined) x.setRequestHeader('Content-type', type);
            x.send(body);
        });
        await send('a', 'text/x-piano;charset= waddup');
        await send('b');
        await send(new DOMParser().parseFromString('<a/>', 'application/xml'));
        await send(new URLSearchParams('a=1'), 'text/x;charset=ascii');");
    let types: makepad_web_net::Headers = t.sent("/data").iter()
        .map(|r| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-type")).unwrap().clone())
        .collect();
    let expected = [
        ("Content-type", "text/x-piano;charset=UTF-8"),
        ("Content-Type", "text/plain;charset=UTF-8"),
        ("Content-Type", "application/xml;charset=UTF-8"),
        ("Content-type", "text/x;charset=UTF-8"),
    ];
    assert_eq!(types, expected.map(|(k, v)| (k.into(), v.into())));
}

#[test]
fn xhr_send_converts_its_argument_first_and_ends_reopened_requests() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const x = new XMLHttpRequest(); x.open('POST', '/cached');
        await new Promise(done => { x.onloadend = done; x.send({toString() { x.open('POST', '/data'); return ''; }}); });
        return x.responseURL"), "https://page.test/data");
    assert_eq!(t.run("const x = new XMLHttpRequest(), log = []; let step = 0;
        x.onreadystatechange = () => { if (step === 1) { step = 2; x.open('GET', '/data'); x.send(); } };
        x.onloadstart = () => { if (step === 0) { step = 1; x.abort(); log.push('state ' + x.readyState); } };
        x.upload.onabort = () => log.push('upload abort');
        x.onabort = () => log.push('abort');
        await new Promise(done => { x.onload = done; x.open('POST', '/data'); x.send('abcd'); });
        return log.join()"), "abort,state 1");
}

#[test]
fn xhr_progress_without_a_length_and_cookies() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const x = new XMLHttpRequest(); let seen;
        x.open('GET', '/cookie'); x.onprogress = e => seen = [e.lengthComputable, e.total, e.loaded].join();
        await new Promise(done => { x.onloadend = done; x.send(); });
        return seen"), "false,0,2");
    t.run("await fetch('/data')");
    assert_eq!(header(&t.sent("/data")[0], "cookie"), Some("seen=yes"));
}

#[test]
fn xhr_abort_after_a_timeout_fires_no_abort_event() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const x = new XMLHttpRequest(), log = [];
        x.onabort = () => log.push('abort'); x.open('GET', '/slow'); x.timeout = 1;
        await new Promise(done => { x.ontimeout = () => { log.push('timeout'); done(); }; x.send(); });
        x.abort(); return log.join() + ' ' + x.readyState"), "timeout 0");
}

#[test]
fn fetch_metadata_is_sent_only_to_trustworthy_origins() {
    for (base, expected) in [("https://page.test/", Some("empty")), ("http://plain.test/", None)] {
        let mut t = Tab::new(base);
        t.run("await fetch('/data')");
        assert_eq!(header(&t.sent("/data")[0], "sec-fetch-dest"), expected, "{base}");
    }
}

#[test]
fn workers_have_no_xhr_documents() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("return await new Promise(done => new Worker('/worker.js').onmessage = e => done(e.data))"), "true,false");
}

#[test]
fn a_body_that_cannot_be_decoded_fails_after_the_response() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const r = await fetch('/bad-gzip');
        return [r.status, await r.text().then(() => 'read', e => e.name)].join()"), "200,TypeError");
    assert_eq!(t.run("const x = new XMLHttpRequest(); x.open('GET', '/bad-gzip');
        await new Promise(done => { x.onloadend = done; x.send(); }); return x.status"), "0");
}

#[test]
fn xhr_lists_response_headers_by_uppercased_name() {
    let mut t = Tab::new("https://page.test/");
    assert_eq!(t.run("const x = new XMLHttpRequest(); x.open('GET', '/fields');
        await new Promise(done => { x.onloadend = done; x.send(); });
        return x.getAllResponseHeaders().split('\\r\\n').map(l => l.split(':')[0]).filter(n => /^(z|_)/.test(n)).join()"), "z-a,__b");
}

struct LiveServer(mpsc::Sender<LiveRequest>);

struct LiveRequest {
    path: String,
    window: usize,
    writer: BodyWriter,
    cancel: CancelToken,
    released: mpsc::Receiver<()>,
}

impl NetTransport for LiveServer {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        panic!("buffered request")
    }

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        let path = req.url.path().to_owned();
        let (writer, body) = IncomingBody::pipe(req.window, cancel.clone())?;
        let (release, released) = mpsc::channel();
        let mut headers = vec![("Access-Control-Allow-Origin".into(), "*".into())];
        if path == "/decode" { headers.push(("Content-Encoding".into(), "gzip".into())); }
        if path == "/cache" { headers.push(("Cache-Control".into(), "max-age=3600".into())); }
        let mut request = LiveRequest { path: path.clone(), window: req.window, writer, cancel: cancel.clone(), released };
        if path == "/upload" {
            let OutgoingBody::Stream(mut upload) = req.body else { return Err(NetError::InvalidHttp("buffered upload")) };
            let first = upload.next_chunk()?.unwrap();
            assert_eq!(first.as_ref(), b"hello");
            let retained = Arc::downgrade(&first);
            drop(first);
            self.0.send(request).unwrap();
            let result = upload.next_chunk();
            assert!(matches!(result, Err(NetError::Aborted)));
            assert_eq!(retained.strong_count(), 0, "the submitted upload chunk was released");
            release.send(()).unwrap();
            return Err(NetError::Aborted);
        }
        if path == "/stall" {
            self.0.send(request).unwrap();
            let (tx, rx) = mpsc::channel();
            let _guard = cancel.on_cancel(move || { let _ = tx.send(()); });
            rx.recv_timeout(WAIT).map_err(|_| NetError::PrematureEof)?;
            let _ = release.send(());
            return Err(NetError::Aborted);
        }
        if path == "/seventh" {
            request.writer.write(b"ok")?;
            request.writer.finish(Vec::new())?;
        } else {
            self.0.send(request).unwrap();
        }
        Ok(StreamResponse { head: StreamHead { status: 200, status_text: None, headers, peer_ip: None }, body })
    }
}

fn live_tab() -> (Tab, mpsc::Receiver<LiveRequest>) {
    let (tx, rx) = mpsc::channel();
    (Tab::with_server("https://page.test/", LiveServer(tx), Arc::default()), rx)
}

#[test]
fn headers_then_one_pull_per_window_before_eof() {
    let (mut tab, requests) = live_tab();
    tab.eval("var reader, n = 0, ended = false; fetch('/stream').then(r => reader = r.body.getReader())");
    let mut live = requests.recv_timeout(WAIT).unwrap();
    tab.until("!!reader");
    let chunk = vec![37; live.window];
    let mut sent = 0;
    for _ in 0..18 {
        let accepted = live.writer.try_write(&chunk).unwrap();
        assert_eq!(accepted, live.window);
        sent += accepted;
        assert_eq!(live.writer.try_write(b"!").unwrap(), 0);
        let received: usize = tab.eval("n").parse().unwrap();
        assert!(sent - received <= live.window);
        tab.eval("reader.read().then(r => { if (r.value[0] === 37) n += r.value.length; })");
        tab.until(&format!("n === {sent}"));
    }
    assert!(sent > 16 * live.window);
    tab.eval("reader.read().then(r => ended = r.done)");
    assert_eq!(tab.eval("ended"), "false");
    live.writer.finish(vec![]).unwrap();
    tab.until("ended");
}

#[test]
fn stalled_headers_are_cancellable_and_leave_the_seventh_origin_free() {
    let (mut tab, requests) = live_tab();
    tab.eval("var c = new AbortController(), aborted = 0;
        for (let i=0; i<6; i++) fetch('https://s'+i+'.test/stall', {signal:c.signal})
            .catch(e => { if (e.name === 'AbortError') aborted++; })");
    let stalled: Vec<_> = (0..6).map(|_| requests.recv_timeout(WAIT).unwrap()).collect();
    assert!(stalled.iter().all(|r| r.path == "/stall" && !r.cancel.is_cancelled()));
    assert_eq!(tab.run("return (await fetch('https://free.test/seventh')).text()"), "ok");
    tab.eval("c.abort()");
    tab.until("aborted === 6");
    for r in stalled {
        r.released.recv_timeout(WAIT).unwrap();
        assert!(r.cancel.is_cancelled());
    }
}

#[test]
fn abort_reaches_upload_decoder_and_live_body() {
    let (mut tab, requests) = live_tab();
    tab.eval("var c = new AbortController(), result, reason;
        const body = new ReadableStream({ start(s) { s.enqueue(new TextEncoder().encode('hello')); },
            cancel(r) { reason = r; } });
        fetch('/upload', {signal:c.signal, body, method:'POST', duplex:'half'}).catch(e => result=e)");
    let upload = requests.recv_timeout(WAIT).unwrap();
    assert_eq!(upload.path, "/upload");
    tab.eval("c.abort('stop')");
    upload.released.recv_timeout(WAIT).unwrap();
    assert!(upload.cancel.is_cancelled());
    tab.until("result === 'stop' && reason === 'stop'");
    for path in ["/decode", "/body"] {
        tab.eval(&format!("c = new AbortController(); result = undefined; var received = 0;
            fetch('{path}', {{signal:c.signal}}).then(async r => {{
                let s = r.body.getReader(); received = (await s.read()).value.length;
                await s.read();
            }}).catch(e => result = e)"));
        let mut live = requests.recv_timeout(WAIT).unwrap();
        assert_eq!(live.path, path);
        if path == "/decode" {
            let data = makepad_fast_inflate::gzip_compress(&[42; 5000], 6);
            live.writer.write(&data[..data.len() - 8]).unwrap();
        } else {
            live.writer.write(b"bytes").unwrap();
        }
        tab.until("received > 0");
        tab.eval("c.abort('stop')");
        tab.until("result === 'stop'");
        assert!(live.cancel.is_cancelled());
        assert!(matches!(live.writer.try_write(b"late"), Err(NetError::Aborted)));
    }
}

#[test]
fn truncated_and_aborted_heads_are_not_cache_entries() {
    let (mut tab, requests) = live_tab();
    for abort in [false, true] {
        tab.eval("var c = new AbortController(), failed = false, head = false;
            fetch('/cache', {signal:c.signal}).then(r => { head = true; return r.text(); }).catch(() => failed = true)");
        let mut live = requests.recv_timeout(WAIT).unwrap();
        tab.until("head");
        assert_eq!(live.writer.try_write(b"partial").unwrap(), 7);
        if abort { tab.eval("c.abort()"); } else { live.writer.fail(NetError::PrematureEof); }
        tab.until("failed");
        assert_eq!(tab.run("return (await fetch('/cache', {mode:'same-origin',cache:'only-if-cached'})).status"), "threw TypeError");
    }
    tab.eval("var saved; fetch('/cache').then(r => r.text()).then(s => saved = s)");
    let mut live = requests.recv_timeout(WAIT).unwrap();
    live.writer.write(b"complete").unwrap();
    live.writer.finish(vec![]).unwrap();
    tab.until("saved === 'complete'");
    assert_eq!(tab.run("return (await fetch('/cache', {mode:'same-origin',cache:'only-if-cached'})).text()"), "complete");
    assert!(requests.try_recv().is_err());
}

#[test]
fn a_single_request_slot_can_drain_an_upload_larger_than_the_pipe() {
    let requests = Arc::default();
    let config = RuntimeConfig { fetch_workers: 1, max_inflight_fetches: 1, ..Default::default() };
    let mut tab = Tab::configured("https://page.test/", Server { requests: Arc::clone(&requests) }, requests, config);
    assert_eq!(tab.run("const body = new ReadableStream({ start(c) {
        c.enqueue(new Uint8Array(100003).fill(17)); c.close();
    }});
    return (await fetch('/data', {method:'POST', duplex:'half', body})).text()"), "ok");
    let requests = tab.sent("/data");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, vec![17; 100003]);
}

#[test]
fn xhr_upload_preflights_the_redirect_before_replaying_any_bytes() {
    let mut tab = Tab::new("https://page.test/");
    for (path, target, expected) in [("/replay", "/data", "ok"), ("/refuse", "/denied", "blocked")] {
        assert_eq!(tab.run(&format!("return new Promise(resolve => {{
            const x = new XMLHttpRequest();
            x.open('POST', '{path}');
            x.upload.onprogress = () => {{}};
            x.onload = () => resolve(x.responseText);
            x.onerror = () => resolve('blocked');
            x.send('payload');
        }})")), expected);
        let sent = tab.sent(path);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body, b"payload");
        let hops = tab.sent(target);
        assert_eq!(hops[0].method, "OPTIONS");
        assert_eq!(header(&hops[0], "access-control-request-method"), Some("POST"));
        assert!(hops[0].body.is_empty());
        if target == "/data" {
            assert_eq!(hops.len(), 2);
            assert_eq!(hops[1].method, "POST");
            assert_eq!(hops[1].body, b"payload");
        } else {
            assert_eq!(hops.len(), 1, "denied hop must receive only the preflight");
        }
    }
}

#[test]
fn xhr_exposes_partial_text_and_abort_reaches_a_pending_pull() {
    let (mut tab, requests) = live_tab();
    tab.eval("var x = new XMLHttpRequest(), log = [], ended = false;
        x.open('GET', '/xhr'); x.onprogress = e => log.push([x.readyState, e.loaded, x.responseText].join('/'));
        x.onabort = () => ended = true; x.send()");
    tab.page.poll(&mut FixedTextMeasurer);
    let mut live = requests.recv_timeout(WAIT).unwrap();
    tab.until("x.readyState === 2");
    live.writer.write(b"abc\xe2").unwrap();
    tab.until("log.length === 1");
    live.writer.write(b"\x82\xacdef").unwrap();
    tab.until("log.length === 2");
    assert_eq!(tab.eval("log.join()"), "3/4/abc,3/9/abc€def");
    tab.eval("x.abort()");
    assert!(live.cancel.is_cancelled());
    assert_eq!(tab.eval("ended && x.readyState === 0"), "true");
}
