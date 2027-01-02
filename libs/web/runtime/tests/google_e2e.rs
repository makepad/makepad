#![forbid(unsafe_code)]
//! The browser end to end against a mock network, the way a search home page uses it: iframe
//! navigations with `Sec-Fetch-Dest: iframe` and SameSite cookie rules, per-document
//! `document.cookie` (and its refusal in an opaque origin), responsive iframes sized to their
//! content (`frame-sizing`), tree-counting functions after DOM changes, computed values of the
//! newer properties, and a full home page -> autocomplete -> search -> results flow.

use makepad_web_net::{HttpProtocol, MockTransport, NetError, NetLimits, NetTiming, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{FaviconImage, OriginStorage, PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const HOME: &str = "https://www.google.com/";
const HTML: &str = "text/html; charset=utf-8";
/// How long a page may take to get where a test waits for it, on a JIT that compiles it meanwhile.
const WAIT: Duration = Duration::from_secs(20);

/// A site and the network timing its responses report. Such a response takes some real time too:
/// a resource entry's duration is the time between its request and its response, in clock steps
/// of 125 µs, and zero when both fall in one.
struct Site(Arc<MockTransport>, Option<NetTiming>);
impl NetTransport for Site {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(request, limits)
    }
    fn round_trip_timed(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        match self.1 {
            Some(timing) => {
                std::thread::sleep(Duration::from_millis(1));
                Ok((self.round_trip(request, limits)?, timing))
            }
            None => self.0.round_trip_timed(request, limits),
        }
    }
}

/// `(absolute url, headers, body)`; every route answers `200`.
type Route<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

struct Tab {
    mock: Arc<MockTransport>,
    page: PageSession,
    events: Vec<RuntimeEvent>,
}

fn routes_mock(routes: &[Route<'_>]) -> MockTransport {
    let mut mock = MockTransport::default();
    for &(url, headers, body) in routes {
        let mut response = RawHttpResponse::new(200, body.as_bytes());
        response.headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        mock.insert("GET", &Url::parse(url).unwrap(), response);
    }
    mock
}

fn tab(routes: &[Route<'_>], jar: &Arc<SharedCookieJar>) -> Tab {
    let config = RuntimeConfig { shared_cookies: Some(jar.clone()), ..RuntimeConfig::default() };
    mock_tab(routes_mock(routes), config, None)
}

fn mock_tab(mock: MockTransport, config: RuntimeConfig, timing: Option<NetTiming>) -> Tab {
    let mock = Arc::new(mock);
    let site = Site(mock.clone(), timing);
    let page = if timing.is_some() {
        PageSession::with_buffered_transport(Size::new(800., 600.), config, site)
    } else {
        PageSession::with_transport(Size::new(800., 600.), config, site)
    };
    Tab { mock, page, events: Vec::new() }
}

impl Tab {
    fn command(&mut self, command: PageCommand) -> Option<String> {
        let mut result = None;
        for event in self.page.handle_command(command, &mut FixedTextMeasurer) {
            match event {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}");
                    result = Some(value);
                }
                other => self.events.push(other),
            }
        }
        result
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).expect("an eval result")
    }
    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.events.extend(events);
    }
    fn go(&mut self, url: &str) {
        self.command(PageCommand::Navigate { url: url.into() });
        self.idle();
    }
    fn load(&mut self, html: &str) {
        self.command(PageCommand::LoadHtml { base_url: HOME.into(), html: html.into() });
        self.idle();
    }
    /// Polls until `expression` is true in the top-level realm.
    fn until(&mut self, expression: &str) {
        let deadline = Instant::now() + WAIT;
        while self.eval(expression) != "true" {
            assert!(Instant::now() < deadline, "timed out waiting for {expression}");
            self.idle();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn input(&mut self, input: WebInputEvent) {
        self.command(PageCommand::Input(input));
    }
    fn key(&mut self, key: &str) {
        let key = key.to_string();
        self.input(WebInputEvent::KeyDown { key: key.clone(), code: String::new(), shift: false, ctrl: false, alt: false, meta: false });
        self.input(WebInputEvent::KeyUp { key, code: String::new(), shift: false, ctrl: false, alt: false, meta: false });
    }
    /// Polls until the session reports a site icon (icon loads never hold `poll_until_idle`).
    fn favicon(&mut self) -> FaviconImage {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(image) = self.events.iter().rev().find_map(|e| match e {
                RuntimeEvent::FaviconChanged(Some(image)) => Some(image.clone()),
                _ => None,
            }) {
                return image;
            }
            assert!(Instant::now() < deadline, "timed out waiting for a favicon");
            std::thread::sleep(Duration::from_millis(5));
            let events = self.page.poll(&mut FixedTextMeasurer);
            self.events.extend(events);
        }
    }
    /// How many requests went to `url`.
    fn requests_to(&self, url: &str) -> usize {
        self.mock.requests().iter().filter(|r| r.url.to_string() == url).count()
    }
    /// The last request sent to `url` (scheme, host, path and query).
    fn request(&self, url: &str) -> RawHttpRequest {
        let url = Url::parse(url).unwrap().to_string();
        self.mock.requests().into_iter().rev().find(|r| r.url.to_string() == url).unwrap_or_else(|| panic!("no request to {url}"))
    }
}

