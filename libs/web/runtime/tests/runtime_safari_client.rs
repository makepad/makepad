#![forbid(unsafe_code)]
//! The browser's Safari-compatible client end to end, against a mock network:
//! wire headers per destination, referrers, the shared and persistent cookie
//! jar, form submission (GET, POST, script, keyboard), `navigator`, `screen`,
//! document properties, beacons and `<meta http-equiv="refresh">`.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(4);
const HTML: &str = "text/html; charset=utf-8";
const SAFARI_UA: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
/// A 4 x 4 red PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
    0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x06, 0x00, 0x00, 0x00, 0xa9, 0xf1, 0x9e, 0x7e, 0x00, 0x00, 0x00,
    0x12, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x19, 0x33, 0x90, 0x2e, 0x00,
    0x00, 0x3c, 0x40, 0x1f, 0xe1, 0x1a, 0xf3, 0xa5, 0x48, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

fn route(mock: &mut MockTransport, method: &str, url: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
    let mut response = RawHttpResponse::new(status, body);
    response.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    mock.insert(method, &Url::parse(url).unwrap(), response);
}

fn page(mock: &mut MockTransport, url: &str, html: &str) {
    route(mock, "GET", url, 200, &[("Content-Type", HTML)], html.as_bytes());
}

fn header<'a>(request: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

struct Transport {
    mock: Arc<MockTransport>,
    wake: mpsc::Sender<()>,
}
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let response = self.mock.round_trip(req, limits);
        let _ = self.wake.send(());
        response
    }
}

struct Tab {
    mock: Arc<MockTransport>,
    page: PageSession,
    wakes: mpsc::Receiver<()>,
    console: Vec<(u8, String)>,
}

impl Tab {
    fn new(mock: &Arc<MockTransport>, config: RuntimeConfig) -> Tab {
        let (wake, wakes) = mpsc::channel();
        let transport = Transport { mock: mock.clone(), wake: wake.clone() };
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 400.), config, transport);
        Tab { mock: mock.clone(), page, wakes, console: Vec::new() }
    }
    fn with_jar(mock: &Arc<MockTransport>, jar: &Arc<SharedCookieJar>) -> Tab {
        Tab::new(mock, RuntimeConfig { shared_cookies: Some(jar.clone()), ..RuntimeConfig::safari_macos() })
    }
    fn collect(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.console.push((level, message)),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}, console {:?}", self.console);
                    result = Some(value);
                }
                _ => {}
            }
        }
        result
    }
    fn command(&mut self, cmd: PageCommand) -> Option<String> {
        let events = self.page.handle_command(cmd, &mut FixedTextMeasurer);
        self.collect(events)
    }
    fn go(&mut self, url: &str) {
        self.command(PageCommand::Navigate { url: url.into() });
        self.idle();
    }
    fn load(&mut self, base: &str, html: &str) {
        self.command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() });
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).unwrap()
    }
    fn input(&mut self, input: WebInputEvent) {
        self.command(PageCommand::Input(input));
    }
    fn key(&mut self, key: &str) {
        let (key, code) = (key.to_string(), key.to_string());
        self.input(WebInputEvent::KeyDown { key, code, shift: false, ctrl: false, alt: false, meta: false });
    }
    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.collect(events);
        assert!(!self.page.is_loading(), "navigation still loading, console {:?}", self.console);
    }
    fn wait(&mut self, description: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let events = self.page.poll(&mut FixedTextMeasurer);
            self.collect(events);
            if ready(self) {
                return;
            }
            self.wakes
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("waiting for {description}, console {:?}", self.console));
        }
    }
    /// The last request to `path` (and `?query`), once it was sent.
    fn request(&mut self, method: &str, target: &str) -> RawHttpRequest {
        let find = |tab: &Tab| {
            tab.mock.requests().into_iter().rev().find(|r| {
                let at = match r.url.query() { Some(q) => format!("{}?{q}", r.url.path()), None => r.url.path().to_string() };
                r.method == method && at == target
            })
        };
        self.wait(target, |tab| find(tab).is_some());
        find(self).unwrap()
    }
    fn sent(&self, target: &str) -> bool {
        self.mock.requests().iter().any(|r| r.url.path() == target)
    }
}

