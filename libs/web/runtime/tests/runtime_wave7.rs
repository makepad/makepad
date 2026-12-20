#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::Duration;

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
        let (wake, _wakes) = mpsc::channel();
        let mock = Arc::new(self.mock);
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || { let _ = wake.send(()); })),
            ..Default::default()
        };
        let mut tab = Tab {
            page: PageSession::with_transport(Size::new(800., 600.), config, Transport { mock }),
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
}

#[test]
fn name_validation_and_processing_instruction_surrogates() {
    let mut tab = Site::default().page("<!doctype html><div></div>");
    assert_eq!(
        tab.eval(r#"(() => {
            const throws = (fn) => { try { fn(); return false; } catch (e) { return e.name; } };
            const r1 = throws(() => document.createElement("1bad"));
            const r2 = throws(() => document.createElementNS(null, "a:b:c"));
            const elNs = document.createElementNS("http://example.test", "a:b:c");
            const r2b = throws(() => document.createElementNS("http://example.test", "a:b c"));
            const el = document.createElement("div");
            el.setAttribute("data-ok", "1");
            const r3 = throws(() => el.setAttribute("bad name", "1"));
            const r4 = throws(() => document.createProcessingInstruction("pi", "a?>b"));
            const pi = document.createProcessingInstruction("pi", "hi\uD800");
            return [r1, r2, elNs.prefix + "|" + elNs.localName, r2b, r3, r4, pi.target, pi.data.length].join(",");
        })()"#),
        "InvalidCharacterError,NamespaceError,a|b:c,InvalidCharacterError,InvalidCharacterError,InvalidCharacterError,pi,3"
    );
}

#[test]
fn move_before_preserves_focus_popover_and_manual_slots() {
    let mut tab = Site::default().page(r#"<!doctype html>
        <div id="a"><input id="inp" value="hello"><div id="pop" popover="manual">P</div></div>
        <div id="b"></div>
        <div id="host"><span id="s1">One</span><span id="s2">Two</span></div>
    "#);
    assert_eq!(
        tab.eval(r#"(() => {
            inp.focus();
            inp.setSelectionRange(1, 4);
            pop.showPopover();
            const beforeOpen = pop.matches(":popover-open");
            b.moveBefore(inp, null);
            b.moveBefore(pop, null);
            const sr = host.attachShadow({ mode: "open", slotAssignment: "manual" });
            const slot = document.createElement("slot");
            sr.appendChild(slot);
            slot.assign(s2);
            return [
                document.activeElement === inp,
                inp.selectionStart,
                inp.selectionEnd,
                beforeOpen,
                pop.matches(":popover-open"),
                sr.slotAssignment,
                slot.assignedNodes().length,
                slot.assignedNodes()[0] === s2
            ].join(",");
        })()"#),
        "true,1,4,true,true,manual,1,true"
    );
}

#[test]
fn related_target_retargets_across_shadow_boundaries() {
    let mut tab = Site::default().page("<!doctype html><div id='host'></div><div id='host2'></div>");
    assert_eq!(
        tab.eval(r#"(() => {
            const sr = host.attachShadow({ mode: "open" });
            const sr2 = host2.attachShadow({ mode: "open" });
            const inner = document.createElement("button");
            const rel = document.createElement("span");
            sr.append(inner);
            sr2.append(rel);
            let innerRel = null, hostRel = null;
            inner.addEventListener("mouseover", e => { innerRel = e.relatedTarget; });
            host.addEventListener("mouseover", e => { hostRel = e.relatedTarget; });
            inner.dispatchEvent(new MouseEvent("mouseover", { bubbles: true, composed: true, relatedTarget: rel }));
            return [innerRel === host2, hostRel === host2].join(",");
        })()"#),
        "true,true"
    );
}

#[test]
fn selectors_level4_scope_dir_dashmatch_and_xml_case() {
    let mut tab = Site::default().page(r#"<!doctype html>
        <div id="wrap" dir="rtl">
            <p lang="fr-CA" class="hit" align="center">Bonjour</p>
            <p lang="en">Hello</p>
        </div>
    "#);
    assert_eq!(
        tab.eval(r#"(() => {
            const m1 = wrap.querySelectorAll(":scope > p[lang|='fr']").length;
            const m2 = wrap.matches(":dir(rtl)");
            // CSS Syntax 3 §5.4.8 auto-closes `[align='center'` at EOF.
            const eofOk = document.querySelector("[align='center'") !== null;
            let bad = false;
            try { document.querySelector(":::invalid"); } catch (e) { bad = e.name === "SyntaxError"; }
            const xdoc = new DOMParser().parseFromString("<Root xml:lang='de'><Child/></Root>", "application/xml");
            const x1 = xdoc.querySelector("Child") !== null;
            const x2 = xdoc.querySelector("child") === null;
            const x3 = xdoc.querySelector("[*|lang='de']") !== null;
            return [m1, m2, eofOk, bad, x1, x2, x3].join(",");
        })()"#),
        "1,true,true,true,true,true,true"
    );
}

