#![forbid(unsafe_code)]
//! Child browsing contexts as embedded widgets use them: `window.name`, the frame's own origin,
//! secure context and storage, callbacks that run in the frame's realm, subresources made by
//! the frame's document, `defer`/`async` frame scripts, and failure diagnostics.

use makepad_web_net::{diag, MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const PARENT: &str = "https://parent.test/";
const WIDGET: &str = "https://widget.other.test/";
const WAIT: Duration = Duration::from_secs(3);

fn url(s: &str) -> Url { Url::parse(s).unwrap() }

fn route(mock: &mut MockTransport, method: &str, address: &str, status: u16, mime: &str, body: &str) {
    let mut res = RawHttpResponse::new(status, body.as_bytes());
    res.headers.push(("Content-Type".into(), mime.into()));
    mock.insert(method, &url(address), res);
}

fn html(mock: &mut MockTransport, address: &str, body: &str) { route(mock, "GET", address, 200, "text/html", body); }
fn js(mock: &mut MockTransport, address: &str, body: &str) { route(mock, "GET", address, 200, "text/javascript", body); }

/// Holds back every response for `path` until the test opens the gate.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);
impl Gate {
    fn open(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }
    fn wait(&self) {
        let mut open = self.0 .0.lock().unwrap();
        while !*open { open = self.0 .1.wait(open).unwrap(); }
    }
}

struct Network(Arc<MockTransport>, Option<(&'static str, Gate)>);
impl NetTransport for Network {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if let Some((path, gate)) = &self.1 {
            if req.url.path() == *path { gate.wait(); }
        }
        self.0.round_trip(req, limits)
    }
}

struct Tab {
    page: PageSession,
    mock: Arc<MockTransport>,
    wake: mpsc::Receiver<()>,
}

impl Tab {
    fn new(mock: MockTransport, config: RuntimeConfig) -> Self { Self::gated(mock, config, None) }
    fn gated(mock: MockTransport, config: RuntimeConfig, gate: Option<(&'static str, Gate)>) -> Self {
        let mock = Arc::new(mock);
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 600.), config, Network(mock.clone(), gate));
        Self { page, mock, wake }
    }
    fn with_cookies(mock: MockTransport, cookies: &[(&str, &str)]) -> Self {
        let jar = Arc::new(SharedCookieJar::in_memory());
        for (site, field) in cookies { assert!(jar.lock().unwrap().set_cookie(&url(site), field), "{field}"); }
        Self::new(mock, RuntimeConfig { shared_cookies: Some(jar), ..Default::default() })
    }
    fn send(&mut self, cmd: PageCommand) -> Vec<RuntimeEvent> { self.page.handle_command(cmd, &mut FixedTextMeasurer) }
    fn load(&mut self, base: &str, html: &str) {
        self.send(PageCommand::LoadHtml { base_url: base.into(), html: html.into() });
        self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    }
    fn eval(&mut self, script: &str) -> String {
        self.send(PageCommand::EvalJs { id: 1, source: script.into() }).into_iter().find_map(|e| {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
                assert!(ok, "eval threw {value} in {script}");
                Some(value)
            } else { None }
        }).expect("EvalResult")
    }
    /// Runs turns with animation frames (fetches, timers, frame callbacks) until `condition`
    /// holds in the top-level realm.
    fn wait_js(&mut self, condition: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.page.tick(true, &mut FixedTextMeasurer);
            if self.eval(condition) == "true" { return; }
            assert!(Instant::now() < deadline, "timed out waiting for {condition}: {}", self.eval("JSON.stringify(window.got || [])"));
            let _ = self.wake.recv_timeout(Duration::from_millis(5));
        }
    }
    fn requests(&self, path: &str) -> Vec<RawHttpRequest> {
        self.mock.requests().into_iter().filter(|r| r.url.path() == path).collect()
    }
}

fn header<'a>(req: &'a RawHttpRequest, key: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// The top-level page keeps every `message` as `data|source is the first iframe|origin`.
const LISTEN: &str = "<script>window.got = []; addEventListener('message', function (e) {
    got.push(e.data + '|' + (e.source === document.querySelector('iframe').contentWindow) + '|' + e.origin); });</script>";

#[test]
fn iframe_window_name_origin_and_cross_origin_isolation() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}frame.html"), "<script>
        if (window.name === 'a-widget-1') {
            localStorage.setItem('k', 'v');
            parent.postMessage([name, origin, isSecureContext, frameElement === null, opener === null, localStorage.getItem('k')].join(), '*');
            window.name = 'updated';
            location.href = '/frame2.html';
        }</script>");
    html(&mut mock, &format!("{WIDGET}frame2.html"), "<script>parent.postMessage('second:' + window.name + ':' + localStorage.getItem('k'), '*')</script>");
    html(&mut mock, "http://plain.other.test/f.html", "<script>parent.postMessage('plain:' + isSecureContext + ':' + origin, '*')</script>");
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, &format!("{LISTEN}<iframe name='a-widget-1' src='{WIDGET}frame.html'></iframe>
        <iframe src='http://plain.other.test/f.html'></iframe>"));
    tab.wait_js("got.length === 3");
    let got = tab.eval("got.sort().join('\\n')");
    // The frame navigates on, so the message's source is the Window of its first document.
    let first = format!("a-widget-1,{},true,true,true,v|", WIDGET.trim_end_matches('/'));
    assert!(got.lines().any(|l| l.starts_with(&first) && l.ends_with(&format!("|{}", WIDGET.trim_end_matches('/')))), "the frame's name, origin, secure context, frameElement, opener and storage: {got}");
    assert!(got.contains(&format!("second:updated:v|true|{}", WIDGET.trim_end_matches('/'))),
        "window.name and the origin's storage survive a same-origin navigation of the frame: {got}");
    assert!(got.contains("plain:false:http://plain.other.test|false|http://plain.other.test"),
        "an http frame in an https page is no secure context: {got}");
    assert_eq!(tab.eval("String(localStorage.getItem('k'))"), "null", "the frame's storage is its own origin's");
    assert_eq!(tab.eval("document.querySelector('iframe').contentDocument === null"), "true",
        "a cross-origin frame's document is not the parent's to read");
    assert_eq!(tab.eval("JSON.stringify(name)"), "\"\"", "the top-level window starts unnamed");
    assert_eq!(tab.eval("name = 'top'; window.name + ',' + self.name"), "top,top", "the top-level window.name is writable");
    assert_eq!(
        tab.eval("try { document.querySelector('iframe').contentWindow.name; 'allowed' } catch (e) { e.name }"),
        "SecurityError",
        "cross-origin contentWindow.name must throw SecurityError"
    );
}

