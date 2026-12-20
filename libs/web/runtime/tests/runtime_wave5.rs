#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);

#[derive(Default)]
struct Site {
    mock: MockTransport,
}
impl Site {
    fn route(&mut self, path: &str, status: u16, headers: &[(&str, &str)], body: &[u8]) {
        let url = Url::parse_with_base(path, &Url::parse(BASE).unwrap()).unwrap();
        let mut response = RawHttpResponse::new(status, body);
        response.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        self.mock.insert("GET", &url, response);
    }
    fn js(&mut self, path: &str, source: &str) {
        self.route(path, 200, &[("Content-Type", "text/javascript")], source.as_bytes());
    }
    fn tab(self) -> Tab {
        let (wake, wakes) = mpsc::channel();
        let mock = Arc::new(self.mock);
        let transport = Transport { mock: mock.clone() };
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..Default::default() };
        let page = PageSession::with_transport(Size::new(800., 400.), config, transport);
        Tab { page, wakes, console: Vec::new(), svgs: Vec::new(), mock }
    }
    fn page(self, html: &str) -> Tab {
        let mut tab = self.tab();
        tab.load(BASE, html);
        tab
    }
}
struct Transport {
    mock: Arc<MockTransport>,
}
impl NetTransport for Transport {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.mock.round_trip(req, limits)
    }
}
struct Tab {
    page: PageSession,
    wakes: mpsc::Receiver<()>,
    console: Vec<(u8, String)>,
    svgs: Vec<(u64, String)>,
    mock: Arc<MockTransport>,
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
                RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source }) => {
                    self.svgs.push((handle.0, source));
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
        self.svgs.clear();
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
    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let events = self.page.poll(&mut FixedTextMeasurer);
            self.collect(events);
            if self.eval(expr) == "true" { return; }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timeout waiting for {expr}, console {:?}", self.console);
            let _ = self.wakes.recv_timeout(left.min(Duration::from_millis(25)));
        }
    }
    fn clean(&self) {
        assert_eq!(self.page.stats().js_errors, 0, "console {:?}", self.console);
    }
}