fn header<'a>(request: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn iframe_fetch_sends_iframe_destination_and_samesite_cookies() {
    let embed = "https://widgets.other.test/embed";
    let jar = Arc::new(SharedCookieJar::in_memory());
    for cookie in ["lax=1; Secure; SameSite=Lax", "none=1; Secure; SameSite=None", "strict=1; Secure; SameSite=Strict"] {
        assert!(jar.lock().unwrap().set_cookie(&Url::parse(embed).unwrap(), cookie));
    }
    let mut tab = tab(&[
        (HOME, &[("Content-Type", HTML), ("Set-Cookie", "top=1; Path=/; Secure")],
            "<iframe src='https://widgets.other.test/embed'></iframe><iframe src='/sub/frame'></iframe>\
             <iframe sandbox='allow-scripts' src='/sandboxed'></iframe>\
             <script>var got = []; addEventListener('message', e => got.push(e.data))</script>"),
        (embed, &[("Content-Type", HTML), ("Set-Cookie", "framelax=1; Secure; SameSite=Lax"),
            ("Set-Cookie", "framenone=1; Secure; SameSite=None")], "<p>widget"),
        ("https://www.google.com/sub/frame", &[("Content-Type", HTML), ("Set-Cookie", "deep=1; Path=/sub; Secure")],
            "<script>parent.postMessage('sub:' + document.cookie, '*')</script>"),
        ("https://www.google.com/sandboxed", &[("Content-Type", HTML)],
            "<script>var r; try { r = 'read:' + document.cookie } catch (e) { r = e.name } parent.postMessage(r, '*')</script>"),
    ], &jar);
    tab.go(HOME);
    tab.until("got.length === 2");
    let sent = tab.request(embed);
    for (name, value) in [
        ("sec-fetch-dest", "iframe"), ("sec-fetch-mode", "navigate"), ("sec-fetch-site", "cross-site"),
        ("referer", HOME), ("cookie", "none=1"),
    ] {
        assert_eq!(header(&sent, name), Some(value), "cross-site iframe request {name}");
    }
    assert_eq!(header(&sent, "upgrade-insecure-requests"), Some("1"), "Chrome asks every document load to upgrade, a frame's too");
    assert_eq!(header(&sent, "sec-fetch-user"), None, "a frame load is never the user's own navigation");
    let sub = tab.request("https://www.google.com/sub/frame");
    assert_eq!((header(&sub, "sec-fetch-dest"), header(&sub, "sec-fetch-site")), (Some("iframe"), Some("same-origin")));
    let stored = jar.lock().unwrap().cookie_header(&Url::parse(embed).unwrap());
    assert!(stored.contains("framenone=1") && !stored.contains("framelax"), "a cross-site frame stores SameSite=None only: {stored}");
    assert_eq!(tab.eval("got.slice().sort().join('|')"), "SecurityError|sub:deep=1; top=1",
        "document.cookie reads the frame's own URL; a sandboxed (opaque) document is refused");
    assert_eq!(tab.eval("document.cookie"), "top=1", "the parent document's cookies leave out the frame's path");
}