#[test]
fn iframe_settimeout_raf_xhr_and_onload_preserve_realm_and_postmessage_source() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}frame.html"), "<script>
        document.addEventListener('DOMContentLoaded', function () { parent.postMessage('from-dcl', '*'); });
        setTimeout(function () { parent.postMessage('from-timer', '*'); }, 0);
        requestAnimationFrame(function () { parent.postMessage('from-raf', '*'); });
        var x = new XMLHttpRequest(); x.onload = function () { parent.postMessage('from-xhr:' + x.responseText, '*'); };
        x.open('GET', '/data.txt'); x.send();
        </script><script src='/s.js' onload=\"parent.postMessage('from-onload', '*')\"></script>");
    route(&mut mock, "GET", &format!("{WIDGET}data.txt"), 200, "text/plain", "d");
    js(&mut mock, &format!("{WIDGET}s.js"), "void 0");
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, &format!("{LISTEN}<iframe src='{WIDGET}frame.html'></iframe>"));
    tab.wait_js("got.length === 5");
    let origin = WIDGET.trim_end_matches('/');
    let got = tab.eval("got.sort().join('\\n')");
    for kind in ["from-dcl", "from-onload", "from-raf", "from-timer", "from-xhr:d"] {
        assert!(got.contains(&format!("{kind}|true|{origin}")), "{kind} ran in the frame's realm: {got}");
    }
    // A detached frame's timers, intervals and frame callbacks never run.
    tab.eval("window.dead = []; var d = document.createElement('iframe');
        d.srcdoc = \"<script>setTimeout(function(){parent.dead.push('t')},10);setInterval(function(){parent.dead.push('i')},5);\
requestAnimationFrame(function(){parent.dead.push('r')})<\\/script>\";
        d.onload = function () { d.remove(); window.removed = true; }; document.body.appendChild(d); 0");
    tab.wait_js("window.removed === true");
    tab.eval("setTimeout(function () { window.waited = true; }, 60); requestAnimationFrame(function () { window.framed = true; }); 0");
    tab.wait_js("window.waited === true && window.framed === true");
    assert_eq!(tab.eval("dead.join()"), "", "nothing scheduled by the removed frame ran");
}

#[test]
fn iframe_async_callbacks_build_ui_in_the_frame_and_die_with_its_document() {
    // A viewer frame as a gallery page uses it: a module fetches a model, then builds its UI
    // panel on the frame's body; a timer's async continuation does the same.
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{PARENT}ex1.html"), "<body><script type=module>
        fetch('/model.bin').then(r => r.arrayBuffer()).then(b => {
            const gui = document.createElement('div'); gui.className = 'lil-gui'; gui.textContent = b.byteLength;
            document.body.appendChild(gui);
            parent.got.push('gui:' + (gui.parentNode === document.body) + ':' + (document !== parent.document));
        });
        setTimeout(async () => { await null; document.body.appendChild(document.createElement('p')).className = 'late';
            parent.got.push('timer-await'); }, 0);
        fetch('/slow.bin').then(r => r.text()).then(() => {
            document.body.appendChild(document.createElement('div')).className = 'stale'; parent.got.push('stale-ran'); });
        </script></body>");
    html(&mut mock, &format!("{PARENT}ex2.html"), "<body><script>parent.got.push('ex2')</script></body>");
    route(&mut mock, "GET", &format!("{PARENT}model.bin"), 200, "application/octet-stream", "glb!");
    route(&mut mock, "GET", &format!("{PARENT}slow.bin"), 200, "application/octet-stream", "late");
    let gate = Gate::default();
    let mut tab = Tab::gated(mock, Default::default(), Some(("/slow.bin", gate.clone())));
    tab.load(PARENT, "<script>window.got = []</script><iframe id=viewer src='/ex1.html'></iframe>");
    tab.wait_js("got.length === 2");
    assert_eq!(tab.eval("got.slice().sort().join()"), "gui:true:true,timer-await", "callbacks ran in the frame's realm");
    assert_eq!(tab.eval("document.querySelectorAll('.lil-gui, .late').length"), "0", "nothing leaked onto the top-level page");
    assert_eq!(tab.eval("viewer.contentDocument.querySelectorAll('.lil-gui, .late').length"), "2", "the panel is the frame's");
    // Switching examples: the old document's fetch lands after the frame shows the next one.
    tab.eval("viewer.src = '/ex2.html'; 0");
    tab.wait_js("got.includes('ex2')");
    gate.open();
    tab.eval("setTimeout(function () { window.settled = true; }, 80); 0");
    tab.wait_js("window.settled === true");
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert_eq!(tab.eval("got.includes('stale-ran')"), "false", "a callback of the old document never runs");
    assert_eq!(tab.eval("document.querySelectorAll('.lil-gui, .stale').length + viewer.contentDocument.querySelectorAll('.lil-gui, .stale').length"),
        "0", "no UI of the previous example sticks around");
}

#[test]
fn iframe_subresources_use_iframe_origin_referrer_and_cookies() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}frame.html"), "<link rel=stylesheet href='/s.css'><script src='/app.js'></script>
        <img src='/i.png'><script>var s = document.createElement('script'); s.src = '/dyn.js'; document.head.appendChild(s);</script>");
    route(&mut mock, "GET", &format!("{WIDGET}s.css"), 200, "text/css", "body{margin:0}");
    route(&mut mock, "GET", &format!("{WIDGET}i.png"), 200, "image/png", "x");
    js(&mut mock, &format!("{WIDGET}app.js"), "void 0");
    js(&mut mock, &format!("{WIDGET}dyn.js"), "parent.postMessage('dynDone', '*')");
    let mut tab = Tab::with_cookies(mock, &[(WIDGET, "wid=1; Path=/; Secure; SameSite=None"), (PARENT, "pid=1; Path=/")]);
    tab.load(PARENT, &format!("<script>window.dynDone = false; addEventListener('message', function(e) {{ if (e.data === 'dynDone') window.dynDone = true; }});</script><iframe src='{WIDGET}frame.html'></iframe>"));
    tab.wait_js("window.dynDone === true");
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    for path in ["/app.js", "/s.css", "/i.png", "/dyn.js"] {
        let requests = tab.requests(path);
        let req = requests.first().unwrap_or_else(|| panic!("{path} was not asked for"));
        assert_eq!(header(req, "referer"), Some(&*format!("{WIDGET}frame.html")), "{path} is referred by the frame's document");
        assert_eq!(header(req, "sec-fetch-site"), Some("same-origin"), "{path} is made by the frame's origin");
        let cookie = header(req, "cookie").unwrap_or("");
        assert!(cookie.contains("wid=1") && !cookie.contains("pid=1"), "{path} carries the frame site's cookies: {cookie}");
    }
}