#[test]
fn wave5_external_use_sprite_loads_once_and_takes_custom_properties() {
    let mut site = Site::default();
    let sprite = br#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg">
        <defs><linearGradient id="g"><stop offset="0" stop-color="var(--col1)"/></linearGradient></defs>
        <symbol id="save" viewBox="140 220 20 20"><path d="M142 222h16v16z" fill="none" stroke="var(--col2)"/><circle cx="150" cy="230" r="4" fill="url(#g)"/></symbol>
        <symbol id="open" viewBox="0 0 20 20"><rect width="20" height="20" fill="var(--col1, red)"/></symbol>
    </svg>"#;
    site.route("/asset/icons.svg", 200, &[("Content-Type", "image/svg+xml")], sprite);
    let mut t = site.page(r#"<!doctype html><style>
        .icon { width: 20px; height: 20px; --col1: rgb(0, 0, 0); --col2: rgb(67, 84, 101); }
        .alt { --col1: rgb(0, 128, 0); }
    </style>
    <svg id="a" class="icon"><use href="/asset/icons.svg#save"/></svg>
    <svg id="b" class="icon alt"><use href="/asset/icons.svg#open"/></svg>
    <svg id="c" class="icon"><use xlink:href="/asset/icons.svg#open"/></svg>
    <svg id="x" class="icon"><use href="https://other.test/icons.svg#open"/></svg>"#);
    t.idle();
    let requests = t.mock.requests();
    assert_eq!(requests.iter().filter(|r| r.url.path() == "/asset/icons.svg").count(), 1, "one fetch serves every use");
    assert!(!requests.iter().any(|r| r.url.as_str().contains("other.test")), "another origin's document is not used");
    let source = |id: &str| t.svgs.iter().rev().find(|(_, s)| s.contains(&format!("<svg id=\"{id}\""))).map(|(_, s)| s.clone()).unwrap_or_default();
    let a = source("a");
    assert!(a.contains("<use href=\"#__mpu") && a.contains("<symbol id=\"__mpu") && a.contains("viewbox=\"140 220 20 20\""), "{a}");
    assert!(a.contains("stroke=\"rgb(67, 84, 101)\"") && a.contains("fill=\"url(#__mpu"), "{a}");
    assert!(a.contains("<lineargradient id=\"__mpu") && a.contains("stop-color=\"rgb(0, 0, 0)\""), "the gradient the symbol names comes along: {a}");
    assert!(source("b").contains("fill=\"rgb(0, 128, 0)\""), "each use resolves its own custom properties");
    let c = source("c");
    assert!(c.contains("xlink:href=\"#__mpu") && c.contains("fill=\"rgb(0, 0, 0)\"") && !c.contains("var("), "{c}");
    assert!(!source("x").contains("__mpu"));
}

#[test]
fn wave5_inline_svg_stylesheet_forwarding_and_svg_media_embeds() {
    let mut site = Site::default();
    let green_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='40' height='20'><rect width='40' height='20' fill='green'/></svg>";
    let no_vb_svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='64px'><rect width='100%' height='100%' fill='lime'/></svg>";
    let sprite_svg = b"<svg xmlns='http://www.w3.org/2000/svg'><rect width='16' height='8' fill='green'/><view id='rect' viewBox='0 0 16 8'/></svg>";
    site.route("/green.svg", 200, &[("Content-Type", "image/svg+xml")], green_svg);
    site.route("/novb.svg", 200, &[("Content-Type", "image/svg+xml")], no_vb_svg);
    site.route("/sprite.svg", 200, &[("Content-Type", "image/svg+xml")], sprite_svg);

    let mut t = site.page(r#"<!doctype html><style>
        body { margin: 0; color: rgb(0, 128, 0); --paint: rgb(0, 128, 0); }
        #inline rect { fill: var(--paint); }
        #bg { width: 100px; height: 100px; background: url('/sprite.svg#rect') 50% / cover no-repeat; }
    </style>
    <svg id="inline" width="50" height="50"><rect width="50" height="50"/></svg>
    <embed id="emb" type="image/svg+xml" src="/green.svg" width="40" height="20">
    <object id="obj" data="/novb.svg" type="image/svg+xml"></object>
    <video id="vid" poster="/green.svg" width="40" height="20"></video>
    <div id="bg"></div>"#);
    t.idle();

    // Inline <svg> got the forwarded var(--paint) fill rule and inherited color.
    assert!(
        t.svgs.iter().any(|(_, s)| s.contains("rgb(0, 128, 0)") && s.contains("<rect")),
        "expected inline <svg> PutSvg with forwarded styles, got {:?}",
        t.svgs
    );
    // SVG <view id="rect" viewBox="0 0 16 8"/> fragment patched the root <svg> viewBox.
    assert!(
        t.svgs.iter().any(|(_, s)| s.contains("viewBox=\"0 0 16 8\"")),
        "expected sprite.svg#rect viewBox patch in PutSvg, got {:?}",
        t.svgs
    );
    // <object> SVG without viewBox: width=64px intrinsic, omitted height defaults to 150px.
    assert_eq!(t.eval("document.getElementById('obj').getBoundingClientRect().width"), "64");
    assert_eq!(t.eval("document.getElementById('obj').getBoundingClientRect().height"), "150");
    assert_eq!(t.eval("document.getElementById('emb').getBoundingClientRect().width"), "40");
    assert_eq!(t.eval("document.getElementById('vid').getBoundingClientRect().height"), "20");
    t.clean();
}

#[test]
fn wave5_json_modules_and_import_attributes() {
    let mut site = Site::default();
    site.route("/ok.json", 200, &[("Content-Type", "application/json")], br#"{"answer":42,"list":[1,2]}"#);
    site.route("/bad-mime.json", 200, &[("Content-Type", "text/plain")], br#"{"x":1}"#);
    site.route("/utf16.json", 200, &[("Content-Type", "application/json")], &[0xFF, 0xFE, b'{', 0, b'}', 0]);
    site.js("/entry.js", r#"
        import data from "/ok.json" with { type: "json" };
        window.staticAnswer = data.answer + data.list.length;
        (async () => {
            const results = [];
            try { await import("/bad-mime.json", { with: { type: "json" } }); results.push("mime:ok"); }
            catch (e) { results.push("mime:" + e.name); }
            try { await import("/utf16.json", { with: { type: "json" } }); results.push("utf16:ok"); }
            catch (e) { results.push("utf16:" + e.name); }
            try { await import("/ok.json", { with: { type: "unknown" } }); results.push("attr:ok"); }
            catch (e) { results.push("attr:" + e.name); }
            const blob = new Blob(["export const v = 99;"], { type: "text/javascript" });
            const u = URL.createObjectURL(blob);
            const p = import(u);
            URL.revokeObjectURL(u);
            const m = await p;
            results.push("blob:" + m.v);
            window.dynResults = results.join(",");
        })();
    "#);

    let mut t = site.page(r#"<!doctype html><script type="module" src="/entry.js"></script>"#);
    t.idle();
    t.until("typeof window.dynResults === 'string'");
    assert_eq!(t.eval("String(window.staticAnswer)"), "44");
    assert_eq!(t.eval("window.dynResults"), "mime:TypeError,utf16:SyntaxError,attr:TypeError,blob:99");
    t.clean();
}

#[test]
fn wave5_atomic_dom_mutations_and_transient_observers() {
    let mut t = Site::default().page(r#"<!doctype html><div id="host"><span id="a">1</span><span id="b">2</span></div>"#);
    t.eval(r#"
        window.log = [];
        const host = document.getElementById('host');
        const mo = new MutationObserver(recs => {
            window.log.push(recs.map(r => `${r.type}:+${r.addedNodes.length}/-${r.removedNodes.length}`).join('|'));
        });
        mo.observe(host, { childList: true });
        host.replaceChild(document.createElement('p'), host.firstChild);
        host.replaceChildren(document.createElement('em'), document.createElement('strong'));
        host.textContent = 'fresh';
        host.innerHTML = '<i>x</i><b>y</b>';

        // Transient observer: detach subtree, mutate it before microtask end, then after.
        const root = document.createElement('div');
        const child = document.createElement('section');
        root.appendChild(child);
        window.transientHits = 0;
        const tmo = new MutationObserver(recs => { window.transientHits += recs.length; });
        tmo.observe(root, { attributes: true, subtree: true });
        child.remove();
        child.setAttribute('data-before', '1');
        Promise.resolve().then(() => {
            window.hitsAfterMicrotask1 = window.transientHits;
            child.setAttribute('data-after', '2');
            Promise.resolve().then(() => {
                window.hitsAfterMicrotask2 = window.transientHits;
                window.done = true;
            });
        });
    "#);
    t.until("window.done === true");
    assert_eq!(t.eval("window.log.join(';')"), "childList:+1/-1|childList:+2/-2|childList:+1/-2|childList:+2/-1");
    assert_eq!(t.eval("String(window.hitsAfterMicrotask1)"), "1");
    assert_eq!(t.eval("String(window.hitsAfterMicrotask2)"), "1");
    t.clean();
}

#[test]
fn wave5_fetch_textstream_and_formdata_mime() {
    let mut t = Site::default().page("<!doctype html>");
    t.eval(r#"
        (async () => {
            async function drain(stream) {
                const reader = stream.getReader();
                const chunks = [];
                while (true) {
                    const { value, done } = await reader.read();
                    if (done) break;
                    chunks.push(value);
                }
                return chunks;
            }
            const out = [];
            // 1. Byte body textStream
            const r1 = new Response("hello € world");
            out.push("s1:" + (await drain(r1.textStream())).join(""));
            // 2. Ignores UTF-16LE charset parameter (always UTF-8)
            const r2 = new Response("abc", { headers: { "Content-Type": "text/plain;charset=utf-16le" } });
            out.push("s2:" + (await drain(r2.textStream())).join(""));
            // 3. Chunked ReadableStream with split UTF-8 bytes
            const rs = new ReadableStream({
                start(ctrl) {
                    ctrl.enqueue(new Uint8Array([0xE2, 0x82]));
                    ctrl.enqueue(new Uint8Array([0xAC]));
                    ctrl.close();
                }
            });
            out.push("s3:" + (await drain(new Response(rs).textStream())).join(""));
            // 4. Null body yields empty stream; locked body throws TypeError
            out.push("empty:" + (await drain(new Response(null).textStream())).length);
            const rLock = new Response("x");
            rLock.body.getReader();
            let threw = false;
            try { rLock.textStream(); } catch (e) { threw = e instanceof TypeError; }
            out.push("locked:" + threw);
            // 5. FormData MIME preservation on single-header Response.blob()
            const fd = new FormData();
            fd.append("k", "v");
            const rFd = new Response(fd);
            const ct = rFd.headers.get("Content-Type").toLowerCase();
            const blob = await rFd.blob();
            out.push("fdBlobMatch:" + (blob.type === ct));
            window.fetchResult = out.join("|");
        })();
    "#);
    t.until("typeof window.fetchResult === 'string'");
    assert_eq!(t.eval("window.fetchResult"), "s1:hello € world|s2:abc|s3:€|empty:0|locked:true|fdBlobMatch:true");
    t.clean();
}

#[test]
fn wave5_document_clone_node_base_url_and_shadow_related_target() {
    let mut t = Site::default().page(r#"<!doctype html>
        <head><base href="https://page.test/sub/dir/"></head>
        <body><div id="host"></div></body>"#);
    assert_eq!(t.eval(r#"
        const f1 = document.createElement('iframe');
        document.body.appendChild(f1);
        const clone1 = f1.contentDocument.cloneNode(true);
        const base1 = clone1.baseURI;

        // Snapshot survives detaching iframe and changing parent <base>
        const f2 = document.createElement('iframe');
        f2.srcdoc = '<p>hi</p>';
        document.body.appendChild(f2);
        const snap = f2.contentDocument.cloneNode(false);
        document.querySelector('base').href = 'https://other.test/changed/';
        f2.remove();
        const base2 = snap.baseURI;

        // Invalid data: base falls back to document URL
        document.querySelector('base').href = 'data:text/plain,abc';
        const f3 = document.createElement('iframe');
        document.body.appendChild(f3);
        const base3 = f3.contentDocument.cloneNode(true).baseURI;

        [base1, base2, base3].join('|')
    "#), "https://page.test/sub/dir/|https://page.test/sub/dir/|https://page.test/");

    // Shadow-tree relatedTarget retargeting, reset on shadow target, & early-return reset.
    assert_eq!(t.eval(r#"
        const host = document.getElementById('host');
        const sr = host.attachShadow({ mode: 'open' });
        const inner = document.createElement('span');
        sr.appendChild(inner);
        const e1 = new FocusEvent('demo', { relatedTarget: host });
        inner.dispatchEvent(e1);
        const resetShadowTarget = e1.target === null && e1.relatedTarget === null;

        const e2 = new FocusEvent('demo', { relatedTarget: inner });
        host.dispatchEvent(e2);
        const resetEarlyReturn = e2.target === null && e2.relatedTarget === null;

        const e3 = new FocusEvent('demo', { relatedTarget: inner });
        document.body.dispatchEvent(e3);
        const retargeted = e3.target === document.body && e3.relatedTarget === host;
        [resetShadowTarget, resetEarlyReturn, retargeted].join(',')
    "#), "true,true,true");
    t.clean();
}

#[test]
fn wave5_cssom_custom_props_display_contents_and_keyframe_vars() {
    let mut t = Site::default().page(r#"<!doctype html><style>
        @keyframes pulseVar {
            from { --c: rgb(255, 0, 0); color: var(--c); }
            to   { --c: rgb(0, 128, 0); color: var(--c); }
        }
        #anim { animation: pulseVar 1000ms linear forwards; }
        #child { color: var(--c); }
        #cont { display: contents; margin-left: 25%; padding-top: 10%; }
    </style>
    <div id="s" style="--empty: ; color: green; bogus-prop: 123"></div>
    <div id="cont"></div>
    <div id="anim"><span id="child">hi</span></div>"#);

    // Custom property whitespace & cssText serialization.
    assert_eq!(t.eval("document.getElementById('s').style.getPropertyValue('--empty')"), " ");
    assert_eq!(t.eval("document.getElementById('s').style.cssText"), "--empty:  ; color: green;");
    t.eval("document.getElementById('s').style.setProperty('--x', ' ')");
    assert_eq!(t.eval("document.getElementById('s').style.getPropertyValue('--x')"), " ");

    // display: contents preserves computed % margin/padding.
    assert_eq!(t.eval("getComputedStyle(document.getElementById('cont')).marginLeft"), "25%");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('cont')).paddingTop"), "10%");

    // @keyframes custom property substitution smoothly interpolates on #anim
    // while animated --c flips discretely at 50% and recomputes descendant #child var(--c).
    t.eval("const a = document.getAnimations()[0]; a.pause(); a.currentTime = 0;");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('anim')).color"), "rgb(255, 0, 0)");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('child')).color"), "rgb(255, 0, 0)");
    t.eval("document.getAnimations()[0].currentTime = 600");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('anim')).color"), "rgb(102, 77, 0)");
    assert_eq!(t.eval("getComputedStyle(document.getElementById('child')).color"), "rgb(0, 128, 0)");
    t.clean();
}
