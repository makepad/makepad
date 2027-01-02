use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{NavigationInitiator, PageSession, PopupAction, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);

#[derive(Default)]
struct Site {
    mock: MockTransport,
    holds: HashMap<String, mpsc::Receiver<()>>,
}
impl Site {
    fn route(&mut self, path: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let url = Url::parse_with_base(path, &Url::parse(BASE).unwrap()).unwrap();
        let mut response = RawHttpResponse::new(status, body);
        response.headers = headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        self.mock.insert("GET", &url, response);
    }
    fn js(&mut self, path: &str, source: &str) {
        self.route(path, 200, &[("Content-Type", "text/javascript")], source.as_bytes());
    }
    fn hold(&mut self, path: &str) -> mpsc::Sender<()> {
        let (release, wait) = mpsc::channel();
        self.holds.insert(path.into(), wait);
        release
    }
    fn tab(self, config: RuntimeConfig) -> Tab {
        let (wake, wakes) = mpsc::channel();
        let mock = Arc::new(self.mock);
        let transport = Transport { mock: mock.clone(), holds: Mutex::new(self.holds), wake: wake.clone() };
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..config };
        let page = PageSession::with_transport(Size::new(800., 400.), config, transport);
        Tab { mock, page, wakes, console: Vec::new() }
    }
    fn page(self, html: &str) -> Tab {
        let mut tab = self.tab(Default::default());
        tab.load(BASE, html);
        tab
    }
}
struct Transport {
    mock: Arc<MockTransport>,
    holds: Mutex<HashMap<String, mpsc::Receiver<()>>>,
    wake: mpsc::Sender<()>,
}
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let response = self.mock.round_trip(req, limits);
        let wait = self.holds.lock().unwrap().remove(req.url.path());
        if let Some(wait) = wait {
            let _ = self.wake.send(());
            wait.recv_timeout(WAIT).map_err(|_| NetError::InvalidHttp("held response was not released"))?;
        }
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
    fn load(&mut self, base: &str, html: &str) {
        self.console.clear();
        self.command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() });
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).unwrap()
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
            if ready(self) { return; }
            self.wakes.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("waiting for {description}, console {:?}", self.console));
        }
    }
    fn until(&mut self, expression: &str) {
        self.wait(expression, |tab| tab.eval(expression) == "true");
    }
    fn requested(&mut self, path: &str) {
        self.wait(path, |tab| tab.mock.requests().iter().any(|r| r.url.path() == path));
    }
    fn clean(&self) {
        assert_eq!(self.page.stats().js_errors, 0, "console {:?}", self.console);
        assert!(!self.console.iter().any(|(level, _)| *level >= 3), "console {:?}", self.console);
    }
}

#[test]
fn m5a_p2_fonts_tech_oblique_quoted_family_doc_receiver_and_waits_gc() {
    // The first face finishes while the second response is held. When CSS removes the rules,
    // the still-pending set.load(), by itself, must keep the first face alive.
    let mut site = Site::default();
    let mut sfnt = [0u8; 84];
    sfnt[..12].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0]);
    sfnt[12..16].copy_from_slice(b"head");
    sfnt[23] = 28;
    sfnt[27] = 54;
    sfnt[46..48].copy_from_slice(&1000u16.to_be_bytes());
    for path in ["/first", "/second"] { site.route(path, 200, &[], &sfnt); }
    let release = site.hold("/second");
    let mut t = site.tab(Default::default());
    t.page.set_stress_gc(true);
    t.load(BASE, r#"<style id="rules">
        @font-face { font-family: Wait; src:url(/first) format("woff2") tech(variations); font-style: oblique 14deg; unicode-range:U+0041 }
        @font-face { font-family: Wait; src:url(/second) format("woff2") tech(features-opentype); font-style: oblique -10deg 20deg; unicode-range:U+0042 }
        </style>"#);
    assert_eq!(t.eval(&format!("new FontFace(\"'QuotedFam'\",new Uint8Array({sfnt:?})).family")), "QuotedFam");
    assert_eq!(t.eval("try { Reflect.get(Document.prototype, 'fonts', document.createElement('div')); false } catch(e) { e instanceof TypeError }"), "true");
    t.eval("var faces; document.fonts.load('italic 16px Wait','AB').then(fs=>faces=fs,e=>faces=e.name)");
    t.requested("/second");
    t.until("document.fonts.check('italic 16px Wait','A')");
    t.eval("document.querySelector('#rules').textContent='@font-face {font-family:Flat;src:url(/flat);font-style:oblique 0deg}'");
    assert_eq!(t.eval("Array.from(document.fonts).map(f=>[f.family,f.style].join()).join()"), "Flat,normal");
    t.page.collect_garbage();
    release.send(()).unwrap();
    t.until("faces !== undefined");
    assert_eq!(t.eval("faces.map(f=>[f.family,f.style,f.status].join()).join('|')"), "Wait,oblique 14deg,loaded|Wait,oblique -10deg 20deg,loaded");
    t.clean();
}