#[test]
fn responsive_iframe_frame_sizing_resizes_to_child_content() {
    let child = |allow: &str| format!("<head><style>*{{margin:0}}</style><meta name='responsive-embedded-sizing' content='{allow}'></head>\
        <div style='width:100px;height:400px'></div>");
    let (opted, cross, denied) = (child("allow-origins=*"), child("allow-origins=https://www.google.com"), child("allow-origins=https://elsewhere.test"));
    let jar = Arc::new(SharedCookieJar::in_memory());
    let mut tab = tab(&[
        ("https://www.google.com/child", &[("Content-Type", HTML)], &opted),
        ("https://www.google.com/plain", &[("Content-Type", HTML)], "<style>*{margin:0}</style><div style='height:400px'></div>"),
        ("https://widgets.other.test/sized", &[("Content-Type", HTML)], &cross),
        ("https://widgets.other.test/denied", &[("Content-Type", HTML)], &denied),
    ], &jar);
    tab.load("<style>iframe{border:0;display:block;frame-sizing:content-height}</style>\
        <iframe id=a src=/child></iframe><iframe id=b src=/plain></iframe>\
        <iframe id=c src='https://widgets.other.test/sized'></iframe><iframe id=d src='https://widgets.other.test/denied'></iframe>");
    tab.until("a.offsetHeight === 400");
    assert_eq!(tab.eval("[a.offsetWidth, b.offsetHeight, c.offsetHeight, d.offsetHeight].join()"), "300,150,400,150",
        "only documents whose allow-origins admit the embedder are sized; the width keeps its 300px");
    tab.eval("a.contentDocument.querySelector('div').style.height = '520px'");
    tab.idle();
    assert_eq!(tab.eval("a.offsetHeight"), "400", "child mutations require a resize request");
    tab.eval("a.contentWindow.requestResize()");
    tab.until("a.offsetHeight === 520");
    tab.eval("a.contentDocument.querySelector('meta').remove()");
    tab.idle();
    assert_eq!(tab.eval("a.offsetHeight"), "520", "removing the meta preserves opt-in");
    tab.eval("a.style.frameSizing = 'auto'; var m = b.contentDocument.createElement('meta'); m.name = 'responsive-embedded-sizing'; \
        m.setAttribute('content', 'allow-origins=*'); b.contentDocument.head.append(m)");
    assert_eq!(tab.eval("try { b.contentWindow.requestResize(); 'ok' } catch (e) { e.name }"), "NotAllowedError");
    tab.idle();
    assert_eq!(tab.eval("b.offsetHeight"), "150", "post-body meta cannot opt in");
    assert_eq!(tab.eval("a.offsetHeight + ',' + getComputedStyle(b).frameSizing"), "150,content-height");
}

#[test]
fn sibling_index_updates_on_dom_insert_and_remove() {
    let jar = Arc::new(SharedCookieJar::in_memory());
    let mut tab = tab(&[], &jar);
    tab.load("<style>:root{font-size:16px;line-height:20px} li{width:calc(sibling-index() * 10px);height:calc(sibling-count() * 1px)}\
        #r{width:10rem;height:2rlh}</style><ul id=list><li id=a></li><li id=b></li></ul><div id=r></div>");
    let probe = "var s = getComputedStyle(b); s.width + ' ' + s.height";
    assert_eq!(tab.eval(probe), "20px 2px");
    tab.eval("list.insertBefore(document.createElement('li'), a)");
    assert_eq!(tab.eval(probe), "30px 3px", "an earlier sibling moves the index and the count");
    tab.eval("list.firstChild.remove(); a.remove()");
    assert_eq!(tab.eval(probe), "10px 1px", "removing siblings counts down");
    tab.eval("list.append(document.createElement('li'), document.createElement('li'))");
    assert_eq!(tab.eval(probe), "10px 3px", "later siblings change only the count");
    assert_eq!(tab.eval("var s = getComputedStyle(r); s.width + ' ' + s.height"), "160px 40px");
    tab.eval("document.documentElement.style.fontSize = '20px'; document.documentElement.style.lineHeight = '30px'");
    assert_eq!(tab.eval("var s = getComputedStyle(r); s.width + ' ' + s.height"), "200px 60px", "rem and rlh follow the root");
}

#[test]
fn computed_style_exposes_sizing_and_text_properties() {
    // `calc-size()`'s resolved width needs layout support for it; only its serialization is checked.
    let jar = Arc::new(SharedCookieJar::in_memory());
    let mut tab = tab(&[], &jar);
    tab.load("<div id=t style='interpolate-size:allow-keywords;frame-sizing:content-width;text-autospace:no-autospace;\
        scrollbar-gutter:stable both-edges;display:flex;flex-wrap:balance;width:calc-size(auto, size + 10px)'></div>");
    let got = tab.eval("var s = getComputedStyle(t); [s.interpolateSize, s.frameSizing, s.textAutospace, s.scrollbarGutter, \
        s.flexWrap, s.getPropertyValue('interpolate-size')].join('|')");
    assert_eq!(got, "allow-keywords|content-width|no-autospace|stable both-edges|balance|allow-keywords");
    assert_eq!(tab.eval("t.style.width"), "calc-size(auto, 10px + size)", "the specified calc-size(), in canonical order");
}

