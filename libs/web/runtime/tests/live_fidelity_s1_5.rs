#![forbid(unsafe_code)]

use makepad_web_net::{diag, MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, SharedCookieJar};
use makepad_web_types::{FixedTextMeasurer, MockGpuBackend, PageCommand, PageEvent, Size, Web3dPermissionStore, WebGpuPolicy, WebInputEvent};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BASE: &str = "https://www.site.test/";
const WAIT: Duration = Duration::from_secs(3);

fn url(s: &str) -> Url { Url::parse(s).unwrap() }

fn route(mock: &mut MockTransport, address: &str, status: u16, mime: &str, body: &str, headers: &[(&str, &str)]) {
    let mut res = RawHttpResponse::new(status, body.as_bytes());
    res.headers.push(("Content-Type".into(), mime.into()));
    res.headers.extend(headers.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    mock.insert("GET", &url(address), res);
}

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
        let page = PageSession::with_transport(Size::new(800., 400.), config, Network(mock.clone()));
        Self { page, mock, wake }
    }
    fn send(&mut self, cmd: PageCommand) -> Vec<RuntimeEvent> { self.page.handle_command(cmd, &mut FixedTextMeasurer) }
    fn idle(&mut self) { self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT); }
    fn load(&mut self, html: &str) {
        self.send(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() });
        self.idle();
    }
    fn eval(&mut self, script: &str) -> String {
        self.send(PageCommand::EvalJs { id: 1, source: script.into() }).into_iter().find_map(|e| {
            if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
                assert!(ok, "eval threw {value} in {script}");
                Some(value)
            } else { None }
        }).expect("EvalResult")
    }
    fn wait_js(&mut self, condition: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            self.page.poll(&mut FixedTextMeasurer);
            if self.eval(condition) == "true" { break; }
            self.wake.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect(condition);
        }
    }
    fn request(&self, path: &str) -> RawHttpRequest {
        self.mock.requests().into_iter().find(|r| r.url.path() == path).unwrap_or_else(|| panic!("missing request for {path}"))
    }
    fn enter(&mut self, down: bool) {
        let key = "Enter".to_string();
        let code = key.clone();
        let event = if down { WebInputEvent::KeyDown { key, code, ctrl: false, alt: false, shift: false, meta: false } }
            else { WebInputEvent::KeyUp { key, code, ctrl: false, alt: false, shift: false, meta: false } };
        self.send(PageCommand::Input(event));
        self.idle();
    }
}

fn header<'a>(req: &'a RawHttpRequest, key: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

fn cookie_tab(mock: MockTransport, site: &str, fields: &[&str]) -> (Tab, Arc<SharedCookieJar>) {
    let jar = Arc::new(SharedCookieJar::in_memory());
    for field in fields { assert!(jar.lock().unwrap().set_cookie(&url(site), field)); }
    let config = RuntimeConfig { shared_cookies: Some(jar.clone()), ..Default::default() };
    (Tab::new(mock, config), jar)
}

