//! First-visit consent, search, frame navigation and script policy on an offline site.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

const HOME: &str = "https://www.google.com/";
const HTML: &str = "text/html; charset=utf-8";
const CSP: &str = "require-trusted-types-for 'script'; trusted-types gws default";
const WAIT: Duration = Duration::from_secs(5);
// One RGBA pixel in each format, from the image-decoder test fixtures.
const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGPgUbL4DwACCgFmeGgpMwAAAABJRU5ErkJggg==";
const WEBP: &str = "UklGRhYAAABXRUJQVlA4TAoAAAAvAAAAAIj+R/8D";

#[derive(Default)]
struct Site(MockTransport);

impl Site {
    fn route(&mut self, method: &str, address: &str, status: u16, headers: &[(&str, &str)], bytes: &[u8]) {
        let url = Url::parse_with_base(address, &Url::parse(HOME).unwrap()).unwrap();
        let mut res = RawHttpResponse::new(status, bytes);
        res.headers.extend(headers.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self.0.insert(method, &url, res);
    }

    fn html(&mut self, address: &str, markup: &str) {
        self.route("GET", address, 200, &[("Content-Type", HTML)], markup.as_bytes());
    }
}

struct Transport(Arc<Site>);
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.0.round_trip(req, limits)
    }
}

struct Tab {
    site: Arc<Site>,
    page: PageSession,
}

impl Tab {
    fn open(site: Site, config: RuntimeConfig) -> Self {
        let site = Arc::new(site);
        let page = PageSession::with_transport(Size::new(800., 600.), config, Transport(site.clone()));
        let mut tab = Self { site, page };
        tab.input(WebInputEvent::Resize { width: 800., height: 600., dpi: 2. });
        tab.command(PageCommand::Navigate { url: HOME.into() });
        tab.idle();
        tab
    }

    fn command(&mut self, cmd: PageCommand) -> Vec<RuntimeEvent> {
        self.page.handle_command(cmd, &mut FixedTextMeasurer)
    }

    fn js(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).into_iter().find_map(|e| {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
                assert!(ok, "JS threw {value} in {source}");
                Some(value)
            } else { None }
        }).expect("eval result")
    }

    fn idle(&mut self) {
        self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        assert!(!self.page.is_loading(), "unfinished navigation to {}", self.page.url());
    }

    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + WAIT;
        while self.js(expr) != "true" {
            assert!(Instant::now() < deadline, "timed out waiting for {expr} at {}", self.page.url());
            self.page.tick(false, &mut FixedTextMeasurer);
            std::thread::yield_now();
        }
    }

    fn input(&mut self, input: WebInputEvent) {
        self.command(PageCommand::Input(input));
    }

    fn click(&mut self, id: &str) {
        let snap = self.page.devtools_dom_snapshot(1024);
        let node = snap.nodes.iter().find(|n| n.id_attr == id).unwrap_or_else(|| panic!("missing #{id}"));
        let rect = self.page.devtools_highlight_geometry(node.node_id).expect("visible element").border_box;
        assert!(rect.width > 0. && rect.height > 0., "empty bounds for #{id}");
        let (x, y) = (rect.x + rect.width * 0.5, rect.y + rect.height * 0.5);
        self.input(WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 });
        self.input(WebInputEvent::MouseUp { x, y, button: 0 });
    }

    fn request(&self, address: &str) -> RawHttpRequest {
        let url = Url::parse_with_base(address, &Url::parse(HOME).unwrap()).unwrap();
        let requests: Vec<_> = self.site.0.requests().into_iter().filter(|r| r.url.to_string() == url.to_string()).collect();
        assert_eq!(requests.len(), 1, "expected exactly one request to {url}");
        requests.into_iter().next().unwrap()
    }

    fn painted_text(&self) -> String {
        let list = self.page.display_list().unwrap();
        list.text_runs().map(|run| run.text).collect::<Vec<_>>().join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

fn header<'a>(req: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn check_headers(req: &RawHttpRequest, expected: &[(&str, &str)]) {
    for &(k, v) in expected {
        assert_eq!(header(req, k), Some(v), "{} {} header {k}", req.method, req.url);
    }
}