#[test]
fn iframe_defer_and_async_scripts_ordering_and_body_visibility() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}frame.html"), "<head><script>var log = [];
        document.addEventListener('DOMContentLoaded', function () { log.push('dcl:' + document.readyState); });
        addEventListener('load', function () { log.push('load'); parent.postMessage(log.join(), '*'); });</script>
        <script defer src='/boot1.js'></script><script defer src='/boot2.js'></script><script async src='/async.js'></script>
        </head><body><div id='mount'>ok</div><script>log.push('body')</script></body>");
    let boot = |n: &str| format!("var m = document.getElementById('mount'); log.push('{n}:' + (m ? m.textContent : 'none') + ':' + document.readyState)");
    js(&mut mock, &format!("{WIDGET}boot1.js"), &boot("boot1"));
    js(&mut mock, &format!("{WIDGET}boot2.js"), &boot("boot2"));
    js(&mut mock, &format!("{WIDGET}async.js"), "log.push('async')");
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, &format!("{LISTEN}<iframe src='{WIDGET}frame.html'></iframe>"));
    tab.wait_js("got.length === 1");
    let got = tab.eval("got[0]");
    let log: Vec<&str> = got.split('|').next().unwrap().split(',').collect();
    let at = |item: &str| log.iter().position(|l| *l == item).unwrap_or_else(|| panic!("{item} missing in {log:?}"));
    assert_eq!(log[0], "body", "no frame script blocked the parser: {log:?}");
    assert!(at("boot1:ok:interactive") < at("boot2:ok:interactive"), "deferred scripts run in order, after parsing: {log:?}");
    assert!(at("boot2:ok:interactive") < at("dcl:interactive"), "deferred scripts run before DOMContentLoaded: {log:?}");
    assert!(at("async") < at("load") && at("dcl:interactive") < at("load"), "the frame loads after its async script: {log:?}");
    assert_eq!(log.len(), 6, "every script ran once: {log:?}");
}

#[test]
fn iframe_same_origin_about_blank_and_srcdoc_keep_parent_access() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{PARENT}same.html"), "<p>same</p>");
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, "<iframe id=a></iframe><iframe id=b srcdoc=\"<p id=p>hi</p>\"></iframe><iframe id=c src='/same.html'></iframe>");
    tab.eval("window.f = function (id) { return document.getElementById(id); }; 0");
    tab.wait_js("f('c').contentDocument !== null && f('c').contentDocument.body !== null && f('c').contentDocument.body.textContent === 'same'");
    for (id, check) in [("a", "d.body !== null"), ("b", "d.getElementById('p').textContent === 'hi'"), ("c", "d.body.textContent === 'same'")] {
        let expr = format!("(function (i) {{ var d = i.contentDocument, w = i.contentWindow; \
            return [{check}, w.frameElement === i, w.isSecureContext, w.origin, w.opener].join(); }})(f('{id}'))");
        assert_eq!(tab.eval(&expr), "true,true,true,https://parent.test,", "same-origin frame #{id} stays the parent's to reach");
    }
}