#[test]
fn iframe_blank_has_private_bindings_and_distinct_intrinsics() {
    let mut tab = Site::default().page("<!doctype html><body>");
    assert_eq!(
        tab.eval(r#"(() => {
            const child = () => document.body.appendChild(document.createElement("iframe")).contentWindow;
            const w = child(), sibling = child();
            const objects = [window, w, w.Object, w.Function, w.Proxy, w.Proxy.revocable,
                w.ArrayBuffer, w.Uint8Array, w.AbortSignal, w.EventTarget, w.Text, w.Comment,
                w.Request, w.Response, Response.redirect, w.Response.redirect];
            const leaks = objects.flatMap(o => Object.getOwnPropertyNames(o))
                .filter(key => key.startsWith("__makepad") || key === "__fRedir");
            const native = [Response.redirect, w.Response.redirect].every(fn =>
                fn.length === 1 && fn.toString().includes("[native code]"));
            const isolated = ["Array", "Object", "Error", "Function", "navigator"].every(key =>
                w[key] !== window[key] && w[key] !== sibling[key]);
            w.Array.prototype.childOnly = 1;
            return [leaks.join(), native, isolated, new w.Array().childOnly,
                [].childOnly, new sibling.Array().childOnly, w.Object.prototype.constructor === w.Object,
                w.Function("return document")() === w.document, new w.Text().ownerDocument === w.document,
                w.location.href, w.parent === window, w.globalThis === w].join("|");
        })()"#),
        "|true|true|1|||true|true|true|about:blank|true|true"
    );
}

#[test]
fn iframe_lazy_interfaces_initialize_in_their_own_window() {
    let mut tab = Site::default().page("<!doctype html><iframe id=f></iframe>");
    assert_eq!(
        tab.eval(r#"(() => {
            const w = f.contentWindow;
            const point = new w.DOMPoint(3, 4);
            return [point instanceof w.DOMPoint, point instanceof DOMPoint,
                structuredClone(point).x, w.CSS.px(5) instanceof w.CSSUnitValue,
                typeof w.StyleSheet, w.StyleSheet !== StyleSheet].join();
        })()"#),
        "true,false,3,true,function,true"
    );
}

#[test]
fn cross_realm_window_event_and_inactive_listener() {
    let mut tab = Site::default().page("<!doctype html><iframe id='f'></iframe>");
    assert_eq!(
        tab.eval(r#"(() => {
            const fw = f.contentWindow;
            const fd = f.contentDocument;
            const el = fd.createElement("div");
            fd.body.appendChild(el);
            let seenOuter = false;
            const cb = new fw.Function("e", "window._ev = window.event === e;");
            el.addEventListener("ping", cb);
            el.addEventListener("ping", (e) => { seenOuter = window.event === e; });
            el.dispatchEvent(new Event("ping"));
            const seenInner = fw._ev === true;
            // Remove iframe -> callbacks from inactive realm must not run.
            const cb2 = new fw.Function("window._after = true;");
            document.body.addEventListener("after", cb2);
            f.remove();
            document.body.dispatchEvent(new Event("after"));
            const calledAfterDetach = fw._after === true;
            return [seenInner, seenOuter, calledAfterDetach].join(",");
        })()"#),
        "true,true,false"
    );
}

#[test]
fn static_css_module_script_and_fetch_multi_globals() {
    let mut site = Site::default();
    site.route("/mod.css", 200, &[("Content-Type", "text/css")], b"body { color: rgb(1, 2, 3); }");
    site.route(
        "/sub/page.html",
        200,
        &[("Content-Type", "text/html")],
        b"<!doctype html><div>sub</div>",
    );
    let mut tab = site.page(r#"<!doctype html>
        <iframe id="f" src="/sub/page.html"></iframe>
        <script type="module">
            import sheet from "/mod.css" with { type: "css" };
            window._cssMod = sheet.cssRules.length + ":" + sheet.cssRules[0].style.color;
        </script>
    "#);
    tab.idle();
    assert_eq!(
        tab.eval(r#"(() => {
            const req = new f.contentWindow.Request("foo.txt");
            const resp = f.contentWindow.Response.redirect("bar.txt", 302);
            const redirect = f.contentWindow.Response.redirect;
            const detached = redirect.call(Response, "next");
            return [window._cssMod, req.url, resp.headers.get("location"), detached.status,
                detached.headers.get("location"), detached instanceof f.contentWindow.Response].join("|");
        })()"#),
        "1:rgb(1, 2, 3)|https://page.test/sub/foo.txt|https://page.test/sub/bar.txt|302|https://page.test/sub/next|true"
    );
}