#[test]
fn google_homepage_and_search_flow_full_fidelity() {
    let home = "<!doctype html><html><head><title>Google</title><style>body{margin:0}textarea{display:block;width:400px;height:40px}\
        #sb li{height:20px}iframe{border:0;width:300px;height:100px}</style></head><body>\
        <svg id=logo width=272 height=92 viewBox='0 0 272 92'><path fill='#4285F4' d='M0 0h20v20H0z'/></svg>\
        <form id=f action=/search><input type=hidden name=sca_esv value=abc><textarea id=q name=q></textarea>\
        <input type=submit name=btnK value='Google Search'><input type=submit name=btnI value=\"I'm Feeling Lucky\"></form>\
        <ul id=sb></ul><iframe id=apps src='https://ogs.google.com/widget/app'></iframe>\
        <script>var log = [];\
        addEventListener('message', e => { if (e.origin === 'https://ogs.google.com') log.push('apps:' + e.data) });\
        q.addEventListener('input', () => fetch('/complete/search?q=' + encodeURIComponent(q.value)).then(r => r.json()).then(j => {\
          sb.textContent = ''; for (const s of j[1]) { const li = document.createElement('li'); li.textContent = s; sb.appendChild(li) }\
          log.push('suggest:' + j[1].length) }));\
        q.addEventListener('keydown', e => { if (e.key === 'Enter') { e.preventDefault(); f.requestSubmit(f.elements.btnK) } });\
        </script></body></html>";
    let results = "<title>rust - Google Search</title><style>body{margin:0}a{display:block;width:200px;height:20px}</style>\
        <a id=r1 href='https://www.example.org/' target=_blank>Result</a>";
    let search = "https://www.google.com/search?sca_esv=abc&q=rust&btnK=Google+Search";
    let jar = Arc::new(SharedCookieJar::in_memory());
    let mut tab = tab(&[
        (HOME, &[("Content-Type", HTML), ("Set-Cookie", "NID=511; Domain=.google.com; Path=/; Secure; HttpOnly; SameSite=None"),
            ("Set-Cookie", "AEC=x; Domain=.google.com; Path=/; Secure; SameSite=Lax")], home),
        ("https://ogs.google.com/widget/app", &[("Content-Type", HTML)],
            "<script>parent.postMessage('ready:' + document.cookie, 'https://www.google.com')</script>"),
        ("https://www.google.com/complete/search?q=rust", &[("Content-Type", "application/json")], "[\"rust\",[\"rust\",\"rust lang\",\"rust book\"]]"),
        (search, &[("Content-Type", HTML), ("Set-Cookie", "SRCH=1; Path=/; Secure")], results),
    ], &jar);
    tab.go(HOME);
    assert_eq!(tab.eval("document.title + '|' + logo.getBoundingClientRect().width + '|' + f.elements.length"), "Google|272|4");
    tab.until("log.includes('apps:ready:AEC=x')");
    let apps = tab.request("https://ogs.google.com/widget/app");
    assert_eq!((header(&apps, "sec-fetch-dest"), header(&apps, "sec-fetch-site"), header(&apps, "cookie")),
        (Some("iframe"), Some("same-site"), Some("NID=511; AEC=x")), "the Apps iframe: same-site, Lax cookies included");

    tab.eval("q.focus()");
    tab.input(WebInputEvent::TextInput { text: "rust".into() });
    tab.until("log.includes('suggest:3') && sb.children.length === 3");
    let complete = tab.request("https://www.google.com/complete/search?q=rust");
    for (name, value) in [("sec-fetch-dest", "empty"), ("sec-fetch-mode", "cors"), ("sec-fetch-site", "same-origin"),
        ("cookie", "NID=511; AEC=x"), ("referer", HOME)] {
        assert_eq!(header(&complete, name), Some(value), "autocomplete fetch {name}");
    }
    assert_eq!(tab.eval("sb.children[1].textContent + '|' + q.value + '|' + document.activeElement.id"), "rust lang|rust|q");

    tab.key("Enter");
    tab.idle();
    assert_eq!(tab.page.url(), search, "hidden input, textarea and the submitter, in tree order");
    assert_eq!(tab.page.title(), "rust - Google Search");
    let sent = tab.request(search);
    for (name, value) in [("referer", HOME), ("sec-fetch-site", "same-origin"), ("sec-fetch-dest", "document"), ("cookie", "NID=511; AEC=x")] {
        assert_eq!(header(&sent, name), Some(value), "search navigation {name}");
    }

    tab.events.clear();
    tab.input(WebInputEvent::MouseDown { x: 10., y: 10., button: 0, clicks: 1 });
    tab.input(WebInputEvent::MouseUp { x: 10., y: 10., button: 0 });
    let opened: Vec<(String, bool)> = tab.events.iter().filter_map(|e| match e {
        RuntimeEvent::OpenUrl { url, new_tab, .. } => Some((url.clone(), *new_tab)),
        _ => None,
    }).collect();
    assert_eq!(opened, vec![("https://www.example.org/".to_string(), true)], "a target=_blank result opens a new tab");
    assert_eq!(tab.page.url(), search, "and the results page stays");

    tab.go(HOME);
    assert_eq!(header(&tab.request(HOME), "cookie"), Some("NID=511; AEC=x; SRCH=1"), "cookies persist across navigations");
    assert_eq!(tab.eval("document.cookie"), "AEC=x; SRCH=1", "HttpOnly stays out of script");
}

fn timing(protocol: HttpProtocol) -> NetTiming {
    NetTiming { dns_us: 5_000, tcp_us: 10_000, tls_us: 20_000, ttfb_us: 35_000, download_us: 12_000,
        total_us: 82_000, transfer_bytes: 1234, protocol, ..NetTiming::default() }
}

