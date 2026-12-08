#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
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

    fn page(self, html: &str) -> Tab {
        let (wake, wakes) = mpsc::channel();
        let mock = Arc::new(self.mock);
        let transport = Transport { mock };
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || { let _ = wake.send(()); })),
            ..Default::default()
        };
        let mut tab = Tab {
            page: PageSession::with_transport(Size::new(800., 600.), config, transport),
            wakes,
            console: Vec::new(),
        };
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

    fn load(&mut self, base: &str, html: &str) {
        self.console.clear();
        let ev = self.page.handle_command(
            PageCommand::LoadHtml { base_url: base.into(), html: html.into() },
            &mut FixedTextMeasurer,
        );
        self.collect(ev);
    }

    fn eval(&mut self, source: &str) -> String {
        let ev = self.page.handle_command(
            PageCommand::EvalJs { id: 1, source: source.into() },
            &mut FixedTextMeasurer,
        );
        self.collect(ev).unwrap()
    }

    fn idle(&mut self) {
        let ev = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.collect(ev);
        assert!(!self.page.is_loading(), "navigation still loading, console {:?}", self.console);
    }

    fn until(&mut self, expr: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let ev = self.page.poll(&mut FixedTextMeasurer);
            self.collect(ev);
            if self.eval(expr) == "true" {
                return;
            }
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
fn wave6_transition_behavior_allow_discrete_and_display_none() {
    let mut t = Site::default().page(r#"<!doctype html><style>
        #a { top: auto; transition: top 10s linear; }
        #b { display: flex; transition: display 10s linear; }
        #c { border-left-style: solid; transition: border-left-style 10s linear; }
    </style><div id="a"></div><div id="b" style="transition-behavior: allow-discrete"></div><div id="c" style="transition-behavior: allow-discrete"></div>"#);
    t.idle();

    let res = t.eval(r#"(() => {
        const sup = [
            CSS.supports("transition-behavior", "normal"),
            CSS.supports("transition-behavior", "allow-discrete"),
            CSS.supports("transition-behavior", "bogus"),
            CSS.supports("animation-composition", "replace"),
            CSS.supports("animation-composition", "add"),
            CSS.supports("animation-composition", "accumulate"),
            CSS.supports("animation-composition", "bogus"),
        ];
        const a = document.getElementById("a");
        const b = document.getElementById("b");
        const c = document.getElementById("c");
        // Force initial style commit.
        getComputedStyle(a).top; getComputedStyle(b).display; getComputedStyle(c).borderLeftStyle;
        a.style.top = "20px";
        b.style.display = "none";
        c.style.borderLeftStyle = "dotted";
        const topNormal = getComputedStyle(a).top;
        const dispAllow = getComputedStyle(b).display;
        const borderAllow = getComputedStyle(c).borderLeftStyle;
        const bAnims = b.getAnimations();
        const cAnims = c.getAnimations();
        // Verify frozen turn clock: starting & querying in same turn yields exact 0ms progress.
        let dispMid = "", dispEnd = "", borderMid = "";
        if (bAnims.length === 1) {
            bAnims[0].currentTime = 9000;
            dispMid = getComputedStyle(b).display;
            bAnims[0].currentTime = 10000;
            dispEnd = getComputedStyle(b).display;
        }
        if (cAnims.length === 1) {
            cAnims[0].currentTime = 5000;
            borderMid = getComputedStyle(c).borderLeftStyle;
        }
        return JSON.stringify({
            sup, topNormal, dispAllow, borderAllow,
            aCount: a.getAnimations().length,
            bCount: bAnims.length,
            dispMid, dispEnd, borderMid,
            tbCssom: getComputedStyle(b).transitionBehavior,
        });
    })()"#);
    assert_eq!(
        res,
        r#"{"sup":[true,true,false,true,true,true,false],"topNormal":"20px","dispAllow":"flex","borderAllow":"solid","aCount":0,"bCount":1,"dispMid":"flex","dispEnd":"none","borderMid":"dotted","tbCssom":"allow-discrete"}"#
    );
    t.clean();
}

#[test]
fn wave6_animation_composition_extended_interpolation_and_update_timing() {
    let mut t = Site::default().page(r#"<!doctype html><style>
        @keyframes clipGrow { from { clip-path: inset(0px); } to { clip-path: inset(100px); } }
        #box {
            transform: translateX(10px);
            scale: 2;
            filter: blur(4px);
            aspect-ratio: 1 / 2;
            grid-template-columns: repeat(2, 10px);
        }
        #clip { clip-path: inset(0px); animation: clipGrow 100s linear forwards; }
    </style><div id="box"></div><div id="clip"></div>"#);
    t.idle();

    let res = t.eval(r#"(() => {
        const el = document.getElementById("box");
        const addAnim = el.animate(
            [{ transform: "translateX(20px)" }, { transform: "translateX(40px)" }],
            { duration: 1000, composite: "add", fill: "forwards" }
        );
        addAnim.currentTime = 500;
        const tfAdd = getComputedStyle(el).transform;
        addAnim.cancel();

        const accScale = el.animate(
            [{ scale: "3" }, { scale: "5" }],
            { duration: 1000, composite: "accumulate", fill: "forwards" }
        );
        accScale.currentTime = 500;
        const scaleAcc = getComputedStyle(el).scale;
        accScale.cancel();

        const filt = el.animate(
            [{ filter: "blur(4px)" }, { filter: "blur(12px) opacity(0.5)" }],
            { duration: 1000, fill: "forwards" }
        );
        filt.currentTime = 500;
        const filtMid = getComputedStyle(el).filter;
        filt.cancel();

        const ar = el.animate(
            [{ aspectRatio: "1 / 2" }, { aspectRatio: "2 / 1" }],
            { duration: 1000, fill: "forwards" }
        );
        ar.currentTime = 500;
        const arMid = getComputedStyle(el).aspectRatio;
        ar.cancel();

        const grid = el.animate(
            [{ gridTemplateColumns: "repeat(2, 10px)" }, { gridTemplateColumns: "repeat(2, 30px)" }],
            { duration: 1000, fill: "forwards" }
        );
        grid.currentTime = 500;
        const gridMid = getComputedStyle(el).gridTemplateColumns;
        grid.cancel();

        // CSSAnimation.effect.updateTiming overrides active CSS animation duration.
        const clip = document.getElementById("clip");
        getComputedStyle(clip).clipPath;
        const ca = clip.getAnimations()[0];
        ca.effect.updateTiming({ duration: 1000 });
        ca.currentTime = 500;
        const clipMid = getComputedStyle(clip).clipPath;
        ca.finish();
        const clipEnd = getComputedStyle(clip).clipPath;

        return JSON.stringify({ tfAdd, scaleAcc, filtMid, arMid, gridMid, clipMid, clipEnd });
    })()"#);
    assert_eq!(
        res,
        r#"{"tfAdd":"matrix(1, 0, 0, 1, 40, 0)","scaleAcc":"5","filtMid":"blur(8px) opacity(0.75)","arMid":"1 / 1","gridMid":"repeat(2, 20px)","clipMid":"inset(50px)","clipEnd":"inset(100px)"}"#
    );
    t.clean();
}