#[test]
fn module_script_inline_external_and_nomodule() {
    let mut site = Site::default();
    site.js("/ext.js", "log.push(this===undefined && document.currentScript===null ? 'external' : 'wrong')");
    site.route("/missing.js", 404, &[], b"");
    site.js("/broken.js", "export const =");
    // WHATWG HTML §4.12.1.1: inline module scripts never fire `load`; parse/link/eval
    // errors report an ErrorEvent to `window` rather than firing `<script onerror>`.
    let mut t = site.page(r#"<script>var log=[], loads=[], errors=[], winErrors=[];
        window.addEventListener('error', e => winErrors.push(e.error && e.error.name));</script>
        <script nomodule src="/unwanted.js"></script><script nomodule>log.push('unwanted')</script>
        <script type="module" nomodule onload="loads.push('inline')">log.push(this===undefined && document.currentScript===null ? 'inline' : 'wrong')</script>
        <script type="module" onload="loads.push('external')" src="/ext.js"></script>
        <script type="module" onerror="errors.push('missing')" src="/missing.js"></script>
        <script type="module" onerror="errors.push('broken')" src="/broken.js"></script>"#);
    t.idle();
    assert_eq!(t.eval("[log.join(),loads.join(),errors.join(),winErrors.join()].join('|')"), "inline,external|external|missing|SyntaxError");
    assert!(!t.mock.requests().iter().any(|r| r.url.path() == "/unwanted.js"));
    // The parser's document.write path must also dispatch modules and ignore classic nomodule.
    t.load(BASE, r#"<script>var marks=[];
        document.write('<script nomodule>marks.push("classic")<\/script>');
        document.write('<script type="importmap">{"imports":{"written":"./ext.js"}}<\/script>');
        document.write('<script type="module" nomodule>import "written";marks.push("module")<\/script>');
        var log=marks;</script>"#);
    t.until("marks.includes('module')");
    assert_eq!(t.eval("marks.join()"), "external,module");
    t.clean();
}

#[test]
fn module_defer_execution_order_interleaved_with_classic_defer_and_dcl() {
    let mut site = Site::default();
    site.js("/d1.js", "log.push('d1')");
    site.js("/d2.js", "log.push('d2')");
    site.js("/m1.js", "import './dep.js'; log.push('m1')");
    site.js("/dep.js", "");
    let release = site.hold("/d1.js");
    let mut t = site.page(r#"<script>var log=['blocking'];document.addEventListener('DOMContentLoaded',()=>log.push('DCL'));window.onload=()=>log.push('load')</script>
        <script defer src="/d1.js"></script><script type="module" src="/m1.js"></script>
        <script type="module">log.push('inline-mod')</script><script defer src="/d2.js"></script>"#);
    t.requested("/dep.js");
    assert_eq!(t.eval("log.join()"), "blocking");
    release.send(()).unwrap();
    t.idle();
    assert_eq!(t.eval("log.join()"), "blocking,d1,m1,inline-mod,d2,DCL,load");
    t.clean();
}

#[test]
fn module_async_executes_independently_of_parser() {
    let mut site = Site::default();
    site.js("/slow.js", "log.push('defer')");
    site.js("/fast.js", "import {value} from './helper.js';log.push(value)");
    site.js("/helper.js", "export const value='async'");
    site.js("/blocking.js", "log.push('parser')");
    let defer = site.hold("/slow.js");
    let parser = site.hold("/blocking.js");
    let mut t = site.page(r#"<script>var log=[]</script><script type="module" src="/slow.js"></script>
        <script async type="module" src="/fast.js"></script><script src="/blocking.js"></script>"#);
    t.until("log.length>0");
    assert_eq!(t.eval("[log.join(),document.readyState].join()"), "async,loading");
    parser.send(()).unwrap();
    t.until("log.includes('parser')");
    defer.send(()).unwrap();
    t.idle();
    assert_eq!(t.eval("log.join()"), "async,parser,defer");
    t.clean();
}

#[test]
fn module_shared_singleton_circular_live_bindings_and_hoisted_fns() {
    let mut site = Site::default();
    site.js("/store.js", "import {initial} from './cycle.js';export function seed(){return 2} export let count=initial;export function inc(){count++}starts++");
    site.js("/cycle.js", "import {seed} from './store.js';export const initial=seed()");
    let mut t = site.page(r#"<script>var log=[],starts=0</script>
        <script type="module">import {count,inc} from './store.js';log.push(count);inc();log.push(count)</script>
        <script type="module">import {count} from './store.js';log.push(count)</script>"#);
    t.idle();
    assert_eq!(t.eval("[log.join(),starts].join('|')"), "2,3,3|1");
    assert_eq!(t.mock.requests().iter().filter(|r| r.url.path() == "/store.js").count(), 1);
    t.clean();
}

#[test]
fn import_map_imports_scopes_prefix_backtrack_block_and_merge() {
    let mut site = Site::default();
    site.js("/pkg.js", "export default 'top'");
    site.js("/private/scoped.js", "export default 'scope'");
    site.js("/lib/tool.js", "export default 'tool'");
    site.js("/extra.js", "export default 'extra'");
    site.js("/area/main.js", "import scoped from 'pkg';import tool from 'lib/tool.js';import extra from 'extra';log.push(scoped,tool,extra)");
    let mut t = site.page(r#"<script>var log=[], errors=[], mapFailed=false</script>
        <script type="importmap">{"imports":{"pkg":"./pkg.js","lib/":"./lib/","blocked":null},"scopes":{"/area/":{"pkg":"./private/scoped.js"}}}</script>
        <script type="importmap">{"imports":{"pkg":"./replaced.js","extra":"./extra.js","invalid":"bare-value"}}</script>
        <script type="importmap" src="/external-map.json" onerror="mapFailed=true"></script>
        <script type="module">import top from 'pkg';log.push(top);
            for (const spec of ['blocked','lib/../../escape.js','invalid']) {
                try { import.meta.resolve(spec); } catch(e) { errors.push(e.name); }
            }</script>
        <script type="module" src="/area/main.js"></script>"#);
    t.idle();
    assert_eq!(t.eval("[log.join(),errors.join(),mapFailed].join('|')"), "top,scope,tool,extra|TypeError,TypeError,TypeError|true");
    assert!(!t.mock.requests().iter().any(|r| matches!(r.url.path(), "/external-map.json" | "/replaced.js" | "/escape.js")));
}

#[test]
fn import_meta_url_and_resolve_inline_and_external() {
    let mut site = Site::default();
    site.route("/start.js", 302, &[("Location","/dist/final.mjs")], b"");
    site.js("/dist/final.mjs", "log.push(import.meta.url, import.meta.resolve('./x.js'), import.meta.resolve('mapped-pkg'), Object.getPrototypeOf(import.meta)===null)");
    let mut t = site.page(r#"<base href="/base/"><script>var log=[]</script>
        <script type="importmap">{"imports":{"mapped-pkg":"./mapped.js"}}</script>
        <script type="module">log.push(import.meta.url, import.meta.resolve('./x.js'), Object.getPrototypeOf(import.meta)===null)</script>
        <script type="module" src="/start.js"></script>"#);
    t.idle();
    assert_eq!(t.eval("log.join('|')"), "https://page.test/base/|https://page.test/base/x.js|true|https://page.test/dist/final.mjs|https://page.test/dist/x.js|https://page.test/base/mapped.js|true");
    t.clean();
}

#[test]
fn dynamic_import_from_classic_script_and_module_with_relative_and_importmap() {
    let mut site = Site::default();
    site.js("/sub/entry.js", r#"export default function install() {
        document.addEventListener('feature', async () => {
            const leaf=await import('./leaf.js'), pkg=await import('bare-pkg');
            result=[Object.prototype.toString.call(leaf),leaf.default,pkg.val].join('|');
        }) }"#);
    site.js("/sub/leaf.js", "export default 'leaf'");
    site.js("/pkg.js", "export const val=9");
    let release = site.hold("/sub/entry.js");
    let mut t = site.page(r#"<script type="importmap">{"imports":{"bare-pkg":"./pkg.js"}}</script>
        <script>var installed=false,result='',loaded=false;window.onload=()=>loaded=true;
        (async()=>{const ns=await import('./sub/entry.js');ns.default();installed=true})()</script>"#);
    t.requested("/sub/entry.js");
    assert_eq!(t.eval("[document.readyState,loaded,installed].join()"), "complete,true,false");
    release.send(()).unwrap();
    t.until("installed");
    t.eval("document.dispatchEvent(new Event('feature'))");
    t.until("result!==''");
    assert_eq!(t.eval("result"), "[object Module]|leaf|9");
    t.clean();
}

#[test]
fn top_level_await_with_fetch_holds_dependent_module_and_dcl() {
    let mut site = Site::default();
    site.route("/cfg.json", 200, &[("Content-Type","application/json")], br#"{"msg":"loaded"}"#);
    site.js("/cfg.js", "log.push('start');const cfg=await (await fetch('/cfg.json')).json();export const msg=cfg.msg;log.push(msg)");
    let release = site.hold("/cfg.json");
    let mut t = site.page(r#"<p id="out"></p><script>var log=[];
        document.addEventListener('DOMContentLoaded',()=>log.push('DCL:'+document.querySelector('#out').textContent));
        window.onload=()=>log.push('load')</script><script type="module" src="/cfg.js"></script>
        <script type="module">import {msg} from './cfg.js';document.querySelector('#out').textContent=msg;log.push('dependent')</script>"#);
    t.requested("/cfg.json");
    assert_eq!(t.eval("[document.readyState,log.join()].join('|')"), "interactive|start");
    release.send(()).unwrap();
    t.idle();
    assert_eq!(t.eval("log.join()"), "start,loaded,dependent,DCL:loaded,load");
    t.clean();
}

#[test]
fn classic_script_error_details_follow_the_fetch_mode() {
    let mut site = Site::default();
    site.js("https://cdn.test/opaque.js", "throw new Error('private')");
    site.route("https://cdn.test/cors.js", 200, &[("Content-Type","text/javascript"),("Access-Control-Allow-Origin","*")],
        b"throw new Error('public')");
    let mut t = site.page(r#"<script>
        var errors = [];
        onerror = (msg, url, line, col, err) => {
            errors.push(err ? err.message : [msg, url, line, col, err === null].join(','));
            return true;
        }
    </script><script src="https://cdn.test/opaque.js"></script>
    <script crossorigin src="https://cdn.test/cors.js"></script>"#);
    t.idle();
    assert_eq!(t.eval("errors.join('|')"), "Script error.,,0,0,true|public");
}

#[test]
fn module_cors_enforcement_and_credentials_modes() {
    let mut site = Site::default();
    site.js("https://cdn.test/denied.js", "log.push('forbidden')");
    site.route("https://cdn.test/anon.js", 200, &[("Content-Type","text/javascript"),("Access-Control-Allow-Origin","*")], b"log.push('anon')");
    let cors = [("Content-Type","text/javascript"), ("Access-Control-Allow-Origin","https://page.test"), ("Access-Control-Allow-Credentials","true")];
    site.route("https://cdn.test/cred.js", 200, &cors, b"import './dep.js';log.push('cred')");
    site.route("https://cdn.test/dep.js", 200, &cors, b"log.push('dep')");
    site.js("/same.js", "log.push('same')");
    let mut t = site.tab(Default::default());
    t.load("https://cdn.test/", "<script>document.cookie='other=one; SameSite=None; Secure; Path=/'</script>");
    t.load(BASE, r#"<script>var log=[];document.cookie='local=two; Path=/'</script>
        <script type="module" src="https://cdn.test/denied.js" onerror="log.push('denied')"></script>
        <script type="module" src="https://cdn.test/anon.js"></script>
        <script type="module" src="https://cdn.test/cred.js" crossorigin="use-credentials"></script>
        <script type="module" src="/same.js"></script>"#);
    t.idle();
    assert_eq!(t.eval("log.join()"), "denied,anon,dep,cred,same");
    let requests = t.mock.requests();
    for (path, expected) in [("/denied.js",None),("/anon.js",None),("/cred.js",Some("other=one")),("/dep.js",Some("other=one")),("/same.js",Some("local=two"))] {
        let req = requests.iter().find(|r| r.url.path()==path).unwrap();
        let header = |key| req.headers.iter().find(|(k,_)| k.eq_ignore_ascii_case(key)).map(|(_,v)|v.as_str());
        assert_eq!(header("cookie"), expected, "cookies on {path}");
        if path != "/same.js" { assert_eq!(header("origin"), Some("https://page.test"), "CORS origin on {path}"); }
    }
}

#[test]
fn module_mime_type_enforcement() {
    let mut site = Site::default();
    site.route("/html", 200, &[("Content-Type","text/html")], b"log.push('wrong')");
    site.route("/plain", 200, &[("Content-Type","text/plain")], b"log.push('wrong')");
    site.route("/no-type", 200, &[], b"log.push('wrong')");
    site.route("/ok", 200, &[("Content-Type","text/javascript; charset=utf-8")], b"log.push('ok')");
    site.route("/app", 200, &[("Content-Type","application/javascript; charset=windows-1252")],
        "\u{feff}log.push('café')".as_bytes());
    site.route("/invalid-utf8", 200, &[("Content-Type","text/javascript; charset=windows-1252")], b"log.push('\xff')");
    let mut t = site.page(r#"<script>var log=[]</script>
        <script type="module" src="/html" onerror="log.push('html')"></script>
        <script type="module" src="/plain" onerror="log.push('plain')"></script>
        <script type="module" src="/no-type" onerror="log.push('missing')"></script>
        <script type="module" src="/ok"></script><script type="module" src="/app"></script>
        <script type="module" src="/invalid-utf8" onerror="log.push('invalid')"></script>"#);
    t.idle();
    assert_eq!(t.eval("log.join()"), "html,plain,missing,ok,café,invalid");
    assert!(t.console.iter().any(|(l,s)| *l>=3 && s.to_lowercase().contains("mime")), "MIME errors {:?}", t.console);
}

#[test]
fn module_data_url_and_blob_url_imports() {
    let mut t = Site::default().page(r#"<script type="module">
        import a from 'data:text/javascript,export%20default%207';
        const url=URL.createObjectURL(new Blob(['export const v=42'],{type:'text/javascript'}));
        const ns=await import(url); globalThis.result=[a,ns.v].join();
        URL.revokeObjectURL(url);
        </script>"#);
    t.idle();
    assert_eq!(t.eval("result"), "7,42");
    t.clean();
}

#[test]
fn module_syntax_link_and_eval_error_reporting() {
    let mut site = Site::default();
    site.js("/syntax.js", "export const =");
    site.js("/empty.js", "export const present=1");
    site.js("/link.js", "import {missing} from './empty.js';globalThis.wrong=missing");
    site.js("/throw.js", "throw new RangeError('evaluation failed')");
    // WHATWG HTML §4.12.1.1: module syntax, link, and evaluation errors report to
    // `window` via ErrorEvent (never `<script onerror>`).
    let mut t = site.page(r#"<script>var events=[],scriptErrors=[],reasons=[];
        window.addEventListener('error', e => events.push(e.error ? e.error.name : 'unknown'));
        document.addEventListener('DOMContentLoaded',()=>events.push('DCL'));window.onload=()=>events.push('load')</script>
        <script type="module" src="/syntax.js" onerror="scriptErrors.push('syntax')"></script>
        <script type="module" src="/link.js" onerror="scriptErrors.push('link')"></script>
        <script type="module" src="/throw.js" onerror="scriptErrors.push('throw')"></script>"#);
    t.idle();
    assert_eq!(t.eval("[events.join(),scriptErrors.join()].join('|')"), "SyntaxError,SyntaxError,RangeError,DCL,load|");
    assert!(t.page.stats().js_errors >= 3, "missing script errors {:?}", t.console);
    assert!(t.console.iter().filter(|(l,_)| *l>=3).count() >= 3, "console {:?}", t.console);
    t.eval(r#"(async()=>{for(const path of ['./syntax.js','./link.js','./throw.js']){
        try {await import(path);reasons.push('fulfilled')}catch(e){reasons.push(e)}
    }})()"#);
    t.until("reasons.length===3");
    assert_eq!(t.eval("reasons[0] instanceof SyntaxError && reasons[1] instanceof SyntaxError && reasons[2] instanceof RangeError && reasons[2].message==='evaluation failed'"), "true");
}

#[test]
fn navigation_cancels_inflight_modules_and_dynamic_imports() {
    for navigate in [false, true] {
        let mut site = Site::default();
        site.js("/parent.js", "import './held.js';globalThis.leaked=1");
        site.js("/held.js", "globalThis.leaked=2");
        site.js("/lazy.js", "globalThis.leaked=3");
        site.js("/fresh.js", "document.querySelector('p').textContent='fresh'");
        let next = "<p></p><script type='module' src='/fresh.js'></script>";
        site.route("/next", 200, &[("Content-Type","text/html")], next.as_bytes());
        let dep = site.hold("/held.js");
        let dynamic = site.hold("/lazy.js");
        let mut t = site.page(r#"<script>import('./lazy.js').then(()=>globalThis.leaked=4)</script>
            <script type="module" src="/parent.js"></script>"#);
        t.requested("/held.js");
        t.requested("/lazy.js");
        if navigate {
            t.command(PageCommand::Navigate { url: format!("{BASE}next") });
        } else {
            t.load(BASE, next);
        }
        dep.send(()).unwrap();
        dynamic.send(()).unwrap();
        t.idle();
        assert_eq!(t.eval("[document.querySelector('p').textContent,typeof leaked,document.readyState].join()"), "fresh,undefined,complete");
        t.clean();
    }
    // An async tag joins a fetch started by import(). The tag holds load even
    // though the shared fetch was submitted with blocks_load=false.
    let mut site = Site::default();
    site.js("/held.js", "globalThis.stale=true");
    let release = site.hold("/held.js");
    let mut t = site.page(r#"<script>var reason,loads=0;window.onload=()=>loads++;
        import('./held.js').catch(e=>reason=e)</script><script type=module async src="/held.js"></script>"#);
    t.requested("/held.js");
    assert_eq!(t.eval("[document.readyState,loads].join()"), "interactive,0");
    t.command(PageCommand::Stop);
    release.send(()).unwrap();
    t.until("reason instanceof TypeError");
    assert_eq!(t.eval("[typeof stale,document.readyState,loads].join()"), "undefined,complete,1");
    assert_eq!(t.mock.requests().len(), 1);

}

#[test]
fn module_loads_turned_off_and_stress_gc() {
    for config in [RuntimeConfig {max_inflight_fetches:0,..Default::default()}, RuntimeConfig {max_subresources:0,..Default::default()}] {
        let mut t = Site::default().tab(config);
        t.load(BASE, r#"<script>var failed=false,reason</script>
            <script type="module" src="/no-worker" onerror="failed=true"></script>
            <script>import('./also-unavailable').catch(e=>reason=e)</script>"#);
        t.idle();
        assert_eq!(t.eval("failed && reason instanceof TypeError && document.readyState==='complete'"), "true");
        assert!(t.mock.requests().is_empty());
    }
    let mut site = Site::default();
    site.js("/gc.js", "export const value=33");
    let release = site.hold("/gc.js");
    let mut t = site.tab(Default::default());
    t.page.set_stress_gc(true);
    let deep = format!("{}0{}", "[".repeat(18), "]".repeat(18));
    let large = " ".repeat(256*1024);
    t.load(BASE, &format!(r#"<script>var errors=0,answer=0</script>
        <script type="importmap" onerror="errors++">{{"extra":{deep}}}</script>
        <script type="importmap" onerror="errors++">{{{large}}}</script>
        <script>import('./gc.js').then(ns=>answer=ns.value)</script>"#));
    t.requested("/gc.js");
    assert_eq!(t.eval("[errors,answer,document.readyState].join()"), "2,0,complete");
    t.page.collect_garbage();
    release.send(()).unwrap();
    t.until("answer===33");
    t.page.collect_garbage();
    t.eval("var cached; import('./gc.js').then(ns=>cached=ns)");
    t.until("cached!==undefined");
    assert_eq!(t.eval("cached.value"), "33");
    assert_eq!(t.mock.requests().iter().filter(|r| r.url.path()=="/gc.js").count(), 1);
}

#[test]
fn integrated_preact_style_esm_spa() {
    let mut site = Site::default();
    site.route("/items.json",200,&[("Content-Type","application/json")],br#"["Peach","Plum"]"#);
    site.js("/src/store.mjs", r#"
        export const changes=new EventTarget();
        export const state=new Proxy({items:[]},{set(obj,key,value){
            obj[key]=value;changes.dispatchEvent(new Event('change'));return true;
        }});
    "#);
    site.js("/src/vdom.mjs", r#"
        export function view(items) {
            const list=document.querySelector('#cards'); list.textContent='';
            for(const item of items) {
                const card=document.createElement('article');card.textContent=item;list.appendChild(card);
            }
        }
    "#);
    site.js("/src/filter.mjs", "export function filter(items){return items.filter(item=>item==='Plum')}");
    site.js("/src/main.mjs", r#"
        import {view} from '@app/vdom.mjs';import {state,changes} from '@app/store.mjs';
        changes.addEventListener('change',()=>view(state.items));
        state.items=await (await fetch('/items.json')).json();
        document.querySelector('#filter').addEventListener('click',async ()=>{
            const {filter}=await import('@app/filter.mjs');
            state.items=filter(state.items);document.querySelector('#cards').classList.add('filtered');
            history.pushState({filter:true},'', '/filtered');
        });
    "#);
    let mut t = site.page(r#"<style>article{opacity:1;transition:opacity 100ms}.filtered article{opacity:0.8}</style>
        <button id="filter">Filter</button><main id="cards"></main>
        <script type="importmap">{"imports":{"@app/":"./src/"}}</script><script type="module" src="/src/main.mjs"></script>"#);
    t.idle();
    assert_eq!(t.eval("document.querySelector('#cards').textContent"), "PeachPlum");
    assert!(!t.mock.requests().iter().any(|r| r.url.path()=="/src/filter.mjs"));
    t.eval("document.querySelector('#filter').dispatchEvent(new Event('click',{bubbles:true}))");
    t.until("location.pathname==='/filtered'");
    assert_eq!(t.eval("[document.querySelector('#cards').textContent,document.querySelectorAll('article').length,history.state.filter].join()"),"Plum,1,true");
    assert!(t.page.display_list().unwrap().text_runs().any(|run| run.text=="Plum"));
    t.clean();
}

#[test]
fn classic_script_type_blocking_and_empty_sources() {
    let mut site = Site::default();
    let strict = ("X-Content-Type-Options", "nosniff");
    site.route("/", 200, &[("Content-Type", "text/html"), strict], b"<!doctype html>");
    for (path, mime) in [("/html", "Text/HTML; charset=UTF-8"), ("/xml", "application/xhtml+xml"),
        ("/css", "text/css")] {
        site.route(path, 200, &[("Content-Type", mime), strict], b"ran.push('wrong type')");
        site.route(&format!("{path}-plain"), 200, &[("Content-Type", mime)], format!("ran.push('{path}')").as_bytes());
    }
    site.route("/image", 200, &[("Content-Type", "image/svg+xml")], b"ran.push('image')");
    site.route("/csv", 200, &[("Content-Type", "text/csv")], b"ran.push('csv')");
    site.route("/missing", 404, &[("Content-Type", "text/javascript")], b"ran.push('bad status')");
    site.route("/nosniff", 200, &[("Content-Type", "text/plain"), ("X-Content-Type-Options", "nosniff")], b"ran.push('nosniff')");
    site.js("/good", "ran.push('good')");
    let mut tab = site.page(r#"<script>var ran=[], errors=[];
        document.addEventListener('error', e => errors.push(e.target.id), true);</script>
        <script id=empty src="" async defer>ran.push('inline fallback')</script>
        <script id=module type=module src=""></script>
        <script id=ws src="  "></script>
        <script id=html src=/html></script><script id=xml defer src=/xml></script>
        <script id=css async src=/css></script><script id=image src=/image></script>
        <script id=csv src=/csv></script><script src=/css-plain></script>
        <script src=/html-plain></script><script defer src=/xml-plain></script>
        <script id=missing defer src=/missing></script><script id=nosniff src=/nosniff></script><script src=/good></script>
        <script>let s=document.createElement('script'); s.src=''; s.id='dynamic';
        document.head.appendChild(s); s.onerror=() => ran.push('dynamic error');</script>"#);
    tab.idle();
    assert_eq!(tab.eval("ran.sort().join()"), "/css,/html,/xml,dynamic error,good");
    assert_eq!(tab.eval("errors.sort().join()"), "css,csv,dynamic,empty,html,image,missing,module,nosniff,ws,xml");
    // Whitespace resolves against the base, unlike an empty src.
    assert_eq!(tab.mock.requests().iter().filter(|r| r.url.path() == "/").count(), 1, "only whitespace src fetches base");
    assert!(!tab.console.iter().any(|(_, msg)| msg.contains("SyntaxError")), "console {:?}", tab.console);
}

#[test]
fn stylesheet_copy_on_load_and_inline_navigation_use_the_original_document() {
    let mut site = Site::default();
    site.route("/base.css", 200, &[("Content-Type", "text/css")], b"body { margin: 0 }");
    site.route("/late.css", 200, &[("Content-Type", "text/css")], b"body { min-height: 1600px }");
    let mut tab = site.page(r#"<!doctype html><link rel=stylesheet href=/base.css>
      <style>body{height:1600px}</style>
      <script>
      var states=[document.readyState], loads=0, clicked;
      document.onreadystatechange=()=>states.push(document.readyState);
      window.onload=function() {
          ++loads;
          Array.prototype.forEach.call(window.parent.document.querySelectorAll("link[rel=stylesheet]"), function(link) {
              var newLink=document.createElement("link");
              newLink.rel=link.rel;
              newLink.href=link.href;
              document.head.appendChild(newLink);
          });
          var late=document.createElement("link");
          late.rel="stylesheet"; late.href="/late.css"; document.head.appendChild(late);
      };
      </script>
      <script src="" async defer></script>
      <a id=cta href='#wrong' data-link-name="project"
         onclick="clicked=this.dataset.linkName; this.dataset.wasClicked='yes';
                  window.scrollTo({top:90,left:0,behavior:'smooth'});
                  window.open('/'+clicked,'_blank'); return false">Explore</a>"#);
    tab.idle();
    assert_eq!(tab.eval("[loads,states.join(),document.querySelectorAll('link[rel=stylesheet]').length].join('|')"),
        "1|loading,interactive,complete|3");
    assert!(tab.mock.requests().iter().any(|r| r.url.path() == "/late.css"));
    let events = tab.page.handle_command(PageCommand::EvalJs { id: 1, source:
        "var el=document.querySelector('#cta'); var e=new Event('click',{bubbles:true,cancelable:true}); el.dispatchEvent(e); [e.defaultPrevented,el.getAttribute('data-was-clicked'),clicked].join('|')".into()
    }, &mut FixedTextMeasurer);
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::OpenUrl { url, new_tab: true, .. } if url=="https://page.test/project")));
    assert_eq!(tab.collect(events).as_deref(), Some("true|yes|project"));
    tab.page.advance_time(Duration::from_secs(1), true, &mut FixedTextMeasurer);
    assert_eq!(tab.eval("scrollY"), "90");
    assert_eq!(tab.eval("loads"), "1");
    tab.clean();
}

#[test]
fn script_open_preserves_the_initiators_referrer_and_fetch_site_in_a_new_tab() {
    let mut source = Site::default().page("<title>Opener</title>");
    let mut site = Site::default();
    site.route("https://destination.test/result", 200, &[("Content-Type", "text/html")], b"<title>Opened</title>");
    let mut destination = site.tab(RuntimeConfig::default());
    for (features, referrer) in [("", Some(BASE)), ("noopener noreferrer", None), ("noreferrer=1,noreferrer = 0", Some(BASE))] {
        let events = source.page.handle_command(PageCommand::EvalJs {
            id: 1, source: format!("window.addEventListener('navigate', () => window.open('https://destination.test/result', '_blank', '{features}'), {{once:true}}); window.dispatchEvent(new Event('navigate'))"),
        }, &mut FixedTextMeasurer);
        let (url, initiator) = events.into_iter().find_map(|e| match e {
            RuntimeEvent::OpenUrl { url, new_tab: true, initiator } => Some((url, initiator)),
            _ => None,
        }).expect("script requested a new tab");
        destination.page.open_from(&url, initiator, &mut FixedTextMeasurer);
        destination.idle();
        let requests = destination.mock.requests();
        let req = requests.last().expect("destination loaded");
        let header = |name| req.headers.iter().find(|(k,_)| k.eq_ignore_ascii_case(name)).map(|(_,v)| v.as_str());
        assert_eq!(header("Sec-Fetch-Site"), Some("cross-site"));
        assert_eq!(header("Sec-Fetch-User"), None, "script-dispatched events have no user activation");
        assert_eq!(header("Referer"), referrer);
    }
    let events = source.page.handle_command(PageCommand::EvalJs {
        id: 1, source: "window.open('#here','_self') === window".into(),
    }, &mut FixedTextMeasurer);
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::OpenUrl { url, new_tab: false, .. } if url == "https://page.test/#here")));
    assert_eq!(source.collect(events).as_deref(), Some("true"));
    assert_eq!(source.eval("try {window.open('file:///example.html')} catch (e) {e.name}"), "SecurityError");
}

/// Runs `source` and returns its value with what the page asked of the browser.
fn ask(tab: &mut Tab, source: &str) -> (String, Vec<(String, bool, NavigationInitiator)>) {
    let events = tab.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let asked = events.iter().filter_map(|e| match e {
        RuntimeEvent::OpenUrl { url, new_tab, initiator } => Some((url.clone(), *new_tab, initiator.clone())),
        _ => None,
    }).collect();
    (tab.collect(events).expect("evaluated"), asked)
}

/// A page with a browser route for replies, as a tab of the browser is.
fn placed_page(html: &str) -> Tab {
    let mut tab = Site::default().tab(RuntimeConfig { frame_responses: Some(Arc::default()), ..Default::default() });
    tab.load(BASE, html);
    tab
}

fn header<'a>(request: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn popup_location_navigates_across_origins_but_never_reads_back() {
    // HTML §7.2.3: another origin may set `location` and `location.href` and call `replace()`,
    // and reads nothing of where the window is.
    let mut opener = placed_page("<title>Relying party</title>");
    let (opened, asked) = ask(&mut opener, "var w = window.open('https://idp.test/start', 'oauth'); typeof w.location");
    assert_eq!(opened, "object");
    let [open] = &asked[..] else { panic!("{asked:?}") };
    assert_eq!((open.0.as_str(), open.1), ("https://idp.test/start", true));
    let proxy = open.2.popup_proxy_id.expect("a placed page keeps a proxy");
    let (_, moves) = ask(&mut opener, "w.location = 'https://idp.test/authorize'; w.location.href = '/back';
        var back = [w.location.href, w.location.pathname, String(w.location)].join(); w.location.replace('https://idp.test/done')");
    assert_eq!(opener.eval("back"), "https://page.test/back,/back,https://page.test/back", "the same origin reads its own address");
    let asked: Vec<_> = moves.iter().map(|(url, new_tab, i)| (url.as_str(), *new_tab, i.popup_action.clone(), i.popup_proxy_id)).collect();
    assert_eq!(asked, [
        ("https://idp.test/authorize", false, PopupAction::Navigate, Some(proxy)),
        ("https://page.test/back", false, PopupAction::Navigate, Some(proxy)),
        ("https://idp.test/done", false, PopupAction::Replace, Some(proxy)),
    ]);
    let (read, asked) = ask(&mut opener, "['href', 'origin', 'pathname', 'search', 'hash'].map(k => { try { return w.location[k] } catch (e) { return e.name } })
        .concat([() => w.location.toString(), () => w.location.assign('/again')].map(f => { try { return f() } catch (e) { return e.name } })).join()");
    assert_eq!(read, ["SecurityError"; 7].join(","));
    assert!(asked.is_empty(), "a refused read navigates nothing: {asked:?}");
    let (_, asked) = ask(&mut opener, "w.location.href = 'javascript:alert(1)'; w.close(); w.location = 'https://idp.test/late'");
    assert!(asked.iter().all(|(_, _, i)| i.popup_action == PopupAction::Close), "nothing runs in or reaches a closed window: {asked:?}");

    // The browser hands each request to the popup's tab: a new entry, then one in its place.
    let mut site = Site::default();
    for url in ["https://idp.test/start", "https://idp.test/authorize", "https://idp.test/done"] {
        site.route(url, 200, &[("Content-Type", "text/html")], b"<title>IdP</title>");
    }
    let mut popup = site.tab(RuntimeConfig::default());
    for (url, _, initiator) in [open, &moves[0], &moves[2]] {
        let events = popup.page.open_from(url, initiator.clone(), &mut FixedTextMeasurer);
        popup.collect(events);
        popup.idle();
    }
    assert_eq!(popup.eval("[location.href, history.length, name, opener !== null].join()"), "https://idp.test/done,2,oauth,true");
    let requests = popup.mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert_eq!((header(request, "Referer"), header(request, "Sec-Fetch-Site")), (Some(BASE), Some("cross-site")), "{}", request.url);
    }
    opener.clean();
    popup.clean();
}

#[test]
fn form_posts_into_a_named_or_new_window_carry_their_body() {
    // An OIDC `form_post` / SAML sign-in: a hidden form POSTs into a window that script named.
    let mut opener = placed_page(r#"
        <form id=sso method=post action="https://idp.test/acs" target=sso_win>
            <input type=hidden name=SAMLResponse value="a b&c"><input type=hidden name=RelayState value="/home"></form>
        <form id=file method=post enctype=multipart/form-data action="https://idp.test/upload" target=sso_win>
            <input type=hidden name=part value=one></form>
        <form id=blank method=post enctype=text/plain action="https://idp.test/plain" target=_blank>
            <input type=hidden name=k value=v></form>"#);
    let (_, asked) = ask(&mut opener, "var w = window.open('', 'sso_win'); document.getElementById('sso').submit()");
    let [(blank, true, named), (acs, true, posted)] = &asked[..] else { panic!("{asked:?}") };
    assert_eq!((blank.as_str(), acs.as_str(), posted.target.as_str()), ("about:blank", "https://idp.test/acs", "sso_win"));
    assert_eq!(posted.popup_proxy_id, named.popup_proxy_id, "the POST goes to the window that has the name");
    assert!(!posted.noopener && posted.popup_action == PopupAction::Open);
    let (_, file) = ask(&mut opener, "document.getElementById('file').submit()");
    let (_, plain) = ask(&mut opener, "document.getElementById('blank').submit()");
    let [(_, true, plain_initiator)] = &plain[..] else { panic!("{plain:?}") };
    assert!(plain_initiator.noopener && plain_initiator.popup_proxy_id.is_none(), "target=_blank withholds the opener");

    let mut site = Site::default();
    for path in ["https://idp.test/acs", "https://idp.test/upload", "https://idp.test/plain"] {
        let mut response = RawHttpResponse::new(200, b"<title>Signed in</title>".as_slice());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        site.mock.insert("POST", &Url::parse(path).unwrap(), response);
    }
    let mut popup = site.tab(RuntimeConfig::default());
    for (url, _, initiator) in [&asked[1], &file[0], &plain[0]] {
        let events = popup.page.open_from(url, initiator.clone(), &mut FixedTextMeasurer);
        popup.collect(events);
        popup.idle();
    }
    let requests = popup.mock.requests();
    let [acs, upload, text] = &requests[..] else { panic!("{requests:?}") };
    for request in [acs, upload, text] {
        assert_eq!((request.method.as_str(), header(request, "Origin"), header(request, "Referer")),
            ("POST", Some("https://page.test"), Some(BASE)), "{}", request.url);
    }
    assert_eq!(header(acs, "Content-Type"), Some("application/x-www-form-urlencoded"));
    assert_eq!(String::from_utf8_lossy(&acs.body), "SAMLResponse=a+b%26c&RelayState=%2Fhome");
    let boundary = header(upload, "Content-Type").and_then(|t| t.strip_prefix("multipart/form-data; boundary=")).expect("multipart");
    let body = String::from_utf8_lossy(&upload.body);
    assert!(body.starts_with(&format!("--{boundary}\r\n")) && body.contains("name=\"part\"\r\n\r\none\r\n"), "{body}");
    assert!(header(text, "Content-Type").is_some_and(|t| t.starts_with("text/plain")));
    assert_eq!(text.body, b"k=v\r\n");
    opener.clean();
    popup.clean();
}

#[test]
fn window_close_asks_the_browser_for_its_own_tab_when_the_caller_may_navigate_it() {
    let mut tab = Site::default().page(r#"<iframe id=boxed sandbox="allow-scripts allow-same-origin" srcdoc="<p>boxed"></iframe>
        <iframe id=plain srcdoc="<p>plain"></iframe>"#);
    tab.idle();
    let mut closes = |source: &str| {
        let (_, asked) = ask(&mut tab, source);
        asked.iter().filter(|(url, new_tab, i)| url.is_empty() && !new_tab && i.popup_action == PopupAction::Close
            && i.popup_proxy_id.is_none()).count()
    };
    // The browser closes the tab only if a page opened it, which it alone knows.
    assert_eq!(closes("window.close(); window.closed"), 1);
    assert_eq!(closes("document.getElementById('plain').contentWindow.eval('top.close()')"), 1);
    assert_eq!(closes("document.getElementById('boxed').contentWindow.eval('top.close()')"), 0, "a sandboxed frame may not navigate its top");
    tab.clean();
}

#[test]
fn passkey_capability_probes_resolve_without_a_platform_authenticator() {
    // WebAuthn Level 3 §5.1: sign-in pages ask these before they offer a passkey.
    let mut tab = Site::default().page("<title>Sign in</title>");
    tab.eval("var probes; Promise.all([PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable(),
        PublicKeyCredential.isConditionalMediationAvailable(), PublicKeyCredential.getClientCapabilities()]).then(r => probes = r)");
    tab.until("probes !== undefined");
    assert_eq!(tab.eval("[probes[0], probes[1], Object.entries(probes[2]).map(e => e.join(':'))].join('|')"),
        "false|false|conditionalCreate:false,conditionalGet:false,hybridTransport:false,passkeyPlatformAuthenticator:false,\
        relatedOrigins:false,signalAllAcceptedCredentials:false,signalCurrentUserDetails:false,signalUnknownCredential:false,\
        userVerifyingPlatformAuthenticator:false");
    assert_eq!(tab.eval("PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable.length"), "0");
    tab.load("http://page.test/", "<title>Plain</title>");
    assert_eq!(tab.eval("typeof PublicKeyCredential"), "undefined", "only a secure context has passkeys");
    tab.clean();
}

#[test]
fn xhr_upload_listeners_preflight_safelisted_and_redirected_requests() {
    let mut site = Site::default();
    let allowed = "https://uploads.test/allowed";
    let denied = "https://uploads.test/denied";
    for (url, status) in [(allowed, 204), (denied, 403)] {
        let url = Url::parse(url).unwrap();
        for method in ["OPTIONS", "POST"] {
            let mut response = RawHttpResponse::new(if method == "POST" { 200 } else { status }, b"");
            response.headers.push(("Access-Control-Allow-Origin".into(), "https://page.test".into()));
            site.mock.insert(method, &url, response);
        }
    }
    let mut redirect = RawHttpResponse::new(307, b"");
    redirect.headers.push(("Location".into(), allowed.into()));
    site.mock.insert("POST", &Url::parse("https://page.test/redirect-upload").unwrap(), redirect);
    let mut tab = site.page("<body>");
    tab.eval(&format!(r#"
        var outcomes=[], upload=addr=>{{
            let x=new XMLHttpRequest();
            x.open('POST',addr);
            x.upload.onprogress=()=>{{}};
            x.onload=()=>outcomes.push('load:'+x.status);
            x.onerror=()=>outcomes.push('error:'+x.status);
            x.send('abc');
        }};
        upload('/redirect-upload');upload('{denied}');"#));
    tab.until("outcomes.length === 2");
    assert_eq!(tab.eval("outcomes.sort().join()"), "error:0,load:200");
    let requests = tab.mock.requests();
    for (url, methods) in [(allowed, vec!["OPTIONS", "POST"]), (denied, vec!["OPTIONS"])] {
        assert_eq!(requests.iter().filter(|r| r.url.to_string() == url).map(|r| r.method.as_str()).collect::<Vec<_>>(), methods);
    }
    tab.clean();
}

#[test]
fn default_browser_budget_allows_finite_work_in_scripts_and_event_handlers() {
    // Decimal conversion charges for the input length. Leading zeroes keep
    // this finite workload fast while exercising the VM's actual fuel meter.
    let mut tab = Site::default().page(r#"<script>
        function parseNumber() { return BigInt('0'.repeat(96000) + '42'); }
        var initial = parseNumber();
        window.onload = () => document.title = String(initial + parseNumber());
    </script>"#);
    tab.idle();
    assert_eq!(tab.page.title(), "84");
    tab.clean();
}