fn has_cookie(cookies: &str, value: &str) -> bool {
    cookies.split(';').any(|kv| kv.trim() == value)
}

const SEARCH_HOME: &str = r#"<!doctype html>
<svg width=32 height=12 viewBox='0 0 32 12'><path d='M0 0h32v12H0z'/></svg>
<picture><source media='(prefers-color-scheme: dark)' srcset='/dark.png 1x, /dark-2x.png 2x'>
<source srcset='/logo.png 1x, /logo-2x.png 2x'><img id=logo src=/logo.png></picture>
<form id=searchform action='/search?old=1' method=GET><textarea id=query name=q></textarea>
<input type=hidden name=source value=hp><input type=submit name=btnK value='Google Search'></form>
<ul id=suggestions></ul>
<script>
var policy = trustedTypes.createPolicy('gws', {createScript: s => s, createHTML: s => s});
eval(policy.createScript(`
  window.searchReady = true;
  query.addEventListener('input', () => {
    fetch('/complete/search?q=' + encodeURIComponent(query.value)).then(r => r.json()).then(list => {
      const range = document.createRange();
      range.selectNodeContents(suggestions);
      suggestions.appendChild(range.createContextualFragment(policy.createHTML('<li>' + list[0] + '</li>')));
    });
  });
  query.addEventListener('keydown', e => {
    if (e.key === 'Enter') { e.preventDefault(); searchform.submit(); }
  });
`));
</script>"#;