#[test]
fn perf_navigation_timing_available_during_loading_with_real_net_timing_and_h2_h3_protocol() {
    let html = r#"<script>
        var early = performance.getEntriesByType('navigation')[0];
        var earlyNow = performance.now();
        var state = document.readyState, response = performance.timing.responseStart, deliveries = [];
        new PerformanceObserver(l => deliveries.push(...l.getEntries())).observe({type:'navigation', buffered:true});
    </script>"#;
    for (protocol, name) in [(HttpProtocol::Http2, "h2"), (HttpProtocol::Http3, "h3")] {
        let mock = routes_mock(&[(HOME, &[("Content-Type", HTML)], html)]);
        let mut tab = mock_tab(mock, RuntimeConfig::default(), Some(timing(protocol)));
        tab.go(HOME);
        assert_eq!(tab.eval("state + '|' + early.nextHopProtocol + '|' + early.deliveryType"), format!("loading|{name}|"));
        assert_eq!(tab.eval("earlyNow >= early.responseEnd && early.requestStart > 0 && early.responseStart > early.requestStart && early.responseEnd >= early.responseStart &&
            Math.abs(early.responseStart + performance.timeOrigin - response) <= 1"), "true");
        assert_eq!(tab.eval("[early.transferSize, early.decodedBodySize, early.encodedBodySize, early.responseStatus].join()"),
            format!("1234,{0},{0},200", html.len()));
        assert_eq!(tab.eval("[early.domInteractive, early.loadEventEnd, early.duration].join()"), "0,0,0");
        assert_eq!(tab.eval("var allNav = performance.getEntriesByType('navigation'), n = allNav[0];
            allNav.length === 1 && n.domInteractive >= n.responseEnd && n.loadEventEnd >= n.domComplete && n.duration === n.loadEventEnd"), "true");
        tab.until("deliveries.length === 1");
        assert_eq!(tab.eval("deliveries[0].loadEventEnd === n.loadEventEnd"), "true");
    }
}

#[test]
fn perf_navigation_type_reload_back_forward_and_legacy_navigation_api() {
    let second = "https://www.google.com/b";
    let mut mock = routes_mock(&[(HOME, &[("Content-Type", HTML)], "A"), (second, &[("Content-Type", HTML)], "B")]);
    for (from, to) in [("https://www.google.com/start", "/hop"), ("https://www.google.com/hop", "/b")] {
        let mut response = RawHttpResponse::new(302, Vec::new());
        response.headers.push(("Location".into(), to.into()));
        mock.insert("GET", &Url::parse(from).unwrap(), response);
    }
    let mut tab = mock_tab(mock, RuntimeConfig::default(), None);
    tab.go(HOME);
    assert_eq!(tab.eval("[PerformanceNavigation.TYPE_NAVIGATE, PerformanceNavigation.TYPE_RELOAD,
        PerformanceNavigation.TYPE_BACK_FORWARD, PerformanceNavigation.TYPE_RESERVED, performance.navigation === performance.navigation].join()"),
        "0,1,2,255,true");
    assert_eq!(tab.eval("var d = Object.getOwnPropertyDescriptor(PerformanceNavigation.prototype, 'TYPE_RELOAD');
        [d.value,d.enumerable,d.writable,d.configurable].join()"), "1,true,false,false");
    let types = "[performance.getEntriesByType('navigation')[0].type, performance.navigation.type, performance.navigation.toJSON().type].join()";
    assert_eq!(tab.eval(types), "navigate,0,0");
    tab.go(second);
    for (cmd, want, url) in [(PageCommand::Reload, "reload,1,1", second), (PageCommand::Back, "back_forward,2,2", HOME),
        (PageCommand::Forward, "back_forward,2,2", second)] {
        tab.command(cmd);
        tab.idle();
        assert_eq!(tab.page.url(), url);
        assert_eq!(tab.eval(types), want);
    }
    tab.go("https://www.google.com/start");
    assert_eq!(tab.eval("[performance.getEntriesByType('navigation')[0].name === location.href,
        performance.getEntriesByType('navigation')[0].redirectCount, performance.navigation.redirectCount,
        performance.navigation.toJSON().redirectCount].join()"), "true,2,2,2");
}

#[test]
fn perf_resource_timing_covers_fetch_xhr_css_img_script_with_tao_and_protocol() {
    let html = r#"<script>
        var seen = [];
        function count(u) { return performance.getEntriesByName(u, 'resource').length }
        var a = 'https://cdn.test/a.js', b = 'https://cdn.test/b.js';
    </script><link rel="stylesheet" href="/style"><img src="/pic">
    <script src="https://cdn.test/a.js"></script><script src="https://cdn.test/b.js"></script>
    <script>
        fetch('/f').then(() => seen.push(count('https://www.google.com/f')));
        var xhr = new XMLHttpRequest();
        xhr.open('GET','/x'); xhr.onload = () => seen.push(count('https://www.google.com/x')); xhr.send();
    </script>"#;
    let mock = routes_mock(&[(HOME, &[("Content-Type", HTML)], html),
        ("https://www.google.com/style", &[("Content-Type", "text/css")], "img{width:3px}"),
        ("https://www.google.com/pic", &[("Content-Type", "image/svg+xml")], "<svg xmlns='http://www.w3.org/2000/svg' width='3' height='3'/>"),
        ("https://www.google.com/f", &[], "f"), ("https://www.google.com/x", &[], "x"),
        ("https://cdn.test/a.js", &[("Content-Type", "text/javascript")], "seen.push(count(a));"),
        ("https://cdn.test/b.js", &[("Content-Type", "text/javascript"), ("Timing-Allow-Origin", "*")], "seen.push(count(b));")]);
    let mut tab = mock_tab(mock, RuntimeConfig::default(), Some(timing(HttpProtocol::Http3)));
    tab.go(HOME);
    tab.until("seen.length === 4");
    assert_eq!(tab.eval("seen.join()"), "1,1,1,1", "script and request callbacks see their own entry");
    for (url, kind, allowed) in [("https://www.google.com/style", "link", true), ("https://www.google.com/pic", "img", true),
        ("https://www.google.com/f", "fetch", true), ("https://www.google.com/x", "xmlhttprequest", true),
        ("https://cdn.test/a.js", "script", false), ("https://cdn.test/b.js", "script", true)] {
        assert_eq!(tab.eval(&format!("var rows = performance.getEntriesByName('{url}', 'resource'), r = rows[0];
            [rows.length,r.initiatorType,r.duration > 0,r.nextHopProtocol].join()")),
            format!("1,{kind},true,{}", if allowed { "h3" } else { "" }), "{url}");
        if allowed {
            assert_eq!(tab.eval("r.responseStart > r.requestStart && r.requestStart > 0 && r.responseEnd >= r.responseStart &&
                r.domainLookupEnd >= r.domainLookupStart && r.transferSize >= r.encodedBodySize && r.responseStatus === 200"), "true", "{url}");
        } else {
            assert_eq!(tab.eval("[r.redirectStart,r.redirectEnd,r.domainLookupStart,r.domainLookupEnd,r.connectStart,r.connectEnd,
                r.secureConnectionStart,r.requestStart,r.responseStart,r.transferSize,r.encodedBodySize,r.decodedBodySize,r.responseStatus].every(n => n === 0)"),
                "true", "cross-origin detail without Timing-Allow-Origin");
        }
    }
}

#[test]
fn perf_now_lives_on_prototype_not_own_property() {
    let mut tab = mock_tab(MockTransport::default(), RuntimeConfig::default(), None);
    tab.load("<title>clock</title>");
    assert_eq!(tab.eval("[Object.prototype.hasOwnProperty.call(performance,'now'),typeof Performance.prototype.now].join()"), "false,function");
    assert_eq!(tab.eval("Performance.prototype.now = () => 42; performance.now()"), "42");
}

#[test]
fn local_storage_persists_across_page_sessions_while_session_storage_stays_ephemeral() {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("makepad-storage-session-{}-{nonce}", std::process::id()));
    let path = dir.join("local_storage.json");
    let open = || {
        let config = RuntimeConfig { shared_storage: Some(Arc::new(OriginStorage::load_or_create(path.clone()))), ..RuntimeConfig::default() };
        let mut tab = mock_tab(MockTransport::default(), config, None);
        tab.load("<title>storage</title>");
        tab
    };
    let mut first = open();
    first.eval(r#"localStorage.setItem('sb_wiz','{"v":1}'); sessionStorage.setItem('tmp','x')"#);
    let mut second = open(); // The first store is still alive: this checks the turn flush.
    assert_eq!(second.eval(r#"localStorage.getItem('sb_wiz') === '{"v":1}' && sessionStorage.getItem('tmp') === null"#), "true");
    second.eval("localStorage.removeItem('sb_wiz')");
    drop(second);
    drop(first);
    assert_eq!(open().eval("localStorage.getItem('sb_wiz') === null"), "true");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn ua_button_safe_center_aligns_google_ai_mode_and_consent_buttons() {
    let mut tab = mock_tab(MockTransport::default(), RuntimeConfig::default(), None);
    tab.load(r#"<button style="display:block;height:36px;padding:0;border:0"><div style="height:20px">AI-modus</div></button>
        <button style="display:inline-block;height:48px;padding:0;border:0"><div style="height:20px">Alles afwijzen</div></button>
        <button style="display:block;height:16px;padding:0;border:0"><div style="height:24px">Tall</div></button>
        <button style="display:block;height:36px;padding:0;border:0;align-content:start"><div style="height:20px">Start</div></button>"#);
    assert_eq!(tab.eval("Array.from(document.querySelectorAll('button'), b =>
        b.firstElementChild.getBoundingClientRect().y - b.getBoundingClientRect().y).join()"), "8,14,0,0");
}

/// A `side`-pixel square `.ico` of one opaque 32-bit DIB (and its empty AND mask).
fn ico(side: u8) -> Vec<u8> {
    let n = usize::from(side);
    let mut dib = 40u32.to_le_bytes().to_vec();
    dib.extend_from_slice(&i32::from(side).to_le_bytes());
    dib.extend_from_slice(&(i32::from(side) * 2).to_le_bytes());
    dib.extend_from_slice(&[1, 0, 32, 0]);
    dib.resize(40, 0);
    dib.extend_from_slice(&[0x40, 0x80, 0xc0, 0xff].repeat(n * n));
    dib.resize(dib.len() + n.div_ceil(32) * 4 * n, 0);
    let mut out = vec![0, 0, 1, 0, 1, 0, side, side, 0, 0, 1, 0, 32, 0];
    out.extend_from_slice(&(dib.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend(dib);
    out
}

fn favicon_tab(mock: MockTransport) -> Tab {
    mock_tab(mock, RuntimeConfig { fetch_favicons: true, ..RuntimeConfig::default() }, None)
}

/// Holds the requests for `path` until the gate opens: an icon still on its way.
struct Gated {
    mock: Arc<MockTransport>,
    path: &'static str,
    gate: Arc<(Mutex<bool>, Condvar)>,
}
impl NetTransport for Gated {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if request.url.path() == self.path {
            let (open, opened) = &*self.gate;
            let deadline = Instant::now() + WAIT;
            let mut guard = open.lock().unwrap();
            while !*guard && Instant::now() < deadline {
                guard = opened.wait_timeout(guard, WAIT).unwrap().0;
            }
        }
        self.mock.round_trip(request, limits)
    }
}

#[test]
fn favicon_resolves_protocol_relative_link_ico_and_emits_rgba() {
    let icon = "https://www.gstatic.com/images/branding/searchlogo/ico/favicon.ico";
    let mut mock = routes_mock(&[(HOME, &[("Content-Type", HTML)], "<!doctype html><head><title>Google</title>\
        <link href=\"//www.gstatic.com/images/branding/searchlogo/ico/favicon.ico\" rel=\"icon\"></head><body>search")]);
    let mut response = RawHttpResponse::new(200, ico(32));
    response.headers.push(("Content-Type".into(), "image/x-icon".into()));
    mock.insert("GET", &Url::parse(icon).unwrap(), response);
    let (mock, gate) = (Arc::new(mock), Arc::new((Mutex::new(false), Condvar::new())));
    let transport = Gated { mock: mock.clone(), path: "/images/branding/searchlogo/ico/favicon.ico", gate: gate.clone() };
    let config = RuntimeConfig { fetch_favicons: true, ..RuntimeConfig::default() };
    let mut tab = Tab { mock, page: PageSession::with_transport(Size::new(800., 600.), config, transport), events: Vec::new() };
    tab.go(HOME);
    assert!(!tab.page.is_loading() && tab.events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::LoadingChanged(false)))),
        "the page finished loading while its icon is held");
    assert_eq!(tab.eval("document.readyState"), "complete", "the icon does not hold load");
    let reported: Vec<_> = tab.events.iter().filter_map(|e| match e { RuntimeEvent::FaviconChanged(i) => Some(i.clone()), _ => None }).collect();
    assert_eq!(reported, vec![None], "the new document reports no icon until its icon arrives");
    assert_eq!(tab.page.favicon_candidates(), [icon, "https://www.google.com/favicon.ico"], "the protocol-relative link, then the origin's");
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    assert!(matches!(tab.favicon(), FaviconImage::Rgba { width: 32, height: 32, ref rgba } if rgba[..4] == [0xc0, 0x80, 0x40, 0xff]),
        "the 32x32 icon's pixels");
    let sent = tab.request(icon);
    assert_eq!((header(&sent, "sec-fetch-dest"), header(&sent, "sec-fetch-mode")), (Some("image"), Some("no-cors")), "an image request");
    assert_eq!(tab.requests_to("https://www.google.com/favicon.ico"), 0, "the fallback is not asked for once the link's icon reads");
}

#[test]
fn favicon_falls_back_to_origin_favicon_ico_and_handles_svg_and_data_urls() {
    // A: the link's picture is missing; the origin's /favicon.ico is asked for next.
    let mut mock = routes_mock(&[(HOME, &[("Content-Type", HTML)], "<link rel=icon href=/missing.png><p>home")]);
    mock.insert("GET", &Url::parse("https://www.google.com/missing.png").unwrap(), RawHttpResponse::new(404, "gone".as_bytes()));
    mock.insert("GET", &Url::parse("https://www.google.com/favicon.ico").unwrap(), RawHttpResponse::new(200, ico(16)));
    let mut tab = favicon_tab(mock);
    tab.go(HOME);
    assert!(matches!(tab.favicon(), FaviconImage::Rgba { width: 16, height: 16, .. }), "the origin's icon after the 404");
    assert_eq!((tab.requests_to("https://www.google.com/missing.png"), tab.requests_to("https://www.google.com/favicon.ico")), (1, 1));

    // B: an SVG `data:` icon decodes at once and is reported as SVG; nothing is fetched.
    let mut tab = favicon_tab(MockTransport::default());
    tab.load("<link id=ic rel=icon type=image/svg+xml href=\"data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'>\
        <rect width='16' height='16' fill='red'/></svg>\"><p>svg");
    assert!(matches!(tab.favicon(), FaviconImage::Svg { ref source } if source.contains("fill='red'")), "the SVG source");
    assert!(tab.mock.requests().is_empty(), "no /favicon.ico once the data: icon reads");
    // Removing the only icon falls back to /favicon.ico (missing) and clears the tab icon back to None.
    tab.events.clear();
    tab.eval("ic.remove()");
    let deadline = Instant::now() + WAIT;
    while !tab.events.iter().any(|e| matches!(e, RuntimeEvent::FaviconChanged(None))) {
        assert!(Instant::now() < deadline, "removing the icon clears it");
        let got = tab.page.poll(&mut FixedTextMeasurer);
        tab.events.extend(got);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Ranking: 24x24 outranks 16x16, and /favicon.ico is preserved even with 4 declared links.
    let mut tab = favicon_tab(MockTransport::default());
    tab.command(PageCommand::LoadHtml {
        base_url: HOME.into(),
        html: "<link rel=icon sizes=16x16 href=/s16.png><link rel=icon sizes=24x24 href=/s24.png>\
               <link rel=icon sizes=64x64 href=/s64.png><link rel=icon sizes=48x48 href=/s48.png>".into(),
    });
    tab.idle();
    assert_eq!(tab.page.favicon_candidates(), [
        "https://www.google.com/s48.png",
        "https://www.google.com/s64.png",
        "https://www.google.com/s24.png",
        "https://www.google.com/favicon.ico",
    ]);

    // C: about:blank and data: documents have no origin icon to fall back to.
    let mut tab = favicon_tab(MockTransport::default());
    tab.command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: "<link rel=icon href=/a.ico><p>blank".into() });
    tab.idle();
    assert!(tab.page.favicon_candidates().is_empty(), "about:blank: no candidate");
    tab.go("data:text/html,<link rel=icon href=/b.ico><p>data");
    assert!(tab.page.favicon_candidates().is_empty(), "data: no candidate");
    assert!(tab.mock.requests().is_empty() && !tab.events.iter().any(|e| matches!(e, RuntimeEvent::FaviconChanged(Some(_)))),
        "no /favicon.ico request and no icon");
}

#[test]
fn details_hides_body_until_summary_clicked_and_reorders_summary_first() {
    let mut tab = mock_tab(MockTransport::default(), RuntimeConfig::default(), None);
    tab.load("<details id=d><p id=body>Hidden</p><summary id=s>Toggle</summary></details>\
        <details id=n><p id=nb>No summary</p></details>");
    assert_eq!(tab.eval("[d.open, body.getBoundingClientRect().height === 0, s.getBoundingClientRect().height > 0].join()"),
        "false,true,true", "closed: the summary alone is shown");
    assert_eq!(tab.eval("n.getBoundingClientRect().height > 0 && nb.getBoundingClientRect().height === 0"), "true",
        "closed without a summary: a generated one stands in");
    tab.eval("s.click()");
    tab.idle();
    assert_eq!(tab.eval("[d.open, body.getBoundingClientRect().height > 0,
        s.getBoundingClientRect().y < body.getBoundingClientRect().y].join()"), "true,true,true",
        "open: the body shows, under its summary although the summary comes after it");
}

#[test]
fn style_sheet_available_in_create_html_document_for_insert_rule() {
    let mut tab = mock_tab(MockTransport::default(), RuntimeConfig::default(), None);
    tab.load("<title>cssom</title>");
    assert_eq!(tab.eval(r#"(()=>{
        const detached = document.createElement('style');
        const detachedNull = detached.sheet === null;
        const d = document.implementation.createHTMLDocument('');
        const s = d.createElement('style');
        d.head.appendChild(s);
        s.sheet.insertRule('.g { color: red; }', 0);
        return [detachedNull, s.sheet.cssRules.length, d.styleSheets.length, s.sheet.cssRules[0] instanceof CSSStyleRule].join();
    })()"#), "true,1,1,true");
}