#[test]
fn diag_res_fail_logs_frame_doc_frame_script_and_beacon() {
    let mut mock = MockTransport::default();
    let page = format!("{PARENT}?q=SECRET_Q");
    html(&mut mock, &page, &format!("<iframe src='{WIDGET}missing.html?q=SECRET_Q' onload='window.l1 = true'></iframe>
        <iframe src='{WIDGET}ok.html' onload='window.l2 = true'></iframe>
        <script>navigator.sendBeacon('https://beacon.test/b?q=SECRET_Q', 'x'); window.done = false;
        fetch('/after').then(function () {{ done = true; }});</script>"));
    route(&mut mock, "GET", &format!("{WIDGET}missing.html?q=SECRET_Q"), 404, "text/html", "gone");
    html(&mut mock, &format!("{WIDGET}ok.html"), "<script src='/boom.js?q=SECRET_Q'></script>");
    route(&mut mock, "GET", &format!("{WIDGET}boom.js?q=SECRET_Q"), 500, "text/javascript", "oops");
    route(&mut mock, "POST", "https://beacon.test/b?q=SECRET_Q", 503, "text/plain", "busy");
    route(&mut mock, "GET", &format!("{PARENT}after"), 200, "text/plain", "ok");
    let (_, lines) = diag::capture_diag(|| {
        // One fetch worker takes the beacon before the later fetch, so `done` follows its diagnostic.
        let jar = Arc::new(SharedCookieJar::in_memory());
        assert!(jar.lock().unwrap().set_cookie(&url("https://beacon.test/"), "SID=SECRET_CK; Path=/"));
        let mut tab = Tab::new(mock, RuntimeConfig { fetch_workers: 1, shared_cookies: Some(jar), ..Default::default() });
        tab.send(PageCommand::Navigate { url: page.clone() });
        tab.wait_js("window.l1 === true && window.l2 === true && window.done === true");
    });
    let text = lines.join("\n");
    for kind in ["frame-doc", "frame-script", "beacon"] {
        assert!(text.contains(&format!("res-fail kind={kind}")), "missing {kind} in {text}");
    }
    assert!(!text.contains("SECRET_Q") && !text.contains("SECRET_CK"), "{text}");
}

#[test]
fn same_url_images_with_different_crossorigin_fetch_separately() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://cdn.site.test/p.png", 200, "image/png", "x");
    let mut tab = Tab::with_cookies(mock, &[("https://cdn.site.test/", "c=1; Path=/; Secure; SameSite=None")]);
    tab.load("https://www.site.test/", "<img src='https://cdn.site.test/p.png'><img crossorigin='anonymous' src='https://cdn.site.test/p.png'>");
    let requests = tab.requests("/p.png");
    let mode = |m: &str| requests.iter().find(|r| header(r, "sec-fetch-mode") == Some(m))
        .unwrap_or_else(|| panic!("no {m} request for the picture"));
    assert!(header(mode("no-cors"), "cookie").is_some_and(|c| c.contains("c=1")), "the plain <img> carries cookies");
    let cors = mode("cors");
    assert!(header(cors, "cookie").is_none_or(|c| !c.contains("c=1")), "the anonymous <img> sends no cross-origin cookies");
    assert_eq!(header(cors, "origin"), Some("https://www.site.test"), "the anonymous <img> is a CORS request");
    assert_eq!(requests.iter().filter(|r| r.method == "GET").count(), 2, "one fetch per CORS mode");
}

#[test]
fn cross_origin_window_and_location_enforce_strict_sop_and_isolate_prototypes() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}attacker.html"), r#"<script>
        // Pollute every intrinsic and DOM prototype in the cross-origin iframe realm.
        Object.prototype.pwnObj = 'leaked';
        Array.prototype.pwnArr = 'leaked';
        Function.prototype.pwnFn = 'leaked';
        Document.prototype.pwnDoc = 'leaked';
        HTMLElement.prototype.pwnEl = 'leaked';
        DOMException.prototype.pwnExc = 'leaked';

        function catchName(fn) {
            try { fn(); return 'ALLOWED'; } catch (e) {
                // Also verify caught SecurityError belongs to this realm and cannot pollute parent Error.prototype.
                if (e && e.__proto__ && e.__proto__.__proto__) {
                    e.__proto__.__proto__.pwnErr = 'leaked';
                }
                return e && e.name ? e.name : String(e);
            }
        }

        // Cross-origin Function.prototype pollution attempt via parent.postMessage.__proto__
        if (parent.postMessage && parent.postMessage.__proto__) {
            parent.postMessage.__proto__.pwnViaPostMsg = 'leaked';
        }

        var report = {
            parentDoc: catchName(function() { return parent.document; }),
            topDoc: catchName(function() { return top.document; }),
            parentStorage: catchName(function() { return parent.localStorage; }),
            parentSession: catchName(function() { return parent.sessionStorage; }),
            parentNameGet: catchName(function() { return parent.name; }),
            parentNameSet: catchName(function() { parent.name = 'hijack'; }),
            parentSecretGet: catchName(function() { return parent.secret; }),
            parentSecretSet: catchName(function() { parent.secret = 'hijack'; }),
            parentInDoc: catchName(function() { return 'document' in parent; }),
            parentLocHrefGet: catchName(function() { return parent.location.href; }),
            parentLocOrigin: catchName(function() { return parent.location.origin; }),
            parentLocToString: catchName(function() { return parent.location.toString(); }),
            parentLocReload: catchName(function() { return parent.location.reload(); }),
            parentLocAssign: catchName(function() { return parent.location.assign('https://evil.test/'); }),
            parentLocJsHref: catchName(function() { parent.location.href = 'javascript:1'; }),
            parentLocJsReplace: catchName(function() { parent.location.replace('javascript:1'); }),
            parentProtoNull: Object.getPrototypeOf(parent) === null,
            parentLocProtoNull: Object.getPrototypeOf(parent.location) === null,
            parentClosed: parent.closed === false,
            parentLength: parent.length,
            parentSelfEq: parent.self === parent && parent.window === parent && parent.frames === parent,
            parentTopEq: parent.top === parent && parent.parent === parent,
            parentMethods: typeof parent.postMessage + ',' + typeof parent.focus + ',' + typeof parent.blur + ',' + typeof parent.close,
            ownProtoStillWorks: ({}).pwnObj === 'leaked' && [].pwnArr === 'leaked' && document.pwnDoc === 'leaked',
            noParentLeakInChild: ({}).parentMarker === undefined && document.parentDocMarker === undefined
        };
        parent.focus();
        parent.blur();
        parent.close();
        parent.postMessage({ report: report, arr: [1, 2, 3] }, '*');
    </script>"#);

    html(&mut mock, &format!("{WIDGET}nav-target.html"), r#"<script>
        parent.postMessage('navigated-ok', '*');
    </script>"#);

    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, &format!(r#"<script>
        window.secret = 'top-secret';
        Object.prototype.parentMarker = 'parent-only';
        Document.prototype.parentDocMarker = 'parent-only';
        window.childReport = null;
        window.childArr = null;
        window.navigated = false;
        addEventListener('message', function(e) {{
            if (e.data === 'navigated-ok') {{ window.navigated = true; return; }}
            if (e.data === 'ran') {{ window.ran = true; return; }}
            if (e.data && e.data.report) {{
                window.childReport = e.data.report;
                window.childArr = e.data.arr;
            }}
        }});
    </script><iframe id=f src='{WIDGET}attacker.html'></iframe>"#));

    tab.wait_js("window.childReport !== null");

    // 1. Every forbidden cross-origin access from child -> parent threw SecurityError.
    for key in [
        "parentDoc", "topDoc", "parentStorage", "parentSession", "parentNameGet", "parentNameSet",
        "parentSecretGet", "parentSecretSet", "parentInDoc", "parentLocHrefGet", "parentLocOrigin",
        "parentLocToString", "parentLocReload", "parentLocAssign", "parentLocJsHref", "parentLocJsReplace",
    ] {
        assert_eq!(
            tab.eval(&format!("window.childReport.{key}")),
            "SecurityError",
            "child -> parent cross-origin check {key} must throw SecurityError"
        );
    }
    assert_eq!(tab.eval("window.childReport.parentProtoNull"), "true");
    assert_eq!(tab.eval("window.childReport.parentLocProtoNull"), "true");
    assert_eq!(tab.eval("window.childReport.parentClosed"), "true");
    assert_eq!(tab.eval("window.childReport.parentLength"), "1");
    assert_eq!(tab.eval("window.childReport.parentSelfEq"), "true");
    assert_eq!(tab.eval("window.childReport.parentTopEq"), "true");
    assert_eq!(tab.eval("window.childReport.parentMethods"), "function,function,function,function");
    assert_eq!(tab.eval("window.childReport.ownProtoStillWorks"), "true");
    assert_eq!(tab.eval("window.childReport.noParentLeakInChild"), "true");
    assert_eq!(tab.eval("window.secret"), "top-secret");

    // 2. Zero prototype pollution leaked from the cross-origin iframe into the parent realm.
    assert_eq!(
        tab.eval("[({}).pwnObj, [].pwnArr, (function(){}).pwnFn, (function(){}).pwnViaPostMsg, document.pwnDoc, document.body.pwnEl, new DOMException('x').pwnExc, new Error('x').pwnErr].every(v => v === undefined)"),
        "true",
        "cross-origin iframe prototype mutations must never leak into parent realm"
    );
    // And postMessage deserialized data belongs to the parent realm's Array.prototype!
    assert_eq!(
        tab.eval("Array.isArray(window.childArr) && window.childArr instanceof Array && window.childArr.pwnArr === undefined"),
        "true",
        "postMessage payload must be materialized in receiver realm"
    );

    // 3. Every forbidden cross-origin access from parent -> child throws SecurityError. Going to
    // a `javascript:` URL is no access: the navigation is dropped without a word (HTML "navigate").
    let parent_checks = tab.eval(r#"(() => {
        const cw = document.getElementById('f').contentWindow;
        function catchName(fn) { try { fn(); return 'ALLOWED'; } catch (e) { return e && e.name ? e.name : String(e); } }
        return [
            catchName(() => cw.document),
            catchName(() => cw.localStorage),
            catchName(() => cw.sessionStorage),
            catchName(() => cw.name),
            catchName(() => { cw.name = 'x'; }),
            catchName(() => cw.location.href),
            catchName(() => cw.location.origin),
            catchName(() => cw.location.pathname),
            catchName(() => cw.location.reload()),
            catchName(() => cw.location.assign('https://parent.test/')),
            catchName(() => { cw.location.href = "javascript:parent.postMessage('ran', '*')"; }),
            catchName(() => cw.location.replace("javascript:parent.postMessage('ran', '*')")),
            catchName(() => cw.report),
            catchName(() => { cw.injected = 1; }),
            catchName(() => 'document' in cw),
            Object.getPrototypeOf(cw) === null,
            Object.getPrototypeOf(cw.location) === null,
            cw.closed === false,
            cw.parent === window,
            cw.top === window,
            cw.self === cw,
            cw.window === cw,
            cw.frames === cw
        ].join('|');
    })()"#);
    assert_eq!(
        parent_checks,
        "SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|SecurityError|ALLOWED|ALLOWED|SecurityError|SecurityError|SecurityError|true|true|true|true|true|true|true|true"
    );

    // 4. Cross-origin location.replace() to an http(s) URL is allowed and navigates the iframe.
    tab.eval(&format!("document.getElementById('f').contentWindow.location.replace('{WIDGET}nav-target.html'); 0"));
    tab.wait_js("window.navigated === true");
    assert_eq!(tab.eval("window.ran"), "undefined", "no script of the parent runs in the child");
}