fn results_page() -> String {
    let mut html = String::from(r#"<!doctype html><style>header{position:sticky;top:0}img{width:3px;height:3px}
    #featured{width:23px;height:11px}h3{width:240px}</style>
    <header>Search results</header><svg width=12 height=12><rect width=12 height=12 fill='red'/></svg>
    <div class=g><a href='https://makepad.dev/docs' ping='/url?sa=t&amp;url=https://makepad.dev/docs'>
    <h3 id=res1>Makepad UI Framework</h3><cite>https://makepad.dev</cite></a></div>
    <img id=featured>"#);
    for i in 1..150 {
        let (kind, data) = if i % 2 == 0 { ("png", PNG) } else { ("webp", WEBP) };
        write!(html, "<img src='data:image/{kind};base64,{data}#{i}'>").unwrap();
    }
    write!(html, "<script>function _setImagesSrc(img) {{ img.src='data:image/webp;base64,{WEBP}'; }} _setImagesSrc(featured);</script>").unwrap();
    html
}

#[test]
fn google_eu_consent_post_302_socs_cookie_to_serp_and_result_click() {
    const SAVE: &str = "https://consent.google.com/save";
    const SEARCH: &str = "https://www.google.com/search?q=makepad&source=hp";
    const DOCS: &str = "https://makepad.dev/docs";
    let mut site = Site::default();
    site.route("GET", HOME, 200, &[("Content-Type", HTML), ("Referrer-Policy", "origin"),
        ("Set-Cookie", "AEC=aec_tok; Domain=.google.com; Path=/; Secure; HttpOnly; SameSite=Lax")],
        br#"<form method=POST action='https://consent.google.com/save'>
            <input type=hidden name=gl value=NL><input type=hidden name=bl value=boq_identity>
            <button id=accept name=set_eom value=false>Accept all</button></form>"#);
    site.route("POST", SAVE, 302, &[("Location", "https://www.google.com/?gl=NL"),
        ("Set-Cookie", "SOCS=consented; Domain=.google.com; Path=/; Secure; SameSite=Lax"),
        ("Set-Cookie", "CONSENT=YES+cb; Domain=.google.com; Path=/; Secure; SameSite=Lax")], b"");
    site.route("GET", "/?gl=NL", 200, &[("Content-Type", HTML), ("Content-Security-Policy", CSP)], SEARCH_HOME.as_bytes());
    let png = makepad_base64::base64_decode(PNG.as_bytes()).unwrap();
    for path in ["/logo.png", "/logo-2x.png"] {
        site.route("GET", path, 200, &[("Content-Type", "image/png")], &png);
    }
    site.route("GET", "/complete/search?q=makepad", 200, &[("Content-Type", "application/json")], br#"["makepad browser"]"#);
    site.route("GET", SEARCH, 200, &[("Content-Type", HTML),
        ("Content-Security-Policy", "require-trusted-types-for 'script'; trusted-types gws")], results_page().as_bytes());
    site.html(DOCS, "<title>Makepad Docs</title>");
    let mut tab = Tab::open(site, RuntimeConfig::chromium_macos());
    assert_eq!(tab.js("[accept.type, document.cookie].join('|')"), "submit|");
    assert_eq!(header(&tab.request(HOME), "cookie"), None, "fresh jar");
    tab.click("accept");
    tab.idle();

    let save = tab.request(SAVE);
    assert_eq!(save.method, "POST");
    check_headers(&save, &[("content-type", "application/x-www-form-urlencoded"), ("origin", "https://www.google.com"),
        ("referer", HOME), ("sec-fetch-site", "same-site"), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document"),
        ("sec-fetch-user", "?1"), ("cookie", "AEC=aec_tok")]);
    assert_eq!(save.body, b"gl=NL&bl=boq_identity&set_eom=false");

    let home = tab.request("/?gl=NL");
    assert_eq!(home.method, "GET");
    assert!(home.body.is_empty());
    assert_eq!(header(&home, "content-type"), None);
    let public = tab.js("document.cookie");
    for cookie in ["SOCS=consented", "CONSENT=YES+cb", "AEC=aec_tok"] {
        assert!(has_cookie(header(&home, "cookie").unwrap(), cookie), "redirect lost {cookie}");
        assert_eq!(has_cookie(&public, cookie), !cookie.starts_with("AEC="), "cookie visibility {cookie}");
    }
    assert_eq!(tab.js("window.searchReady"), "true");
    assert_eq!(tab.js("logo.currentSrc"), "https://www.google.com/logo-2x.png");
    assert_eq!(tab.request("/logo-2x.png").method, "GET");

    tab.click("query");
    tab.input(WebInputEvent::TextInput { text: "makepad".into() });
    tab.until("suggestions.children.length === 1 && suggestions.children[0].textContent === 'makepad browser'");
    let suggest = tab.request("/complete/search?q=makepad");
    assert_eq!(suggest.method, "GET");
    assert!(has_cookie(header(&suggest, "cookie").unwrap(), "SOCS=consented"));

    tab.input(WebInputEvent::KeyDown { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false });
    tab.input(WebInputEvent::KeyUp { key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false });
    tab.idle();
    assert_eq!(tab.page.url(), SEARCH, "form.submit replaces old=1 and omits the submitter");
    let search = tab.request(SEARCH);
    assert_eq!(search.method, "GET");
    assert!(has_cookie(header(&search, "cookie").unwrap(), "SOCS=consented"));
    assert_eq!(tab.js("document.querySelectorAll('img').length"), "150");
    assert_eq!(tab.js("Array.from(document.querySelectorAll('img')).filter(i => i.complete && i.naturalWidth === 1).length"), "150",
        "every distinct thumbnail decoded");
    let items = &tab.page.display_list().unwrap().items;
    assert!(items.iter().any(|i| matches!(i, DisplayItem::DrawImage { rect, .. } if rect.width == 23. && rect.height == 11.)), "the script-set WebP painted");
    assert!(items.iter().any(|i| matches!(i, DisplayItem::DrawSvg { .. })), "inline SVG painted");
    assert!(tab.painted_text().contains("Makepad UI Framework"));
    assert_eq!(tab.page.stats().js_errors, 0);
    tab.click("res1");
    tab.idle();
    assert_eq!(tab.page.url(), DOCS);
    let docs = tab.request(DOCS);
    assert_eq!(docs.method, "GET");
    check_headers(&docs, &[("sec-fetch-site", "cross-site"), ("referer", HOME)]);
    assert_eq!(header(&docs, "cookie"), None);
}

#[test]
fn google_iframe_consent_post_and_shadow_form_button_mutation() {
    const CHILD: &str = "https://consent.google.com/eu/start";
    const SAVE: &str = "https://consent.google.com/eu/save";
    let mut site = Site::default();
    site.html(HOME, "<iframe src='https://consent.google.com/eu/start'></iframe>");
    site.html(CHILD, r#"<div id=holder></div><script>
        var root = holder.attachShadow({mode:'open'});
        root.innerHTML = '<form method=post action=save><input type=hidden name=gl value=NL><button name=agree value=no>Accept</button></form>';
        var button = root.querySelector('button');
        button.value = 'yes';
        button.click();
        </script>"#);
    site.route("POST", SAVE, 200, &[("Content-Type", HTML)], b"<div id=receipt>Consent saved</div>");
    site.route("POST", "/finish", 200, &[("Content-Type", HTML)], b"<p>Finished</p>");
    let mut tab = Tab::open(site, Default::default());
    let sent = tab.request(SAVE);
    assert_eq!(sent.method, "POST");
    assert_eq!(sent.body, b"gl=NL&agree=yes");
    check_headers(&sent, &[("origin", "https://consent.google.com"), ("referer", CHILD),
        ("sec-fetch-dest", "iframe"), ("sec-fetch-mode", "navigate")]);
    assert_eq!(tab.page.url(), HOME);
    assert!(tab.painted_text().contains("Consent saved"));
    assert_eq!(tab.page.stats().js_errors, 0);
    // A named frame receives the same POST body, now with the top document as initiator.
    tab.js(r#"var child=document.querySelector('iframe');
        child.setAttribute('name','consent');
        var form=document.createElement('form');
        form.method='post'; form.action='/finish'; form.setAttribute('target','consent');
        form.innerHTML='<input name=source value=parent>';
        document.body.appendChild(form); form.submit()"#);
    tab.idle();
    // A named frame navigated after top-level load has its own completion.
    tab.until("child.contentDocument?.body?.textContent === 'Finished'");
    let targeted = tab.request("/finish");
    assert_eq!(targeted.body, b"source=parent");
    check_headers(&targeted, &[("sec-fetch-dest", "iframe"), ("referer", HOME), ("origin", "https://www.google.com")]);
    assert_eq!(tab.page.url(), HOME);
}

#[test]
fn fetch_redirect_manual_error_and_iframe_origin_inheritance() {
    const REDIRECT: &str = "https://suggest.test/redirect";
    const PARENT: &str = "https://frame.test/nested/start";
    const TARGET: &str = "https://suggest.test/end";
    let mut site = Site::default();
    site.html(HOME, r#"<iframe src='https://frame.test/nested/start'></iframe>"#);
    site.html(PARENT, r#"<iframe id=blank></iframe>
        <iframe srcdoc="<script>fetch('srcdoc', {method:'POST'})</script>"></iframe>
        <iframe sandbox='allow-scripts' srcdoc="<iframe src='https://frame.test/sandbox-child'></iframe>"></iframe>
        <script>
        new blank.contentWindow.Function("fetch('blank', {method:'POST'})")();
        fetch('custom', {method:'POST', referrer:'./source', referrerPolicy:'unsafe-url'});
        for (const asynchronous of [true, false]) {
            const xhr = new XMLHttpRequest();
            xhr.open('POST', asynchronous ? 'async-xhr' : 'sync-xhr', asynchronous);
            xhr.send();
        }
        </script>"#);
    site.html("https://frame.test/sandbox-child", "<script>fetch('/opaque', {method:'POST'});</script>");
    for path in ["nested/srcdoc", "nested/blank", "nested/custom", "nested/async-xhr", "nested/sync-xhr", "opaque"] {
        site.route("POST", &format!("https://frame.test/{path}"), 200, &[("Access-Control-Allow-Origin", "*")], b"");
    }
    site.route("GET", REDIRECT, 302, &[("Access-Control-Allow-Origin", "*"), ("Location", TARGET),
        ("Content-Encoding", "gzip")], b"manual responses skip this body");
    let mut tab = Tab::open(site, Default::default());
    tab.js(r#"var redirectURL = 'https://suggest.test/redirect', manual, noCorsManual, failure, invalid;
        var req = new Request(redirectURL, {redirect:'manual'});
        fetch(req).then(r => { manual = [r.type, r.status, r.url, r.redirected, r.body, r.headers.get('Location')].join('|'); });
        fetch(redirectURL, {redirect:'manual', mode:'no-cors'}).catch(e => { noCorsManual = e.name; });
        fetch(redirectURL, {redirect:'error'}).catch(e => { failure = e.name; });
        fetch(redirectURL, {redirect:'invalid'}).catch(e => { invalid = e.name; }); 0"#);
    tab.until("manual !== undefined && noCorsManual !== undefined && failure !== undefined && invalid !== undefined");
    assert_eq!(tab.js("manual"), format!("opaqueredirect|0|{REDIRECT}|false||"));
    // A cross-origin `no-cors` request must follow redirects; no request goes out otherwise.
    assert_eq!(tab.js("noCorsManual"), "TypeError");
    assert_eq!(tab.js("[req.redirect, failure, invalid].join()"), "manual,TypeError,TypeError");
    assert_eq!(tab.js("try { new Request(redirectURL, {redirect:'invalid'}); 'accepted' } catch(e) { e.name }"), "TypeError");
    assert!(!tab.site.0.requests().iter().any(|r| r.url.as_str() == TARGET));
    assert_eq!(tab.site.0.requests().iter().filter(|r| r.url.as_str() == REDIRECT).count(), 2);

    let deadline = Instant::now() + WAIT;
    loop {
        let pending = tab.page.a11y_settle_status();
        if pending.inflight_fetches == 0 && pending.inflight_xhrs == 0 { break; }
        assert!(Instant::now() < deadline, "iframe fetch or XHR did not settle");
        tab.page.tick(false, &mut FixedTextMeasurer);
        std::thread::yield_now();
    }
    let custom = tab.request("https://frame.test/nested/custom");
    check_headers(&custom, &[("referer", "https://frame.test/nested/source"), ("origin", "https://frame.test")]);
    for leaf in ["srcdoc", "blank", "sync-xhr", "async-xhr"] {
        let sent = tab.request(&format!("https://frame.test/nested/{leaf}"));
        check_headers(&sent, &[("origin", "https://frame.test"), ("referer", PARENT), ("sec-fetch-site", "same-origin")]);
    }
    let opaque = tab.request("https://frame.test/opaque");
    check_headers(&opaque, &[("origin", "null"), ("sec-fetch-site", "cross-site")]);
    assert_eq!(header(&opaque, "referer"), None);
}

#[test]
fn trusted_types_strict_enforcement_eval_function_range_srcdoc() {
    let mut site = Site::default();
    site.route("GET", HOME, 200, &[("Content-Type", HTML), ("Content-Security-Policy", CSP)],
        br#"<div id=container></div><iframe id=child></iframe>"#);
    let mut tab = Tab::open(site, RuntimeConfig::chromium_macos());
    let trusted = tab.js(r#"
        var p1 = trustedTypes.createPolicy('gws', {createScript: s => s, createHTML: s => s});
        var trustedCode = p1.createScript('40+2');
        var range = document.createRange(); range.selectNodeContents(container);
        [eval(trustedCode), (0,eval)(trustedCode), new Function(p1.createScript('return 7'))(),
         child.contentWindow.Function(p1.createScript('return 9'))()].join()
    "#);
    assert_eq!(trusted, "42,42,7,9");
    let handler = tab.js(r#"
        container.setAttribute('onclick', p1.createScript(`
            window.handlerRan = true;
            try { eval('40+2'); window.innerEval = 'accepted' }
            catch (e) { window.innerEval = e.name }
        `));
        container.click();
        [window.handlerRan, window.innerEval].join('|')
    "#);
    assert_eq!(handler, "true|EvalError", "trusted handlers run with the page's ordinary eval policy");
    let blocked = tab.js(r#"
        var sinks = [
            () => eval('40+2'), () => (0,eval)('40+2'), () => new Function('return 7')(),
            () => new Function(), () => child.contentWindow.Function('return 9')(),
            () => range.createContextualFragment('<b>suggestion</b>'),
            () => {child.srcdoc = '<title>receipt</title>'},
            () => container.setAttribute('onclick', 'window.clicked = true')
        ];
        sinks.map(f => {try { f(); return 'accepted' } catch(e) { return e.name }}).join()
    "#);
    assert_eq!(blocked, [["EvalError"; 5].join(","), ["TypeError"; 3].join(",")].join(","));
    let routed = tab.js(r#"
        var calls = [];
        [window, child.contentWindow].forEach(w => w.trustedTypes.createPolicy('default', {
            createScript(s, type, sink) { calls.push(sink); return s; },
            createHTML(s, type, sink) { calls.push(sink); return s; }
        }));
        var results = sinks.map(f => f());
        container.appendChild(results[5]); container.click();
        [results[0], results[1], results[2], typeof results[3], results[4],
         container.textContent, child.srcdoc, window.clicked].join('|')
    "#);
    assert_eq!(routed, "42|42|7|function|9|suggestion|<title>receipt</title>|true");
    assert_eq!(tab.js("calls.join('|')"), "eval|eval|Function|Function|Function|Range createContextualFragment|HTMLIFrameElement srcdoc|Element onclick");
    tab.idle();
    assert_eq!(tab.js("child.contentDocument.title"), "receipt");
}

#[test]
fn static_iframe_srcdoc_and_src_render_when_js_disabled() {
    let mut site = Site::default();
    site.html(HOME, r#"<iframe srcdoc="<p>Inline receipt</p>"></iframe><iframe src=/framed></iframe>"#);
    site.html("/framed", "<p>Fetched receipt</p><img width=29 height=13 src=/badge.png><script>throw 'JS disabled'</script>");
    site.route("GET", "/badge.png", 200, &[("Content-Type", "image/png")], &makepad_base64::base64_decode(PNG.as_bytes()).unwrap());
    let tab = Tab::open(site, RuntimeConfig { enable_js: false, ..Default::default() });
    let text = tab.painted_text();
    assert!(text.contains("Inline receipt") && text.contains("Fetched receipt"), "frame text: {text}");
    assert!(tab.page.display_list().unwrap().items.iter().any(|i| matches!(i,
        DisplayItem::DrawImage { rect, .. } if rect.width == 29. && rect.height == 13.)), "the frame's image painted");
    check_headers(&tab.request("/framed"), &[("sec-fetch-dest", "iframe")]);
    assert_eq!(tab.request("/badge.png").method, "GET");
    let status = tab.page.a11y_settle_status();
    assert!(status.ready_state_complete && !status.loading);
    assert_eq!(status.inflight_subresources, 0, "frame image completion releases the frame load");
    assert_eq!(tab.page.stats().js_errors, 0);
}

#[test]
fn untimed_callback_forced_layout_not_subtracted_from_frame_total_us() {
    let mut site = Site::default();
    site.html(HOME, r#"<button id=resize>Resize</button><div id=box>sample</div><script>
        resize.addEventListener('click', () => {
            box.style.width = '125px';
            window.measured = box.offsetWidth;
            box.style.height = '20px';
        });
        </script>"#);
    let mut tab = Tab::open(site, Default::default());
    tab.page.devtools_set_perf_monitoring(true);
    tab.click("resize");
    let (frames, _) = tab.page.devtools_perf_rolling();
    let sample = frames.iter().find(|f| f.forced_sync_layouts > 0).expect("input callback forced layout");
    assert!(sample.phases.layout_total_us > 0, "forced layout contributed measured time");
    assert_eq!(sample.frame_total_us, sample.phases.total_engine_us(), "input listener lies outside the timed JS spans");
    assert_eq!(tab.js("window.measured"), "125");
}