#[test]
fn wave6_svg_intrinsic_sizing_and_aspect_ratio() {
    let mut site = Site::default();
    site.route(
        "/degenerate.svg",
        200,
        &[("Content-Type", "image/svg+xml")],
        b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 2 1' width='100' height='0'></svg>",
    );
    let mut t = site.page(r#"<!doctype html><style>body { margin: 0; }</style>
        <svg id="s1" width="100pX" height="+50"></svg>
        <svg id="s2" width="0" height="0"></svg>
        <svg id="s3" width="1e2" height="101.6Q"></svg>
        <svg id="s4"></svg>
        <svg id="s5" style="width: 100px; aspect-ratio: auto 1 / 1;"></svg>
        <img id="img1" src="/degenerate.svg" style="width: 80px;">
    "#);
    t.idle();

    let res = t.eval(r#"(() => {
        const rect = id => {
            const r = document.getElementById(id).getBoundingClientRect();
            return [Math.round(r.width), Math.round(r.height)];
        };
        return JSON.stringify({
            s1: rect("s1"),
            s2: rect("s2"),
            s3: rect("s3"),
            s4: rect("s4"),
            s5: rect("s5"),
            img1: rect("img1"),
        });
    })()"#);
    assert_eq!(
        res,
        r#"{"s1":[100,50],"s2":[0,0],"s3":[100,96],"s4":[300,150],"s5":[100,100],"img1":[80,40]}"#
    );
    t.clean();
}