#[test]
fn same_origin_iframe_navigating_cross_origin_dynamically_enforces_sop_on_saved_window_proxy() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}after.html"), "<script>window.secret = 'cross'; parent.postMessage('loaded', '*');</script>");
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, "<script>window.loaded = false; addEventListener('message', e => { if (e.data === 'loaded') window.loaded = true; });</script><iframe id=f></iframe>");

    // Initially about:blank is same-origin: saved reference `w` has full access.
    assert_eq!(
        tab.eval("window.w = f.contentWindow; w.sameVal = 42; w.document.body !== null && w.sameVal === 42"),
        "true"
    );
    // Navigate the same iframe cross-origin.
    tab.eval(&format!("f.src = '{WIDGET}after.html'; 0"));
    tab.wait_js("window.loaded === true");

    // The saved WindowProxy `w` is still identical to `f.contentWindow` and now enforces SOP!
    assert_eq!(tab.eval("window.w === f.contentWindow"), "true");
    assert_eq!(
        tab.eval("try { window.w.document; 'ALLOWED' } catch (e) { e.name }"),
        "SecurityError"
    );
    assert_eq!(
        tab.eval("try { window.w.secret; 'ALLOWED' } catch (e) { e.name }"),
        "SecurityError"
    );
    assert_eq!(tab.eval("f.contentDocument === null"), "true");
}