#[test]
fn safari_navigator_screen_window_and_intl_identity() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/", "<title>Home</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/");
    let wire = tab.request("GET", "/");
    assert_eq!(header(&wire, "user-agent"), Some(SAFARI_UA), "the wire User-Agent is Safari's");
    let ua = tab.eval("navigator.userAgent");
    assert_eq!(header(&wire, "user-agent"), Some(ua.as_str()), "navigator.userAgent is the wire User-Agent");
    let identity = tab.eval(
        "[navigator.appVersion === navigator.userAgent.slice(8), navigator.vendor, navigator.platform, navigator.language,
          navigator.languages.join(), navigator.cookieEnabled, navigator.webdriver, navigator.onLine,
          navigator.maxTouchPoints, navigator.pdfViewerEnabled, navigator.userAgentData === undefined,
          navigator instanceof Navigator, navigator.javaEnabled()].join('|')",
    );
    assert_eq!(identity, "true|Apple Computer, Inc.|MacIntel|en-US|en-US,en|true|false|true|0|true|true|true|false");
    let screen = tab.eval("[screen.width, screen.height, screen.availHeight, screen.colorDepth, screen instanceof Screen].join()");
    assert_eq!(screen, "1440,900,805,24,true", "screen of a desktop Mac");
    let window = tab.eval("[top === self, parent === window, isSecureContext, origin, devicePixelRatio, outerWidth].join()");
    assert_eq!(window, "true,true,true,https://www.google.com,1,800");
    let intl = tab.eval(
        "[typeof Intl.DateTimeFormat().resolvedOptions().timeZone, new Intl.DateTimeFormat('en-US').resolvedOptions().locale,
          new Intl.DateTimeFormat().format(new Date(Date.UTC(2026, 11, 5, 12))), Intl.DateTimeFormat().format(0)].join()",
    );
    assert_eq!(intl, "string,en-US,12/5/2026,1/1/1970", "Intl.DateTimeFormat with and without new");
    let clipped = tab.eval(
        "[1e27, -8.64e15 - 1, Infinity].map(v => { try { return Intl.DateTimeFormat().format(v) } catch (e) { return e instanceof RangeError } })
          .concat(Intl.DateTimeFormat().format(8.64e15)).join()",
    );
    assert_eq!(clipped, "true,true,true,9/13/275760", "a time past the TimeClip range is a RangeError, not an overflow");
}

#[test]
fn safari_wire_headers_across_document_css_js_img_font_fetch() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/", r#"<link rel=stylesheet href=/s.css><script src=/c.js></script>
        <script type=module src=/m.js></script><img src=/i.png>
        <style>@font-face{font-family:Web;src:url(/f.woff2)} p{font-family:Web}</style><p>text</p>
        <script>fetch('/api')</script>"#);
    route(&mut mock, "GET", "https://www.google.com/s.css", 200, &[("Content-Type", "text/css")], b"p{color:red}");
    for path in ["c.js", "m.js"] {
        route(&mut mock, "GET", &format!("https://www.google.com/{path}"), 200, &[("Content-Type", "text/javascript")], b"1");
    }
    route(&mut mock, "GET", "https://www.google.com/i.png", 200, &[("Content-Type", "image/png")], PNG);
    route(&mut mock, "GET", "https://www.google.com/f.woff2", 404, &[], b"");
    route(&mut mock, "GET", "https://www.google.com/api", 200, &[("Content-Type", "application/json")], b"{}");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/");
    let doc = tab.request("GET", "/");
    for (name, value) in [
        ("accept", Some("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")),
        ("accept-language", Some("en-US,en;q=0.9")), ("accept-encoding", Some("gzip, deflate, br")),
        ("upgrade-insecure-requests", None), ("sec-fetch-dest", Some("document")),
        ("sec-fetch-mode", Some("navigate")), ("sec-fetch-site", Some("none")), ("sec-fetch-user", Some("?1")),
        ("referer", None),
    ] {
        assert_eq!(header(&doc, name), value, "document request {name}");
    }
    assert!(!doc.headers.iter().any(|(k, _)| k.to_ascii_lowercase().starts_with("sec-ch-ua")), "no client hints");
    for (path, accept, dest, mode) in [
        ("/s.css", "text/css,*/*;q=0.1", "style", "no-cors"),
        ("/c.js", "*/*", "script", "no-cors"),
        ("/m.js", "*/*", "script", "cors"),
        ("/i.png", "image/webp,image/png,image/svg+xml,image/*;q=0.8,*/*;q=0.5", "image", "no-cors"),
        ("/f.woff2", "*/*", "font", "cors"),
        ("/api", "*/*", "empty", "cors"),
    ] {
        let r = tab.request("GET", path);
        assert_eq!(header(&r, "user-agent"), Some(SAFARI_UA), "{path} User-Agent (CORS included)");
        assert_eq!(header(&r, "accept"), Some(accept), "{path} Accept");
        assert_eq!(header(&r, "accept-language"), Some("en-US,en;q=0.9"), "{path} Accept-Language");
        assert_eq!(header(&r, "sec-fetch-dest"), Some(dest), "{path} Sec-Fetch-Dest");
        assert_eq!(header(&r, "sec-fetch-mode"), Some(mode), "{path} Sec-Fetch-Mode");
        assert_eq!(header(&r, "sec-fetch-site"), Some("same-origin"), "{path} Sec-Fetch-Site");
        assert_eq!(header(&r, "sec-fetch-user"), None, "{path} Sec-Fetch-User");
        assert_eq!(header(&r, "referer"), Some("https://www.google.com/"), "{path} Referer");
    }
}