#[test]
fn diag_runtime_logs_js_throw_and_subresource_failures() {
    let mut mock = MockTransport::default();
    let doc = "https://www.site.test/?q=SECRET_Q";
    route(&mut mock, doc, 200, "text/html", r#"
        <script>document.cookie='SID=SECRET_CK'; console.warn(location.search); console.error(document.cookie)</script>
        <script>throw document.cookie</script><script>null.missingProp</script>
        <script>throw new Error('network https://site.test/a?q=SECRET_Q SID=SECRET_CK')</script>
        <script src='/fail.js?q=SECRET_Q'></script>
        <script>var f=false,x=false; fetch('/fetch?q=SECRET_Q').then(()=>f=true);
        var req=new XMLHttpRequest(); req.onloadend=()=>x=true; req.open('GET','/xhr?q=SECRET_Q'); req.send()</script>"#, &[]);
    for path in ["fetch", "xhr"] {
        route(&mut mock, &format!("{BASE}{path}?q=SECRET_Q"), 404, "text/plain", "missing", &[]);
    }
    let (_, lines) = diag::capture_diag(|| {
        let mut tab = Tab::new(mock, Default::default());
        tab.send(PageCommand::Navigate { url: doc.into() });
        tab.idle();
        tab.wait_js("f && x");
    });
    let text = lines.join("\n");
    for token in ["kind=console.warn level=2", "kind=console.error level=3", "args=1 len=", "kind=uncaught-exception",
        "err=NonError(string)", "err=TypeError:", "err=Error: network https://site.test/a?qlen=", "SID=<redacted>",
        "res-fail kind=script", "res-fail kind=fetch", "res-fail kind=xhr"] {
        assert!(text.contains(token), "missing {token} in {text}");
    }
    assert!(lines.iter().filter(|l| l.contains(" js-console kind=console.")).all(|l| !l.contains("msg=")));
    assert!(!text.contains("SECRET_Q") && !text.contains("SECRET_CK"), "{text}");
}

#[test]
fn no_cors_subresources_send_and_store_same_site_subdomain_cookies() {
    let mut mock = MockTransport::default();
    let mut html = String::new();
    for (tag, src, mime, body) in [("img","https://sub.site.test/p.svg","image/svg+xml","<svg/>"),
        ("script","https://api.site.test/a.js","text/javascript","void 0")] {
        route(&mut mock, src, 200, mime, body, &[("Set-Cookie","sub=2; Domain=site.test; Path=/; SameSite=Lax")]);
        html.push_str(&format!("<{tag} src='{src}'></{tag}>"));
    }
    let (mut tab, jar) = cookie_tab(mock, BASE, &["sid=1; Domain=site.test; Path=/; SameSite=Lax"]);
    tab.load(&html);
    for path in ["/p.svg", "/a.js"] {
        let r = tab.request(path);
        assert!(header(&r, "cookie").unwrap().contains("sid=1"));
        assert_eq!(header(&r, "sec-fetch-mode"), Some("no-cors"));
    }
    assert!(jar.lock().unwrap().cookie_header(&url(BASE)).contains("sub=2"));
}

#[test]
fn no_cors_cross_site_subresource_respects_samesite() {
    let src = "https://third.test/p.svg";
    let mut mock = MockTransport::default();
    route(&mut mock, src, 200, "image/svg+xml", "<svg/>", &[
        ("Set-Cookie", "c=3; SameSite=Lax"), ("Set-Cookie", "d=4; SameSite=None; Secure")]);
    let (mut tab, jar) = cookie_tab(mock, src, &["a=1; SameSite=Lax", "b=2; SameSite=None; Secure"]);
    tab.load(&format!("<img src='{src}'>"));
    assert_eq!(header(&tab.request("/p.svg"), "cookie"), Some("b=2"));
    let stored = jar.lock().unwrap().cookie_header(&url(src));
    assert!(stored.contains("d=4") && !stored.contains("c=3"), "{stored}");
}

#[test]
fn crossorigin_anonymous_vs_use_credentials_on_script_and_img() {
    let mut mock = MockTransport::default();
    let mut html = String::new();
    for (attr, key) in [("anonymous", "anon"), ("use-credentials", "cred")] {
        for (tag, ext, mime, body) in [("script", "js", "text/javascript", "window.ran=(window.ran||0)+1"),
            ("img", "svg", "image/svg+xml", "<svg/>")] {
            let src = format!("https://sub.site.test/{key}.{ext}");
            route(&mut mock, &src, 200, mime, body, &[("Access-Control-Allow-Origin","https://www.site.test"),
                ("Access-Control-Allow-Credentials","true")]);
            html.push_str(&format!("<{tag} crossorigin='{attr}' src='{src}'></{tag}>"));
        }
    }
    route(&mut mock, "https://sub.site.test/denied.js", 200, "text/javascript", "window.deniedRan=true",
        &[("Access-Control-Allow-Origin","https://www.site.test")]);
    html.push_str("<script crossorigin='use-credentials' src='https://sub.site.test/denied.js'></script>");
    let (mut tab, _) = cookie_tab(mock, BASE, &["sid=1; Domain=site.test"]);
    tab.load(&html);
    for key in ["anon", "cred"] {
        for ext in ["js", "svg"] {
            let r = tab.request(&format!("/{key}.{ext}"));
            assert_eq!(header(&r, "sec-fetch-mode"), Some("cors"));
            assert_eq!(header(&r, "cookie"), (key == "cred").then_some("sid=1"));
        }
    }
    assert_eq!(tab.eval("[ran,typeof window.deniedRan].join()"), "2,undefined");
}

fn navigation_tab(html: &str) -> Tab {
    let mut mock = MockTransport::default();
    for path in ["first", "search?q=rust", "stale?", "stale"] {
        route(&mut mock, &format!("{BASE}{path}"), 200, "text/html", "<title>arrived</title>", &[]);
    }
    let mut tab = Tab::new(mock, Default::default());
    tab.load(html);
    tab
}

#[test]
fn location_navigate_preserves_sec_fetch_user_after_activation_consumed() {
    let mut tab = navigation_tab(r#"<input id=q><script>q.focus();
        q.onkeydown=()=>{ window.open('about:blank'); location.href='/search?q=rust' }</script>"#);
    tab.enter(true);
    let req = tab.request("/search");
    assert_eq!(req.url.query(), Some("q=rust"));
    assert_eq!(header(&req, "sec-fetch-user"), Some("?1"));
}

#[test]
fn leave_clears_pending_form_submit_preventing_double_nav() {
    let mut tab = navigation_tab(r#"<form id=f action='/stale'><input id=q></form><script>
        q.focus(); q.onkeydown=e=>{e.preventDefault(); f.submit(); location.assign('/first')}</script>"#);
    tab.enter(true);
    assert_eq!(tab.eval("location.pathname"), "/first");
    let requests = tab.mock.requests();
    assert_eq!(requests.iter().filter(|r| r.url.path() == "/first").count(), 1);
    assert!(!requests.iter().any(|r| r.url.path() == "/stale"));
}

#[test]
fn html_form_element_prototype_owns_submit_and_action() {
    let mut tab = navigation_tab("<input id=q><script>q.focus();q.onkeyup=()=>location.assign('/first')</script>");
    assert_eq!(tab.eval(r#"
        var names=['submit','requestSubmit','reset','elements','action','method','enctype'];
        names.every(n=>HTMLFormElement.prototype.hasOwnProperty(n) && !(n in HTMLElement.prototype))
        && typeof Object.getOwnPropertyDescriptor(HTMLFormElement.prototype,'action').get==='function'
        && HTMLElement.prototype.hasOwnProperty('click') && HTMLInputElement.prototype.hasOwnProperty('form')
    "#), "true");
    tab.enter(false);
    assert_eq!(header(&tab.request("/first"), "sec-fetch-user"), Some("?1"));
}

#[test]
fn runtime_config_timezone_propagates_to_page_and_iframe() {
    let mut tab = Tab::new(MockTransport::default(), Default::default());
    tab.page.set_timezone(Some("Europe/Amsterdam".into()));
    let dates = "[Intl.DateTimeFormat().resolvedOptions().timeZone,new Date('2026-01-15').getTimezoneOffset(),new Date('2026-07-15').getTimezoneOffset()].join()";
    tab.load(&format!(r#"<iframe id=f srcdoc="<script>document.title={dates}</script>"></iframe>"#));
    assert_eq!(tab.eval(dates), "Europe/Amsterdam,-60,-120");
    assert_eq!(tab.eval("f.contentDocument.title"), "Europe/Amsterdam,-60,-120");
    tab.page.set_timezone(None);
    assert_eq!(tab.eval(dates), "UTC,0,0");
}

/// A Safari page that may ask for 3D graphics.
fn gpu_config(store: Arc<Web3dPermissionStore>) -> RuntimeConfig {
    RuntimeConfig { web_gpu_policy: WebGpuPolicy::PromptPerOrigin, gpu_backend: Some(Arc::new(MockGpuBackend::new())),
        web_3d_permissions: Some(store), ..RuntimeConfig::safari_macos() }
}

#[test]
fn safari_profile_hides_blink_globals_and_navigator_gpu() {
    let mut tab = Tab::new(MockTransport::default(), gpu_config(Arc::default()));
    tab.load("<body>");
    assert_eq!(tab.eval(r#"
        [typeof trustedTypes,typeof WebTransport,typeof requestIdleCallback,typeof cancelIdleCallback,
         typeof IdleDeadline,typeof Error.captureStackTrace,'captureStackTrace' in Error,'gpu' in navigator].join()
    "#), "undefined,undefined,undefined,undefined,undefined,undefined,false,false");
}

#[test]
fn safari_profile_webidl_tags_descriptors_frozen_languages_and_geometry() {
    let mut tab = Tab::new(MockTransport::default(), RuntimeConfig::safari_macos());
    tab.load("<body>");
    assert_eq!(tab.eval("[navigator,screen,screen.orientation,crypto,navigator.plugins,console].map(v=>Object.prototype.toString.call(v)).join()"),
        "[object Navigator],[object Screen],[object ScreenOrientation],[object Crypto],[object PluginArray],[object console]");
    assert_eq!(tab.eval(r#"
        var d=Object.getOwnPropertyDescriptor(Navigator.prototype,'webdriver');
        var illegal; try { d.get.call({}) } catch(e) { illegal=e.name }
        [Object.getOwnPropertyNames(navigator).join(),d.get.name,d.enumerable,d.configurable,d.set,
         illegal,Object.isFrozen(navigator.languages),navigator.languages===navigator.languages].join('|')
    "#), "|get webdriver|true|true||TypeError|true|true");
    assert_eq!(tab.eval(r#"
        var orient=screen.orientation, count=0; orient.addEventListener('change',()=>count++);
        orient.dispatchEvent(new Event('change'));
        [orient===screen.orientation,orient instanceof EventTarget,orient.type,orient.angle,count].join()
    "#), "true,true,landscape-primary,0,1");
    assert_eq!(tab.eval("[outerWidth-innerWidth,outerHeight-innerHeight,screen.availHeight,screenX,screenY,screenLeft,screenTop].join()"),
        "0,88,805,24,25,24,25");
}

#[test]
fn webgl_default_allow_exposes_safari_strings_and_respects_deny() {
    let store = Arc::new(Web3dPermissionStore::new());
    store.set_webgl_default_allow(true);
    let mut tab = Tab::new(MockTransport::default(), gpu_config(store.clone()));
    let html = "<canvas id=a></canvas><canvas id=b></canvas>";
    tab.load(html);
    assert_eq!(tab.eval(r#"
        var gl=a.getContext('webgl'), gl2=b.getContext('webgl2'), ext=gl.getExtension('WEBGL_debug_renderer_info');
        [gl instanceof WebGLRenderingContext,gl2 instanceof WebGL2RenderingContext,gl.getParameter(gl.VENDOR),
         gl.getParameter(gl.RENDERER),gl.getParameter(gl.VERSION),gl2.getParameter(gl2.VERSION),
         gl.getParameter(ext.UNMASKED_VENDOR_WEBGL),gl.getParameter(ext.UNMASKED_RENDERER_WEBGL),'gpu' in navigator].join('|')
    "#), "true|true|WebKit|WebKit WebGL|WebGL 1.0|WebGL 2.0|Apple Inc.|Apple GPU|false");
    store.revoke_origin("https://www.site.test");
    tab.load(html);
    assert_eq!(tab.eval("a.getContext('webgl')===null && b.getContext('webgl2')===null && !('gpu' in navigator)"), "true");
}