#[test]
fn sandboxed_iframe_without_allow_same_origin_is_isolated() {
    let mut tab = Tab::new(MockTransport::default(), Default::default());
    tab.load(PARENT, r#"<script>
        window.got = null;
        addEventListener('message', e => { window.got = e.data; });
    </script><iframe id=sb sandbox="allow-scripts" srcdoc="<script>
        Object.prototype.sbPwn = 'leak';
        var docErr = '';
        try { parent.document; } catch (e) { docErr = e.name; }
        parent.postMessage(origin + '|' + docErr, '*');
    </script>"></iframe>"#);
    tab.wait_js("window.got !== null");
    assert_eq!(tab.eval("window.got"), "null|SecurityError");
    assert_eq!(tab.eval("({}).sbPwn === undefined"), "true");
    assert_eq!(tab.eval("document.getElementById('sb').contentDocument === null"), "true");
    assert_eq!(
        tab.eval("try { document.getElementById('sb').contentWindow.document; 'ALLOWED' } catch (e) { e.name }"),
        "SecurityError"
    );
}

fn route_with_headers(mock: &mut MockTransport, address: &str, headers: &[(&str, &str)], body: &str) {
    let mut res = RawHttpResponse::new(200, body.as_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    for &(k, v) in headers {
        res.headers.push((k.into(), v.into()));
    }
    mock.insert("GET", &url(address), res);
}

#[test]
fn x_frame_options_and_csp_frame_ancestors_block_disallowed_embeds_without_leaking() {
    let mut mock = MockTransport::default();
    // 1. X-Frame-Options: DENY blocks even same-origin embedding.
    route_with_headers(
        &mut mock,
        &format!("{PARENT}xfo-deny.html"),
        &[("X-Frame-Options", "DENY")],
        "<p id=secret>SECRET</p><script>parent.postMessage('LEAK-DENY', '*');</script>",
    );
    // 2. X-Frame-Options: SAMEORIGIN allows same-origin, blocks cross-origin and nested cross-origin ancestor.
    route_with_headers(
        &mut mock,
        &format!("{PARENT}xfo-same.html"),
        &[("X-Frame-Options", "SAMEORIGIN")],
        "<p id=ok>same-ok</p><script>parent.postMessage('same-ran', '*');</script>",
    );
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}xfo-same-cross.html"),
        &[("X-Frame-Options", "SAMEORIGIN")],
        "<p>SECRET</p><script>parent.postMessage('LEAK-XFO-CROSS', '*');</script>",
    );
    // Nested A -> B -> A must be blocked when A sets X-Frame-Options: SAMEORIGIN (intermediate B is cross-origin).
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}middle.html"),
        &[],
        &format!("<iframe id=inner src='{PARENT}xfo-same.html' onload=\"parent.postMessage('middle-inner-loaded:' + (this.contentDocument === null), '*')\"></iframe>"),
    );
    // 3. CSP frame-ancestors 'none' blocks same-origin.
    route_with_headers(
        &mut mock,
        &format!("{PARENT}csp-none.html"),
        &[("Content-Security-Policy", "frame-ancestors 'none'")],
        "<p>SECRET</p><script>parent.postMessage('LEAK-CSP-NONE', '*');</script>",
    );
    // 4. CSP frame-ancestors overrides X-Frame-Options: DENY (CSP3 §7.7.1).
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}csp-overrides-xfo.html"),
        &[
            ("X-Frame-Options", "DENY"),
            ("Content-Security-Policy", "frame-ancestors https://parent.test"),
        ],
        "<script>parent.postMessage('csp-allowed', '*');</script>",
    );
    // 5. CSP frame-ancestors host mismatch blocks cross-origin.
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}csp-other.html"),
        &[("Content-Security-Policy", "frame-ancestors https://allowed.only.test")],
        "<script>parent.postMessage('LEAK-CSP-HOST', '*');</script>",
    );

    let mut tab = Tab::new(mock, Default::default());
    tab.load(
        PARENT,
        &format!(r#"<script>
            window.msgs = [];
            window.loadedCount = 0;
            addEventListener('message', e => msgs.push(e.data));
        </script>
        <iframe id=f_deny src='/xfo-deny.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_same src='/xfo-same.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_xfo_cross src='{WIDGET}xfo-same-cross.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_nested src='{WIDGET}middle.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_csp_none src='/csp-none.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_csp_ok src='{WIDGET}csp-overrides-xfo.html' onload='window.loadedCount++'></iframe>
        <iframe id=f_csp_bad src='{WIDGET}csp-other.html' onload='window.loadedCount++'></iframe>"#),
    );
    tab.wait_js("window.loadedCount === 7 && msgs.includes('same-ran') && msgs.includes('csp-allowed') && msgs.includes('middle-inner-loaded:true')");

    // None of the blocked frames leaked a message or exposed contentDocument!
    let msgs = tab.eval("msgs.join('|')");
    assert!(!msgs.contains("LEAK-"), "blocked iframe scripts must never execute: {msgs}");
    assert_eq!(tab.eval("f_deny.contentDocument === null"), "true", "XFO DENY installs opaque error document");
    assert_eq!(tab.eval("f_csp_none.contentDocument === null"), "true", "CSP frame-ancestors 'none' installs opaque error document");
    assert_eq!(tab.eval("f_xfo_cross.contentDocument === null"), "true");
    assert_eq!(tab.eval("f_csp_bad.contentDocument === null"), "true");
    // Same-origin allowed frame is still accessible synchronously.
    assert_eq!(tab.eval("f_same.contentDocument.getElementById('ok').textContent"), "same-ok");
}