#[test]
fn document_cookie_and_http_set_cookie_live_sync_across_tabs() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.google.com/", 200, &[("Content-Type", HTML),
        ("Set-Cookie", "a=1; Domain=.google.com; Path=/; Secure"),
        ("Set-Cookie", "s=2; Domain=.google.com; Path=/; Secure; HttpOnly")], b"<title>1</title>");
    page(&mut mock, "https://consent.google.com/", "<title>2</title>");
    page(&mut mock, "https://www.google.com/next", "<title>3</title>");
    route(&mut mock, "GET", "https://www.google.com/api", 200, &[], b"{}");
    let mock = Arc::new(mock);
    let jar = Arc::new(SharedCookieJar::in_memory());
    let (mut one, mut two) = (Tab::with_jar(&mock, &jar), Tab::with_jar(&mock, &jar));
    one.go("https://www.google.com/");
    two.go("https://consent.google.com/");
    assert_eq!(two.eval("document.cookie"), "a=1", "an HTTP cookie of tab one, not HttpOnly, in tab two");
    two.eval("document.cookie = 'b=3; Domain=.google.com; Path=/; Secure; Max-Age=3600'");
    one.go("https://www.google.com/next");
    assert_eq!(header(&one.request("GET", "/next"), "cookie"), Some("a=1; s=2; b=3"), "tab two's script cookie on tab one's navigation");
    one.eval("fetch('/api')");
    assert_eq!(header(&one.request("GET", "/api"), "cookie"), Some("a=1; s=2; b=3"), "and on its fetch");
    assert_eq!(one.eval("document.cookie"), "a=1; b=3");
}

#[test]
fn persistent_cookie_jar_survives_session_restart() {
    let dir = std::env::temp_dir().join(format!("makepad-web-runtime-safari-{}", std::process::id()));
    let path = dir.join("cookies.json");
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.google.com/", 200, &[("Content-Type", HTML),
        ("Set-Cookie", "p=1; Path=/; Max-Age=3600; Secure"), ("Set-Cookie", "t=2; Path=/")], b"<title>1</title>");
    page(&mut mock, "https://www.google.com/again", "<title>2</title>");
    let mock = Arc::new(mock);
    {
        let jar = Arc::new(SharedCookieJar::load_or_create(path.clone()));
        let mut tab = Tab::with_jar(&mock, &jar);
        tab.go("https://www.google.com/");
    }
    let jar = Arc::new(SharedCookieJar::load_or_create(path.clone()));
    let mut tab = Tab::with_jar(&mock, &jar);
    tab.go("https://www.google.com/again");
    assert_eq!(header(&tab.request("GET", "/again"), "cookie"), Some("p=1"), "the persistent cookie, not the session one");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn google_style_textarea_search_form_enter_and_hidden_inputs() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/", r#"<form id=f action="/search"><input type="hidden" name="source" value="hp">
        <textarea id="q" name="q"></textarea><input type="submit" name="btnK" value="Google Search"></form>
        <script>var codes = [];
        document.getElementById('q').addEventListener('keydown', function (e) {
            codes.push(e.keyCode + ':' + e.which);
            if (e.keyCode === 13) { e.preventDefault(); document.getElementById('f').submit(); }
        });</script>"#);
    page(&mut mock, "https://www.google.com/search?source=hp&q=rust+makepad", "<title>Results</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/");
    tab.eval("document.getElementById('q').focus()");
    tab.input(WebInputEvent::TextInput { text: "rust makepad".into() });
    tab.key("a");
    assert_eq!(tab.eval("codes.join()"), "65:65", "keyCode and which of a letter");
    tab.key("Enter");
    tab.idle();
    assert_eq!(tab.page.url(), "https://www.google.com/search?source=hp&q=rust+makepad");
    assert_eq!(tab.page.title(), "Results");
    let r = tab.request("GET", "/search?source=hp&q=rust+makepad");
    assert_eq!(header(&r, "referer"), Some("https://www.google.com/"));
    assert_eq!(header(&r, "sec-fetch-site"), Some("same-origin"));
    assert_eq!(header(&r, "sec-fetch-mode"), Some("navigate"));
    assert_eq!(header(&r, "sec-fetch-user"), Some("?1"), "submitted from the user's key press");
    assert_eq!(tab.eval("document.referrer"), "https://www.google.com/");
}