#[test]
fn iframe_viewport_units_sticky_offset_and_first_letter_display() {
    let mut tab = Site::default().page(r#"<!doctype html>
        <style>
            iframe { width: 200px; height: 100px; }
            #fl::first-letter { float: left; display: flex; }
            #fn::first-line { float: left; display: flex; }
            #grid { display: grid; grid-template-columns: 100px 200px; width: 300px; }
            #item { margin-left: 10%; padding-left: 20%; }
        </style>
        <iframe id="f"></iframe>
        <div id="fl">Hello</div>
        <div id="fn">World</div>
        <div id="grid"><div id="item">A</div></div>
    "#);
    assert_eq!(
        tab.eval(r#"(() => {
            const doc = f.contentDocument;
            const win = f.contentWindow;
            doc.body.innerHTML = "<style>*{margin:0} body{height:100%} div{height:calc(1dvw + 10%)}</style><div></div>";
            const vh = win.getComputedStyle(doc.querySelector("div")).height;
            const fl = getComputedStyle(document.getElementById("fl"), "::first-letter").display;
            const fn = getComputedStyle(document.getElementById("fn"), "::first-line").display;
            const cs = getComputedStyle(document.getElementById("item"));
            return [vh, fl, fn, cs.marginLeft, cs.paddingLeft].join(",");
        })()"#),
        "12px,block,inline,10px,20px"
    );
}

#[test]
fn svg_text_dom_matrix_text_transform_and_empty_url() {
    let mut tab = Site::default().page(r#"<!doctype html>
        <style>
            @import url("");
            #bg { background-image: url(""); }
            #cap { text-transform: capitalize; }
            #geo { text-transform: uppercase; }
            #kana { text-transform: full-size-kana; }
            #math { text-transform: math-auto; }
        </style>
        <div id="bg"></div>
        <svg><text id="txt" x="10" y="20">A<tspan style="display:contents">BC</tspan></text></svg>
        <div id="cap">hello foo-bar foo_bar</div>
        <div id="geo">ა</div>
        <span id="kana">ぁ</span>
        <span id="math">A</span>
    "#);
    assert_eq!(
        tab.eval(r#"(() => {
            const m = new DOMMatrix("matrix3d(1,2,0,0, 0,1,0,0, 0,0,1,0, 10,20,0,1)");
            const count = txt.getNumberOfChars();
            const pos = txt.getStartPositionOfChar(1).x >= 10;
            window.getSelection().setBaseAndExtent(kana.firstChild, 0, kana.firstChild, 1);
            const k = window.getSelection().toString();
            window.getSelection().setBaseAndExtent(math.firstChild, 0, math.firstChild, 1);
            const ma = window.getSelection().toString();
            const selfReqs = performance.getEntriesByType("resource").filter(e => e.name === location.href).length;
            return [m.m12, m.m41, count, pos, cap.innerText, geo.innerText, k, ma, selfReqs].join("|");
        })()"#),
        "2|10|3|true|Hello Foo-Bar Foo_bar|Ა|あ|𝐴|0"
    );
}

#[test]
fn animations_3d_transform_grid_tracks_opacity_auto_and_bg_size() {
    let mut tab = Site::default().page(r#"<!doctype html>
        <div id="t1" style="opacity: 0.4"></div>
        <div id="t2" style="background-size: auto, contain"></div>
        <div id="t3"></div>
    "#);
    assert_eq!(
        tab.eval(r#"(() => {
            const a1 = t1.animate({ opacity: ["auto", "0"] }, { duration: 1000, fill: "both" });
            a1.pause(); a1.currentTime = 250;
            const op = getComputedStyle(t1).opacity;
            const a2 = t2.animate(
                [{ backgroundSize: "100px 150px", composite: "add" }, { backgroundSize: "200px 250px", composite: "replace" }],
                { duration: 1000, fill: "both" }
            );
            a2.pause(); a2.currentTime = 500;
            const bg = getComputedStyle(t2).backgroundSize;
            const a3 = t3.animate(
                [{ transform: "matrix3d(2,0,0,0, 0,2,0,0, 0,0,0,0, 0,0,0,1)" }, { transform: "matrix(3,0,0,3,0,0)" }],
                { duration: 1000, fill: "both" }
            );
            a3.pause(); a3.currentTime = 250;
            const tf = getComputedStyle(t3).transform;
            return [op, bg, tf.startsWith("matrix3d(2,")].join("|");
        })()"#),
        "0.75|150px 200px|true"
    );
}

