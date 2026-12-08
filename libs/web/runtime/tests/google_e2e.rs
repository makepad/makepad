#![forbid(unsafe_code)]
//! The browser end to end against a mock network, the way a search home page uses it: iframe
//! navigations with `Sec-Fetch-Dest: iframe` and SameSite cookie rules, per-document
//! `document.cookie` (and its refusal in an opaque origin), responsive iframes sized to their
//! content (`frame-sizing`), tree-counting functions after DOM changes, computed values of the
//! newer properties, and a full home page -> autocomplete -> search -> results flow.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HOME: &str = "https://www.google.com/";
const HTML: &str = "text/html; charset=utf-8";
const WAIT: Duration = Duration::from_secs(4);

struct Site(Arc<MockTransport>);
impl NetTransport for Site {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(request, limits)
    }
}

/// `(absolute url, headers, body)`; every route answers `200`.
type Route<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

struct Tab {
    mock: Arc<MockTransport>,
    page: PageSession,
    events: Vec<RuntimeEvent>,
}

fn tab(routes: &[Route<'_>], jar: &Arc<SharedCookieJar>) -> Tab {
    let mut mock = MockTransport::default();
    for &(url, headers, body) in routes {
        let mut response = RawHttpResponse::new(200, body.as_bytes());
        response.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        mock.insert("GET", &Url::parse(url).unwrap(), response);
    }
    let mock = Arc::new(mock);
    let config = RuntimeConfig { shared_cookies: Some(jar.clone()), ..RuntimeConfig::default() };
    let page = PageSession::with_transport(Size::new(800., 600.), config, Site(mock.clone()));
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
    assert_eq!(header(&sent, "upgrade-insecure-requests"), None);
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