#[test]
fn form_post_urlencoded_and_consent_302_redirect_cookie_flow() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://consent.google.com/m", r#"<form method="POST" action="https://consent.google.com/save">
        <input type=hidden name=gl value=US><input type=hidden name=set_eom value=true>
        <button id=accept name=x value=1>Accept all</button></form>"#);
    route(&mut mock, "POST", "https://consent.google.com/save", 302, &[
        ("Location", "https://www.google.com/search?q=test"),
        ("Set-Cookie", "SOCS=CAESH; Domain=.google.com; Path=/; Max-Age=3600; Secure")], b"");
    page(&mut mock, "https://www.google.com/search?q=test", "<title>Results</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://consent.google.com/m");
    tab.eval("document.getElementById('accept').focus()");
    tab.key("Enter");
    tab.idle();
    let post = tab.request("POST", "/save");
    assert_eq!(String::from_utf8_lossy(&post.body), "gl=US&set_eom=true&x=1");
    assert_eq!(header(&post, "content-type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(header(&post, "origin"), Some("https://consent.google.com"));
    assert_eq!(header(&post, "referer"), Some("https://consent.google.com/m"));
    assert_eq!(header(&post, "sec-fetch-site"), Some("same-origin"));
    assert_eq!(header(&post, "sec-fetch-dest"), Some("document"));
    let get = tab.request("GET", "/search?q=test");
    assert_eq!(header(&get, "cookie"), Some("SOCS=CAESH"), "the consent cookie follows the 302");
    assert!(get.body.is_empty() && header(&get, "content-type").is_none(), "a 302 after POST is a GET");
    assert_eq!(tab.page.url(), "https://www.google.com/search?q=test");
    assert_eq!(tab.page.title(), "Results");
    assert_eq!(tab.eval("document.referrer"), "https://consent.google.com/", "cross-origin: the origin only");
}

#[test]
fn form_post_multipart_and_text_plain_and_submitter_overrides() {
    let forms = r#"<form action=/mp method=post enctype="multipart/form-data"><input name=a value=1><textarea name=t>x
y</textarea></form>
        <form action=/tp method=post enctype="text/plain"><input name=a value=1><input name=b value="two words"></form>
        <form action=/get><input name=a value=1><button id=alt name=go value=yes formaction=/alt formmethod=post>Alt</button>
        <input type=image id=img name=pos></form>"#;
    let mut mock = MockTransport::default();
    for path in ["mp", "tp", "alt"] {
        page_post(&mut mock, &format!("https://www.google.com/{path}"));
    }
    page(&mut mock, "https://www.google.com/get?a=1&pos.x=0&pos.y=0", "<title>Done</title>");
    page(&mut mock, "https://www.google.com/get?a=1", "<title>No point</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    let base = "https://www.google.com/forms";
    tab.load(base, forms);
    tab.eval("document.forms[0].submit()");
    tab.idle();
    let mp = tab.request("POST", "/mp");
    let content_type = header(&mp, "content-type").unwrap().to_string();
    let boundary = content_type.strip_prefix("multipart/form-data; boundary=").expect("multipart content type");
    assert!(boundary.starts_with("----MakepadFormBoundary") && boundary.len() == 55, "boundary {boundary}");
    let expected = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--{boundary}\r\n\
        Content-Disposition: form-data; name=\"t\"\r\n\r\nx\r\ny\r\n--{boundary}--\r\n");
    assert_eq!(String::from_utf8_lossy(&mp.body), expected);
    tab.load(base, forms);
    tab.eval("document.forms[1].submit()");
    tab.idle();
    let tp = tab.request("POST", "/tp");
    assert_eq!(header(&tp, "content-type"), Some("text/plain"));
    assert_eq!(String::from_utf8_lossy(&tp.body), "a=1\r\nb=two words\r\n");
    tab.load(base, forms);
    tab.eval("document.getElementById('alt').click()");
    tab.idle();
    let alt = tab.request("POST", "/alt");
    assert_eq!(String::from_utf8_lossy(&alt.body), "a=1&go=yes", "formaction and formmethod of the submitter");
    tab.load(base, forms);
    tab.eval("document.getElementById('img').click()");
    tab.idle();
    assert_eq!(tab.page.url(), "https://www.google.com/get?a=1&pos.x=0&pos.y=0", "an image button sends its point");
    tab.load(base, forms);
    tab.eval("var img = document.getElementById('img'); img.disabled = true; document.forms[2].requestSubmit(img)");
    tab.idle();
    assert_eq!(tab.page.url(), "https://www.google.com/get?a=1", "a disabled image submitter sends no point");
}

fn page_post(mock: &mut MockTransport, url: &str) {
    route(mock, "POST", url, 200, &[("Content-Type", HTML)], b"<title>Posted</title>");
}

#[test]
fn form_request_submit_validation_and_element_click() {
    let html = r#"<form id=f action=/r><input name=a value=1><button id=s name=s value=v>Go</button>
        <button id=n type=button>No</button><input type=checkbox id=c name=c><button id=z type=reset>Reset</button></form>
        <form id=g><button id=o>Other</button></form><a id=l href=/linked>Link</a>
        <script>var $ = id => document.getElementById(id), seen = [], changes = [], resets = 0;
        $('f').addEventListener('submit', e => { seen.push(e.submitter ? e.submitter.id : 'none'); e.preventDefault(); });
        $('f').addEventListener('reset', () => resets++);
        $('c').addEventListener('change', () => changes.push($('c').checked));</script>"#;
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/r?a=1", "<title>R</title>");
    page(&mut mock, "https://www.google.com/linked", "<title>Linked</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    let base = "https://www.google.com/page";
    tab.load(base, html);
    assert_eq!(tab.eval("$('f').requestSubmit($('s')); seen.join()"), "s", "requestSubmit's submitter");
    assert_eq!(tab.eval("try { $('f').requestSubmit($('n')); 'no' } catch (e) { e instanceof TypeError }"), "true");
    assert_eq!(tab.eval("try { $('f').requestSubmit($('o')); 'no' } catch (e) { e.name }"), "NotFoundError");
    assert_eq!(tab.eval("$('f').requestSubmit(); $('s').click(); seen.join()"), "s,none,s", "click() on a submit button");
    assert_eq!(tab.eval("$('c').click(); $('c').click(); changes.join()"), "true,false", "click() toggles a checkbox");
    assert_eq!(tab.eval("$('c').click(); $('z').click(); [resets, $('c').checked].join()"), "1,false", "a reset button");
    assert_eq!(tab.eval("$('n').click(); $('f').submit(); seen.join()"), "s,none,s", "submit() fires no submit event");
    tab.idle();
    assert_eq!(tab.page.url(), "https://www.google.com/r?a=1");
    tab.load(base, html);
    tab.eval("$('l').click()");
    tab.idle();
    assert_eq!(tab.page.title(), "Linked", "click() on a link follows it");
    assert_eq!(header(&tab.request("GET", "/linked"), "referer"), Some("https://www.google.com/page"));
}

#[test]
fn document_location_and_window_location_navigation_and_referrer() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/a", "<title>A</title>");
    route(&mut mock, "GET", "https://www.google.com/b?x=1", 200, &[("Content-Type", HTML),
        ("Referrer-Policy", "unsafe-url, no-referrer, bogus")], b"<title>B</title>");
    page(&mut mock, "https://www.google.com/c", r#"<meta name="referrer" content="origin"><title>C</title><img src=/i.png>"#);
    route(&mut mock, "GET", "https://www.google.com/i.png", 200, &[("Content-Type", "image/png")], PNG);
    page(&mut mock, "https://other.example/d", "<title>D</title>");
    page(&mut mock, "https://other.example/e", "<title>E</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/a");
    assert_eq!(tab.eval("[document.location === window.location, document.referrer === ''].join()"), "true,true");
    tab.eval("document.location.href = '/b?x=1'");
    tab.idle();
    assert_eq!(header(&tab.request("GET", "/b?x=1"), "referer"), Some("https://www.google.com/a"));
    assert_eq!(tab.eval("document.referrer"), "https://www.google.com/a");
    tab.eval("location.assign('/c')");
    tab.idle();
    assert_eq!(header(&tab.request("GET", "/c"), "referer"), None, "the last valid Referrer-Policy token, no-referrer");
    assert_eq!(tab.eval("document.referrer"), "");
    assert_eq!(header(&tab.request("GET", "/i.png"), "referer"), Some("https://www.google.com/"), "meta referrer origin");
    tab.eval("location.replace('https://other.example/d')");
    tab.idle();
    assert_eq!(header(&tab.request("GET", "/d"), "referer"), Some("https://www.google.com/"));
    assert_eq!(tab.eval("document.referrer"), "https://www.google.com/");
    assert!(!tab.page.can_go_back() || tab.eval("history.length") == "3", "replace takes the place of /c");
    tab.eval("document.location = '/e'");
    tab.idle();
    assert_eq!(tab.page.url(), "https://other.example/e");
    assert_eq!(tab.eval("document.referrer"), "https://other.example/d");
}

#[test]
fn document_dom_helpers_and_forms_collection() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.google.com/latin", 200, &[("Content-Type", "text/html; charset=windows-1252")],
        br#"<div class="a b" name=n1><span class=b>1</span><P>2</P></div>
        <form id=f1><input name=q id=qq><select name=s></select><fieldset></fieldset><textarea name=t></textarea></form>
        <form id=f2 action="find?x=1"></form><input form=f2 name=ext>"#);
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/latin");
    let lookups = tab.eval(
        "[document.getElementsByTagName('p').length, document.getElementsByTagName('SPAN').length,
          document.getElementsByClassName('b').length, document.getElementsByClassName(' b  a ').length,
          document.querySelector('div').getElementsByTagName('*').length, document.getElementsByName('n1').length,
          document.forms.length].join()",
    );
    assert_eq!(lookups, "1,1,2,1,2,1,2");
    let form = tab.eval(
        "var f = document.forms[0], q = document.getElementById('qq');
         [f.elements.length, f.elements.q === q, q.form === f, document.querySelector('[name=ext]').form.id,
          document.querySelector('div').form === undefined, f.method, f.action, f.enctype, document.forms[1].action].join()",
    );
    assert_eq!(form, "4,true,true,f2,true,get,https://www.google.com/latin,application/x-www-form-urlencoded,https://www.google.com/find?x=1");
    assert_eq!(tab.eval("f.method = 'POST'; [f.getAttribute('method'), f.method].join()"), "POST,post");
    let elements = tab.eval(
        "var d = document.createElement('form');
         d.innerHTML = '<input name=\"\" id=byid><input name=n id=i2><input type=image name=im><button name=b>B</button>';
         var e = d.elements;
         [e.length, e.byid === d.firstChild, e.n === e.i2, e.im, e.b === d.lastChild].join()",
    );
    assert_eq!(elements, "3,true,true,,true", "a detached form's elements by id and name, without image buttons");
    let document = tab.eval(
        "[document.compatMode, document.characterSet, document.charset, document.visibilityState, document.hidden,
          document.hasFocus(), document.domain].join()",
    );
    assert_eq!(document, "BackCompat,windows-1252,windows-1252,visible,false,true,www.google.com");
}