#[test]
fn enhanced_hit_testing_radius_clip_margin_svg_clip_3d_and_block_in_inline() {
    let mut tab = Site::default().page(r##"<!doctype html>
        <style>
            body { margin: 0; height: 400px; }
            #wrap { position: absolute; left: 0; top: 0; width: 100px; height: 100px; }
            #rad { width: 100px; height: 100px; border-radius: 50%; overflow: hidden; }
            #radChild { width: 100px; height: 100px; background: green; }
            #cm { position: absolute; left: 150px; top: 0; width: 50px; height: 50px; overflow: clip; overflow-clip-margin: 30px; }
            #cmChild { width: 120px; height: 40px; }
            #cbox { position: absolute; left: 0; top: 150px; width: 100px; height: 100px; clip-path: url(#dia); }
            #scene { position: absolute; left: 150px; top: 150px; width: 100px; height: 100px; perspective: 600px; }
            #back { width: 100%; height: 100%; transform-style: preserve-3d; transform: rotateY(-180deg); }
            #frontCard { position: absolute; width: 100%; height: 100%; backface-visibility: hidden; transform: rotateY(180deg); }
            #hiddenCard { position: absolute; width: 100%; height: 100%; backface-visibility: hidden; }
            #bii { position: absolute; left: 300px; top: 0; }
        </style>
        <div id="wrap"><div id="rad"><div id="radChild"></div></div></div>
        <div id="cm"><div id="cmChild"></div></div>
        <div id="cbox"></div>
        <svg height="0"><clipPath id="dia" clipPathUnits="objectBoundingBox" transform="scale(0.01, 0.01)">
            <polygon points="50,0 100,50 50,100 0,50"/>
        </clipPath></svg>
        <div id="scene"><div id="back"><div id="frontCard"></div><div id="hiddenCard"></div></div></div>
        <div id="bii"><a id="lnk" href="#"><h3 id="hdr" style="margin:0;width:50px;height:20px">X</h3></a></div>
    "##);
    assert_eq!(
        tab.eval(r#"(() => {
            const rOut = document.elementFromPoint(5, 5).id;
            const rIn = document.elementFromPoint(50, 50).id;
            const cmIn = document.elementFromPoint(215, 20).id;
            const cmOut = document.elementFromPoint(240, 20).tagName;
            const cpIn = document.elementFromPoint(50, 200).id;
            const cpOut = document.elementFromPoint(10, 160).tagName;
            const p3d = document.elementFromPoint(200, 200).id;
            const efp = document.elementsFromPoint(325, 10).map(e => e.id || e.tagName).slice(0, 3).join(">");
            return [rOut, rIn, cmIn, cmOut, cpIn, cpOut, p3d, efp].join("|");
        })()"#),
        "wrap|radChild|cmChild|BODY|cbox|BODY|frontCard|hdr>lnk>bii"
    );
}

#[test]
fn selector_targets_and_attribute_names_follow_document_and_namespace_changes() {
    let mut tab = Site::default().page("<!doctype html>");
    tab.load("https://page.test/#first%20item", r#"<!doctype html>
        <section><input id="first item" type="text"><span id="second"></span></section>"#);
    assert_eq!(tab.eval(r#"(() => {
        const first = document.querySelector('section > :target[TYPE="TEXT"]');
        const span = document.getElementById('second');
        span.setAttributeNS('urn:test', 'q:type', 'mixed');
        const initial = span.matches('[*|type="MIXED" i]') && !span.matches('[|type]');
        span.setAttribute('type', 'plain');
        const both = span.matches('[|TYPE="PLAIN"][*|type="mixed"]');
        span.removeAttributeNS('urn:test', 'type');
        history.replaceState(null, '', '#second');
        // Outside HTML a name and a value keep their case.
        const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
        svg.setAttribute('viewBox', '0 0 1 1');
        svg.setAttribute('type', 'a');
        const exact = svg.matches('[viewBox][type=a]') && !svg.matches('[viewbox]') && !svg.matches('[type=A]');
        return [first.id, initial, both, exact, span.matches(':target:not([*|type="mixed"])'),
                document.querySelectorAll('section > :target').length].join(',');
    })()"#), "first item,true,true,true,true,1");
}