#[test]
fn wave6_table_sameobject_anchor_url_surrogates_adopt_and_window_stop() {
    let mut site = Site::default();
    site.route("/slow.txt", 200, &[("Content-Type", "text/plain")], b"ok");
    let mut t = site.page(r#"<!doctype html>
        <table id="tbl"><tbody id="tb"><tr id="tr"><td>A</td></tr></tbody></table>
        <a id="lnk" href="https://example.test:8443/dir/page.html?q=1#sec">x</a>
        <template id="tpl"><span>inner</span></template>
    "#);
    t.idle();

    let res = t.eval(r##"(() => {
        const tbl = document.getElementById("tbl");
        const tb = document.getElementById("tb");
        const tr = document.getElementById("tr");
        const same = [
            tbl.rows === tbl.rows,
            tbl.tBodies === tbl.tBodies,
            tb.rows === tb.rows,
            tr.cells === tr.cells,
        ];
        tbl.insertRow(-1);
        const rowsAfterInsert = tbl.rows.length;
        tbl.deleteRow(-1);

        const a = document.getElementById("lnk");
        const urlBefore = [a.origin, a.protocol, a.host, a.hostname, a.port, a.pathname, a.search, a.hash];
        a.pathname = "/next/path";
        a.search = "?k=2";
        a.hash = "#top";
        const hrefAfter = a.getAttribute("href");

        // CharacterData unpaired UTF-16 surrogates.
        const txt = document.createTextNode("\uD800a\uDC00");
        const sub = txt.substringData(0, 1).charCodeAt(0);
        txt.replaceData(1, 1, "\uD83D");
        const codes = [txt.data.charCodeAt(0), txt.data.charCodeAt(1), txt.data.charCodeAt(2)];

        // Document.adoptNode on template.content fragment.
        const other = document.implementation.createHTMLDocument("other");
        const tpl = document.getElementById("tpl");
        const adopted = other.adoptNode(tpl.content);
        const adoptedSame = adopted === tpl.content;
        const adoptedOwner = adopted.ownerDocument === other && adopted.firstChild.ownerDocument === other;

        // window.stop() async abort vs open-after-stop cancellation.
        window.__aborted = false;
        window.__openAborted = false;
        window.__sync = true;
        const x1 = new XMLHttpRequest();
        x1.onabort = () => { if (!window.__sync && x1.status === 0) window.__aborted = true; };
        x1.open("GET", "/slow.txt", true);
        x1.send(null);

        const x2 = new XMLHttpRequest();
        x2.onabort = () => { window.__openAborted = true; };
        x2.open("GET", "/slow.txt", true);
        x2.send(null);
        window.stop();
        x2.open("GET", "/slow.txt", true);
        window.__sync = false;

        return JSON.stringify({
            same, rowsAfterInsert, rowsAfterDelete: tbl.rows.length,
            urlBefore, hrefAfter, sub, codes, adoptedSame, adoptedOwner,
        });
    })()"##);
    assert_eq!(
        res,
        r##"{"same":[true,true,true,true],"rowsAfterInsert":2,"rowsAfterDelete":1,"urlBefore":["https://example.test:8443","https:","example.test:8443","example.test","8443","/dir/page.html","?q=1","#sec"],"hrefAfter":"https://example.test:8443/next/path?k=2#top","sub":55296,"codes":[55296,55357,56320],"adoptedSame":true,"adoptedOwner":true}"##
    );
    t.until("window.__aborted === true");
    assert_eq!(t.eval("String(window.__openAborted)"), "false");
    t.clean();
}