#[test]
fn navigator_send_beacon_outlives_navigation() {
    let mut mock = MockTransport::default();
    route(&mut mock, "GET", "https://www.google.com/p", 200, &[("Content-Type", HTML), ("Set-Cookie", "c=1; Path=/")],
        b"<title>P</title>");
    route(&mut mock, "POST", "https://www.google.com/log", 204, &[], b"");
    page(&mut mock, "https://www.google.com/next", "<title>Next</title>");
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/p");
    let sent = tab.eval(
        "var r = [navigator.sendBeacon('/log', 'ev=1'), navigator.sendBeacon('ftp://x.example/', 'a'),
          navigator.sendBeacon('/big', 'x'.repeat(70000))].join(); location.href = '/next'; r",
    );
    assert_eq!(sent, "true,false,false", "http(s) and at most 64 KiB");
    assert_eq!(tab.eval("try { navigator.sendBeacon() } catch (e) { e instanceof TypeError }"), "true", "sendBeacon needs a URL");
    tab.idle();
    assert_eq!(tab.page.title(), "Next");
    let beacon = tab.request("POST", "/log");
    assert_eq!(String::from_utf8_lossy(&beacon.body), "ev=1");
    assert_eq!(header(&beacon, "content-type"), Some("text/plain;charset=UTF-8"));
    assert_eq!(header(&beacon, "cookie"), Some("c=1"));
    assert_eq!(header(&beacon, "sec-fetch-mode"), Some("no-cors"));
    assert_eq!(header(&beacon, "sec-fetch-dest"), Some("empty"));
    assert_eq!(header(&beacon, "referer"), Some("https://www.google.com/p"));
    assert!(!tab.sent("/big"));
}

