#![forbid(unsafe_code)]
//! Child browsing contexts as embedded widgets use them: `window.name`, the frame's own origin,
//! secure context and storage, callbacks that run in the frame's realm, subresources made by
//! the frame's document, `defer`/`async` frame scripts, and failure diagnostics.

use makepad_web_net::{diag, MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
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

struct Network(Arc<MockTransport>);
impl NetTransport for Network {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

struct Tab {
    page: PageSession,
    mock: Arc<MockTransport>,
    wake: mpsc::Receiver<()>,
}

impl Tab {
    fn new(mock: MockTransport, config: RuntimeConfig) -> Self {
        let mock = Arc::new(mock);
        let (tx, wake) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = tx.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 600.), config, Network(mock.clone()));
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
    assert_eq!(tab.eval("document.querySelector('iframe').contentWindow.name"), "updated", "the frame keeps its own name");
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
fn iframe_subresources_use_iframe_origin_referrer_and_cookies() {
    let mut mock = MockTransport::default();
    html(&mut mock, &format!("{WIDGET}frame.html"), "<link rel=stylesheet href='/s.css'><script src='/app.js'></script>
        <img src='/i.png'><script>var s = document.createElement('script'); s.src = '/dyn.js'; document.head.appendChild(s);</script>");
    route(&mut mock, "GET", &format!("{WIDGET}s.css"), 200, "text/css", "body{margin:0}");
    route(&mut mock, "GET", &format!("{WIDGET}i.png"), 200, "image/png", "x");
    js(&mut mock, &format!("{WIDGET}app.js"), "void 0");
    js(&mut mock, &format!("{WIDGET}dyn.js"), "parent.dynDone = true");
    let mut tab = Tab::with_cookies(mock, &[(WIDGET, "wid=1; Path=/; Secure; SameSite=None"), (PARENT, "pid=1; Path=/")]);
    tab.load(PARENT, &format!("<iframe src='{WIDGET}frame.html'></iframe>"));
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