#[test]
fn coop_coep_corp_isolation_and_shared_array_buffer_gating() {
    let mut mock = MockTransport::default();
    // Non-isolated HTTPS page: no COOP/COEP -> crossOriginIsolated=false, SharedArrayBuffer hidden.
    route_with_headers(&mut mock, &format!("{PARENT}plain.html"), &[], "<!doctype html><body></body>");
    // Partial isolation (COOP only, missing COEP) -> still not isolated.
    route_with_headers(
        &mut mock,
        &format!("{PARENT}coop-only.html"),
        &[("Cross-Origin-Opener-Policy", "same-origin")],
        "<!doctype html><body></body>",
    );
    // Plain HTTP with COOP+COEP -> non-trustworthy origin, still not isolated.
    route_with_headers(
        &mut mock,
        "http://insecure.test/page.html",
        &[
            ("Cross-Origin-Opener-Policy", "same-origin"),
            ("Cross-Origin-Embedder-Policy", "require-corp"),
        ],
        "<!doctype html><body></body>",
    );
    // Fully cross-origin isolated page (COOP: same-origin + COEP: require-corp).
    route_with_headers(
        &mut mock,
        &format!("{PARENT}isolated.html"),
        &[
            ("Cross-Origin-Opener-Policy", "same-origin"),
            ("Cross-Origin-Embedder-Policy", "require-corp"),
        ],
        &format!(r#"<!doctype html><body>
            <script>
                window.events = [];
                addEventListener('message', e => events.push(e.data));
            </script>
            <iframe id=ok_frame src='{WIDGET}isolated-child.html' onload="events.push('ok_loaded')"></iframe>
            <iframe id=no_corp_frame src='{WIDGET}no-corp-child.html' onload="events.push('blocked_loaded')"></iframe>
            <iframe id=no_coep_frame src='{WIDGET}corp-only-child.html' onload="events.push('no_coep_loaded')"></iframe>
        </body>"#),
    );
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}isolated-child.html"),
        &[
            ("Cross-Origin-Resource-Policy", "cross-origin"),
            ("Cross-Origin-Embedder-Policy", "require-corp"),
        ],
        "<script>parent.postMessage('child-coi:' + self.crossOriginIsolated + ':' + (typeof SharedArrayBuffer), '*');</script>",
    );
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}no-corp-child.html"),
        &[("Cross-Origin-Embedder-Policy", "require-corp")],
        "<script>parent.postMessage('LEAK-NO-CORP', '*');</script>",
    );
    route_with_headers(
        &mut mock,
        &format!("{WIDGET}corp-only-child.html"),
        &[("Cross-Origin-Resource-Policy", "cross-origin")],
        "<script>parent.postMessage('LEAK-NO-COEP', '*');</script>",
    );
    // Cross-origin subresources for CORP/COEP tests.
    let mut no_corp_js = RawHttpResponse::new(200, b"window.noCorpLoaded = true;");
    no_corp_js.headers = vec![("Content-Type".into(), "text/javascript".into())];
    mock.insert("GET", &url(&format!("{WIDGET}no-corp.js")), no_corp_js);

    let mut corp_ok_js = RawHttpResponse::new(200, b"window.corpOkLoaded = true;");
    corp_ok_js.headers = vec![
        ("Content-Type".into(), "text/javascript".into()),
        ("Cross-Origin-Resource-Policy".into(), "cross-origin".into()),
    ];
    mock.insert("GET", &url(&format!("{WIDGET}corp-ok.js")), corp_ok_js);

    let mut corp_same_origin = RawHttpResponse::new(200, b"secret");
    corp_same_origin.headers = vec![
        ("Content-Type".into(), "text/plain".into()),
        ("Cross-Origin-Resource-Policy".into(), "same-origin".into()),
    ];
    mock.insert("GET", &url(&format!("{WIDGET}private.txt")), corp_same_origin);

    // COEP: credentialless page strips cookies on cross-origin no-cors fetches and stays isolated!
    route_with_headers(
        &mut mock,
        &format!("{PARENT}credentialless.html"),
        &[
            ("Cross-Origin-Opener-Policy", "same-origin"),
            ("Cross-Origin-Embedder-Policy", "credentialless"),
        ],
        "<!doctype html><body></body>",
    );
    let mut cred_res = RawHttpResponse::new(200, b"ok");
    cred_res.headers = vec![("Content-Type".into(), "text/plain".into())];
    mock.insert("GET", &url(&format!("{WIDGET}nocorp-cred.txt")), cred_res);

    let mut tab = Tab::with_cookies(mock, &[(WIDGET, "sid=secret; Path=/; Secure; SameSite=None")]);

    // A. Non-isolated page: crossOriginIsolated=false, SharedArrayBuffer undefined (even in ShadowRealm),
    //    and explicit CORP: same-origin still blocks cross-origin no-cors fetch!
    tab.send(PageCommand::Navigate { url: format!("{PARENT}plain.html") });
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert_eq!(
        tab.eval("[self.crossOriginIsolated, typeof SharedArrayBuffer, new ShadowRealm().evaluate('typeof SharedArrayBuffer')].join()"),
        "false,undefined,undefined"
    );
    tab.eval(&format!("window.corpBlock = null; fetch('{WIDGET}private.txt', {{mode:'no-cors'}}).then(() => corpBlock = 'ALLOWED', () => corpBlock = 'BLOCKED'); 0"));
    tab.wait_js("window.corpBlock !== null");
    assert_eq!(tab.eval("window.corpBlock"), "BLOCKED", "explicit CORP: same-origin blocks cross-origin no-cors even without COEP");

    // B. COOP only (no COEP) and plain HTTP: still not crossOriginIsolated.
    for addr in [format!("{PARENT}coop-only.html"), "http://insecure.test/page.html".into()] {
        tab.send(PageCommand::Navigate { url: addr.clone() });
        tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        assert_eq!(tab.eval("self.crossOriginIsolated + ',' + typeof SharedArrayBuffer"), "false,undefined", "{addr}");
    }

    // C. Fully isolated page (COOP: same-origin + COEP: require-corp).
    tab.send(PageCommand::Navigate { url: format!("{PARENT}isolated.html") });
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    tab.wait_js("events.includes('ok_loaded') && events.includes('blocked_loaded') && events.includes('no_coep_loaded') && events.includes('child-coi:true:function')");
    assert_eq!(
        tab.eval("[self.crossOriginIsolated, typeof SharedArrayBuffer, new SharedArrayBuffer(16).byteLength].join()"),
        "true,function,16"
    );
    let evs = tab.eval("events.join('|')");
    assert!(!evs.contains("LEAK-"), "iframes violating COEP/CORP must never execute: {evs}");

    // Subresources under COEP: require-corp: missing CORP is blocked, CORP: cross-origin succeeds.
    tab.eval(&format!(r#"
        window.sub = {{}};
        fetch('{WIDGET}no-corp.js', {{mode:'no-cors'}}).then(() => sub.noCorp = 'ALLOWED', () => sub.noCorp = 'BLOCKED');
        fetch('{WIDGET}corp-ok.js', {{mode:'no-cors'}}).then(() => sub.corpOk = 'ALLOWED', () => sub.corpOk = 'BLOCKED');
        0
    "#));
    tab.wait_js("sub.noCorp !== undefined && sub.corpOk !== undefined");
    assert_eq!(tab.eval("sub.noCorp + ',' + sub.corpOk"), "BLOCKED,ALLOWED");

    // D. COEP: credentialless: crossOriginIsolated=true, no-cors subresource without CORP succeeds WITHOUT sending cookies.
    tab.send(PageCommand::Navigate { url: format!("{PARENT}credentialless.html") });
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert_eq!(tab.eval("self.crossOriginIsolated + ',' + typeof SharedArrayBuffer"), "true,function");
    tab.eval(&format!("window.cl = null; fetch('{WIDGET}nocorp-cred.txt', {{mode:'no-cors', credentials:'include'}}).then(() => cl = 'ALLOWED', () => cl = 'BLOCKED'); 0"));
    tab.wait_js("window.cl !== null");
    assert_eq!(tab.eval("window.cl"), "ALLOWED");
    let reqs = tab.requests("/nocorp-cred.txt");
    let req = reqs.last().expect("credentialless fetch recorded");
    assert_eq!(header(req, "cookie"), None, "COEP: credentialless must strip cookies on cross-origin no-cors requests");
}

#[test]
fn same_site_different_origin_and_sandboxed_same_url_enforce_strict_sop() {
    use makepad_web_runtime::SiteKey;
    const APP: &str = "https://app.example.test/";
    const SUB: &str = "https://sub.example.test/";
    // Prove both URLs share the same SiteKey (same registrable site) yet are different origins.
    assert_eq!(SiteKey::from_url(APP), SiteKey::from_url(SUB));
    assert!(!url(APP).origin().same_origin(&url(SUB).origin()));

    let mut mock = MockTransport::default();
    let probe = r#"<script>
        Object.prototype.leakMarker = 'from-child';
        Document.prototype.leakDoc = 'from-child';
        function errOf(fn) { try { fn(); return 'ALLOWED'; } catch (e) { return e && e.name ? e.name : String(e); } }
        parent.postMessage({
            tag: location.hostname + ':' + origin,
            doc: errOf(() => parent.document),
            storage: errOf(() => parent.localStorage),
            name: errOf(() => parent.name),
            href: errOf(() => parent.location.href),
            noParentProto: ({}).parentOwn === undefined
        }, '*');
    </script>"#;
    html(&mut mock, &format!("{SUB}child.html"), probe);
    html(&mut mock, &format!("{APP}same-sandboxed.html"), probe);

    let mut tab = Tab::new(mock, Default::default());
    tab.load(APP, &format!(r#"<script>
        Object.prototype.parentOwn = 'parent';
        window.reports = {{}};
        addEventListener('message', e => {{
            if (e.data && e.data.tag) window.reports[e.data.tag] = e.data;
        }});
    </script>
    <iframe id="sub" src="{SUB}child.html"></iframe>
    <iframe id="sb" sandbox="allow-scripts" src="{APP}same-sandboxed.html"></iframe>"#));
    tab.wait_js("Object.keys(window.reports).length === 2");

    // 1. Same-site, different-origin iframe (`sub.example.test` inside `app.example.test`):
    //    shared SiteKey MUST NEVER grant DOM or intrinsic access.
    assert_eq!(
        tab.eval("(() => { const r = reports['sub.example.test:https://sub.example.test']; return [r.doc, r.storage, r.name, r.href, r.noParentProto].join('|'); })()"),
        "SecurityError|SecurityError|SecurityError|SecurityError|true"
    );
    // 2. Sandboxed same-URL iframe without `allow-same-origin` (opaque origin):
    //    same URL & SiteKey MUST NEVER grant DOM or intrinsic access.
    assert_eq!(
        tab.eval("(() => { const r = reports['app.example.test:null']; return [r.doc, r.storage, r.name, r.href, r.noParentProto].join('|'); })()"),
        "SecurityError|SecurityError|SecurityError|SecurityError|true"
    );
    // 3. Parent -> both iframes are blocked and parent intrinsics are untainted.
    assert_eq!(
        tab.eval(r#"(() => {
            const errOf = fn => { try { fn(); return 'ALLOWED'; } catch (e) { return e && e.name ? e.name : String(e); } };
            return [
                sub.contentDocument === null,
                sb.contentDocument === null,
                errOf(() => sub.contentWindow.document),
                errOf(() => sub.contentWindow.location.href),
                errOf(() => sb.contentWindow.document),
                errOf(() => sb.contentWindow.location.href),
                ({}).leakMarker === undefined,
                document.leakDoc === undefined
            ].join('|');
        })()"#),
        "true|true|SecurityError|SecurityError|SecurityError|SecurityError|true|true"
    );
}

#[test]
fn iframe_preserves_window_constructor_prototypes_and_isolated_navigator() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}xo.html"), r#"<script>
        try {
            parent.postMessage('xo:' + (typeof navigator.userAgent) + ':' + navigator.platform + ':' + Array.isArray(navigator.languages), '*');
        } catch (e) {
            parent.postMessage('xo-err:' + e.name + ':' + e.message, '*');
        }
    </script>"#);
    html(&mut mock, &format!("{PARENT}so.html"), r#"<title>ChildDoc</title><script>
        function childReadTitle() { return document.title + ':' + (this === window); }
        var inst = new parent.ShadowRoot();
        parent.soReport = [
            parent.ShadowRoot === parent.ShadowRoot,
            parent.ShadowRoot.tag,
            parent.ShadowRoot.prototype.Aa(),
            inst instanceof parent.ShadowRoot,
            inst.Aa(),
            parent.parentReadTitle()
        ].join('|');
    </script>"#);
    let mut tab = Tab::new(mock, Default::default());
    tab.load(PARENT, &format!(r#"<title>ParentDoc</title><script>
        function CustomSR() {{ this.ok = true; }}
        CustomSR.prototype.Aa = function() {{ return 42; }};
        CustomSR.tag = 'intact';
        window.ShadowRoot = CustomSR;
        window.origSR = CustomSR;
        function parentReadTitle() {{ return document.title + ':' + (this === window); }}
        window.got = [];
        addEventListener('message', function(e) {{ got.push(e.data); }});
    </script>
    <iframe id="xo" src="{WIDGET}xo.html"></iframe>
    <iframe id="so" src="{PARENT}so.html"></iframe>"#));
    tab.wait_js("got.length === 1 && typeof window.soReport === 'string'");

    // Loading cross-origin and same-origin iframes MUST NOT overwrite top-level constructors or `.prototype`.
    assert_eq!(
        tab.eval("[window.ShadowRoot === window.origSR, ShadowRoot.tag, (new ShadowRoot()).Aa()].join('|')"),
        "true|intact|42"
    );
    // Cross-origin isolated iframe reads `navigator.*` getters without `Illegal invocation`.
    assert_eq!(tab.eval("got[0] === 'xo:string:' + navigator.platform + ':true'"), "true");
    // Same-origin cross-frame Proxy preserves `.prototype`, statics, `instanceof`, `===`, and target realm.
    assert_eq!(tab.eval("window.soReport"), "true|intact|42|true|42|ParentDoc:true");
    assert_eq!(tab.eval("so.contentWindow.childReadTitle()"), "ChildDoc:true");
    assert_eq!(tab.eval("so.contentWindow.childReadTitle === so.contentWindow.childReadTitle"), "true");
    assert_eq!(tab.page.stats().js_errors, 0);
}

#[test]
fn pending_navigation_skips_spurious_script_load_error() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{PARENT}start.html"), "<script>location.replace('/dest.html');</script><script src='/late.js'></script>");
    html(&mut mock, &format!("{PARENT}dest.html"), "<title>Done</title><p>ok</p>");
    js(&mut mock, &format!("{PARENT}late.js"), "window.lateRan = true;");
    let mut tab = Tab::new(mock, Default::default());
    let mut events = tab.send(PageCommand::Navigate { url: format!("{PARENT}start.html") });
    let deadline = Instant::now() + WAIT;
    loop {
        events.extend(tab.page.tick(true, &mut FixedTextMeasurer));
        if tab.eval("document.title") == "Done" { break; }
        assert!(Instant::now() < deadline, "timed out waiting for redirect");
        let _ = tab.wake.recv_timeout(Duration::from_millis(5));
    }
    let bad_errors: Vec<_> = events.iter().filter_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Console { level: 3, message }) => Some(message.as_str()),
        _ => None,
    }).collect();
    assert!(bad_errors.is_empty(), "aborted script on navigating document must not log errors: {bad_errors:?}");
    #[cfg(target_pointer_width = "64")]
    assert!(RuntimeConfig::default().max_js_heap_bytes >= (2 << 30), "64-bit desktop JS heap default is at least 2 GiB");
}