#[test]
fn meta_http_equiv_refresh_zero_delay_only_outside_noscript() {
    let mut mock = MockTransport::default();
    page(&mut mock, "https://www.google.com/r1", r#"<meta http-equiv="Refresh" content="0; URL='/dest'"><title>R1</title>"#);
    page(&mut mock, "https://www.google.com/dest", "<title>Dest</title>");
    page(&mut mock, "https://www.google.com/r2",
        r#"<noscript><meta http-equiv="refresh" content="0;url=/bad"></noscript><meta http-equiv="refresh" content="5;url=/later">
        <meta http-equiv="refresh" content="0"><title>Stay</title>"#);
    page(&mut mock, "https://www.google.com/r3", r#"<meta http-equiv="refresh" content="0; url_next.html">"#);
    page(&mut mock, "https://www.google.com/url_next.html", "<title>Next</title>");
    page(&mut mock, "https://www.google.com/r4", r#"<meta http-equiv="refresh" content="0abc"><title>Kept</title>"#);
    page(&mut mock, "https://www.google.com/loop1", r#"<meta http-equiv="refresh" content="0;url=/loop2">"#);
    page(&mut mock, "https://www.google.com/loop2", r#"<meta http-equiv="refresh" content="0;url=/loop1">"#);
    let mut tab = Tab::new(&Arc::new(mock), RuntimeConfig::safari_macos());
    tab.go("https://www.google.com/r1");
    assert_eq!(tab.page.title(), "Dest");
    assert_eq!(tab.page.url(), "https://www.google.com/dest");
    assert!(!tab.page.can_go_back(), "a refresh replaces the entry");
    let dest = tab.request("GET", "/dest");
    assert_eq!(header(&dest, "referer"), Some("https://www.google.com/r1"));
    assert_eq!(header(&dest, "sec-fetch-user"), None, "not started by the user");
    tab.go("https://www.google.com/r2");
    assert_eq!(tab.page.title(), "Stay", "no refresh from noscript, a delay or the page itself");
    assert!(!tab.sent("/bad") && !tab.sent("/later"));
    tab.go("https://www.google.com/r3");
    assert_eq!(tab.page.url(), "https://www.google.com/url_next.html", "`url` is a keyword only before `=`");
    tab.go("https://www.google.com/r4");
    assert_eq!(tab.page.title(), "Kept", "the delay must end at whitespace, `;` or `,`");
    assert!(!tab.sent("/abc"));
    tab.go("https://www.google.com/loop1");
    let hops = tab.mock.requests().iter().filter(|r| r.url.path().starts_with("/loop")).count();
    assert_eq!(hops, 9, "a refresh loop stops after 8 refreshes");
    assert!(tab.console.iter().any(|(_, m)| m.contains("too many refreshes")), "console {:?}", tab.console);
}
