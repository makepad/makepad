//! Slice 4 runtime SVG tests:
//! - Stable `SvgHandle` reuse across inline `<svg>` restyles & `ResourceOp::RemoveSvg` on disconnect
//! - Skipping unaffected inline `<svg>`s on unrelated CSS animations
//! - `<clipPath>` hit-testing delegated to `makepad-svg` (`<path>` and rounded `<rect rx/ry>`)
//! - UTF-8 safety on `<embed type>` / SVG style validation & `#svgView(...)` fragments.

#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, SvgHandle};
use std::sync::Arc;
use std::time::Duration;

const BASE: &str = "https://svg-s4.test/";

struct MockNet(Arc<MockTransport>);
impl NetTransport for MockNet {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

struct Harness {
    page: PageSession,
    put_svgs: Vec<(SvgHandle, String)>,
    removed_svgs: Vec<SvgHandle>,
    console: Vec<(u8, String)>,
}

impl Harness {
    fn new(mock: MockTransport) -> Self {
        let config = RuntimeConfig::default();
        let page = PageSession::with_transport(Size::new(400.0, 300.0), config, MockNet(Arc::new(mock)));
        Self { page, put_svgs: Vec::new(), removed_svgs: Vec::new(), console: Vec::new() }
    }

    fn collect(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut out = None;
        for ev in events {
            match ev {
                RuntimeEvent::Resource(ResourceOp::PutSvg { handle, source }) => self.put_svgs.push((handle, source)),
                RuntimeEvent::Resource(ResourceOp::RemoveSvg { handle }) => self.removed_svgs.push(handle),
                RuntimeEvent::Page(PageEvent::Console { level, message }) => self.console.push((level, message)),
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "JS eval failed: {value}, console={:?}", self.console);
                    out = Some(value);
                }
                _ => {}
            }
        }
        out
    }

    fn load(&mut self, html: &str) {
        self.put_svgs.clear();
        self.removed_svgs.clear();
        let evs = self.page.handle_command(
            PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() },
            &mut FixedTextMeasurer,
        );
        self.collect(evs);
        let idle = self.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
        self.collect(idle);
    }

    fn eval(&mut self, js: &str) -> String {
        let evs = self.page.handle_command(
            PageCommand::EvalJs { id: 1, source: js.into() },
            &mut FixedTextMeasurer,
        );
        self.collect(evs).unwrap()
    }

    fn tick(&mut self, dt_ms: u64) {
        let evs = self.page.advance_time(Duration::from_millis(dt_ms), true, &mut FixedTextMeasurer);
        self.collect(evs);
    }
}

#[test]
fn inline_svg_restyle_reuses_handle_and_disconnect_emits_remove_svg() {
    let mut h = Harness::new(MockTransport::default());
    h.load(r#"<!doctype html><style>
        @keyframes pulse { from { opacity: 0.2; } to { opacity: 1.0; } }
        #spinner { width: 20px; height: 20px; animation: pulse 400ms linear infinite; }
        .red rect { fill: rgb(255, 0, 0); }
        .green rect { fill: rgb(0, 128, 0); }
    </style>
    <div id="spinner"></div>
    <svg id="icon" class="red" width="40" height="40"><rect width="40" height="40"/></svg>
    <svg id="static" width="24" height="24"><circle cx="12" cy="12" r="10" fill="blue"/></svg>"#);

    assert_eq!(h.put_svgs.len(), 2, "two connected inline SVGs should emit two PutSvgs");
    let icon_handle = h.put_svgs.iter().find(|(_, s)| s.contains("id=\"icon\"")).expect("icon svg").0;
    let static_handle = h.put_svgs.iter().find(|(_, s)| s.contains("id=\"static\"")).expect("static svg").0;
    assert_ne!(icon_handle, static_handle);
    assert!(h.removed_svgs.is_empty());

    // Restyle #icon multiple times: must reuse the exact same SvgHandle without leaking new IDs.
    h.put_svgs.clear();
    assert_eq!(h.eval("var icon = document.getElementById('icon'), nameValue = icon.className;
        [nameValue instanceof SVGAnimatedString, Reflect.set(icon, 'className', 'other'),
         icon.className === nameValue, nameValue.baseVal].join()"), "true,false,true,red");
    h.eval("nameValue.baseVal = 'green';");
    h.tick(16);
    assert_eq!(h.put_svgs.len(), 1, "only the restyled inline SVG should update");
    assert_eq!(h.put_svgs[0].0, icon_handle, "restyle must reuse stable SvgHandle");
    assert!(h.put_svgs[0].1.contains("rgb(0, 128, 0)"), "updated fill forwarded: {}", h.put_svgs[0].1);

    h.put_svgs.clear();
    h.eval("document.getElementById('icon').className.baseVal = 'red';");
    h.tick(16);
    assert_eq!(h.put_svgs.len(), 1);
    assert_eq!(h.put_svgs[0].0, icon_handle, "second restyle still reuses the same SvgHandle");

    // Advance animation ticks while only HTML #spinner animates: unaffected SVGs must not re-emit PutSvg.
    h.put_svgs.clear();
    h.tick(50);
    h.tick(50);
    assert!(h.put_svgs.is_empty(), "unrelated HTML animation must skip unchanged inline SVGs");

    // Disconnect #icon -> emits ResourceOp::RemoveSvg for icon_handle only.
    h.removed_svgs.clear();
    h.eval("document.getElementById('icon').remove();");
    h.tick(16);
    assert_eq!(h.removed_svgs, vec![icon_handle], "disconnecting #icon must emit RemoveSvg(icon_handle)");

    // Disconnect #static (now zero inline SVGs remain) -> emits ResourceOp::RemoveSvg for static_handle.
    h.removed_svgs.clear();
    h.eval("document.getElementById('static').remove();");
    h.tick(16);
    assert_eq!(h.removed_svgs, vec![static_handle], "removing last inline SVG must emit RemoveSvg(static_handle)");
    assert_eq!(h.page.stats().js_errors, 0);
}

#[test]
fn hit_test_clip_path_supports_path_and_rounded_rect() {
    let mut h = Harness::new(MockTransport::default());
    h.load(r#"<!doctype html><style>
        html, body { margin: 0; padding: 0; }
        #tri-box {
            position: absolute; left: 0px; top: 0px; width: 100px; height: 100px;
            background: green; clip-path: url(#tri);
        }
        #rr-box {
            position: absolute; left: 120px; top: 0px; width: 100px; height: 100px;
            background: blue; clip-path: url(#rrect);
        }
    </style>
    <svg width="0" height="0" style="position:absolute">
        <defs>
            <clipPath id="tri"><path d="M 0 0 L 100 0 L 0 100 Z"/></clipPath>
            <clipPath id="rrect"><rect x="0" y="0" width="100" height="100" rx="40" ry="40"/></clipPath>
        </defs>
    </svg>
    <div id="tri-box"></div>
    <div id="rr-box"></div>"#);

    // Inside the upper-left triangle `<path>` -> hits #tri-box.
    assert_eq!(h.eval("document.elementFromPoint(20, 20).id"), "tri-box");
    // Outside the diagonal hypotenuse of `<path>` (still inside 100x100 box) -> clipped out!
    assert_ne!(h.eval("document.elementFromPoint(80, 80).id"), "tri-box");

    // Center of rounded `<rect rx="40" ry="40">` -> hits #rr-box.
    assert_eq!(h.eval("document.elementFromPoint(170, 50).id"), "rr-box");
    // Far top-left corner of `<rect rx="40" ry="40">` (dist to corner center (40,40) is ~53.7 > 40) -> clipped out!
    assert_ne!(h.eval("document.elementFromPoint(122, 2).id"), "rr-box");
    assert_eq!(h.page.stats().js_errors, 0);
}

#[test]
fn svg_view_fragment_and_utf8_embed_safety() {
    let mut mock = MockTransport::default();
    let url = Url::parse_with_base("/sheet.svg", &Url::parse(BASE).unwrap()).unwrap();
    let mut resp = RawHttpResponse::new(
        200,
        b"<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 200 200'><rect width='200' height='200' fill='green'/></svg>",
    );
    resp.headers.push(("Content-Type".into(), "image/svg+xml".into()));
    mock.insert("GET", &url, resp);

    let mut h = Harness::new(mock);
    h.load(r#"<!doctype html>
        <embed type="€€€" src="/sheet.svg">
        <img id="v" src="/sheet.svg#svgView(viewBox(10,20,30,40);preserveAspectRatio(none))">
        <svg id="s" width="20" height="20"><rect width="20" height="20"/></svg>"#);
    // Multibyte CSSOM SVG property value must not panic during validation.
    let _ = h.eval("document.querySelector('#s rect').style.fill = '€€€€'; 'ok'");
    assert!(
        h.put_svgs.iter().any(|(_, s)| s.contains("viewBox=\"10 20 30 40\"") && s.contains("preserveAspectRatio=\"none\"")),
        "expected #svgView(...) to patch viewBox and preserveAspectRatio, got {:?}",
        h.put_svgs
    );
    assert_eq!(h.page.stats().js_errors, 0);
}

#[test]
fn inline_svg_inherits_css_fill_and_skips_defs_only_spritesheets() {
    let mut h = Harness::new(MockTransport::default());
    h.load(r#"<!doctype html><style>
        .wrap { color: rgb(241, 241, 241); fill: currentcolor; stroke: rgb(10, 20, 30); }
    </style>
    <svg id="empty"></svg>
    <svg id="sprite"><defs><g id="ico"><path d="M0 0h10v10z"/></g></defs></svg>
    <div class="wrap">
        <svg id="icon" width="24" height="24" viewBox="0 0 24 24"><path d="M2 2h20v20H2z"/></svg>
    </div>"#);
    assert_eq!(
        h.eval("[getComputedStyle(document.getElementById('icon')).fill, getComputedStyle(document.getElementById('icon')).stroke].join('|')"),
        "rgb(241, 241, 241)|rgb(10, 20, 30)"
    );
    // Only #icon (and optional DOC_DEFS) should emit PutSvg; empty and defs-only spritesheets must not.
    let non_doc_defs: Vec<_> = h.put_svgs.iter().filter(|(handle, _)| *handle != SvgHandle::DOC_DEFS).collect();
    assert_eq!(non_doc_defs.len(), 1, "expected only #icon PutSvg, got {:?}", non_doc_defs);
    assert!(
        non_doc_defs[0].1.contains("color:rgba(241, 241, 241, 1)")
            && non_doc_defs[0].1.contains("fill:currentcolor")
            && non_doc_defs[0].1.contains("stroke:rgb(10, 20, 30)"),
        "expected inherited color/fill/stroke forwarded into inline SVG CSS, got {}",
        non_doc_defs[0].1
    );
    assert_eq!(h.page.stats().js_errors, 0);
}

#[test]
fn inline_svg_inherits_ancestor_visibility_hidden_and_updates_on_toggle() {
    let mut h = Harness::new(MockTransport::default());
    h.load(r#"<!doctype html><style>
        .hide { visibility: hidden; }
        .show { visibility: visible; }
    </style>
    <div id="wrap" class="hide">
        <svg id="hidden-icon" width="24" height="24" viewBox="0 0 24 24"><rect width="24" height="24" fill="red"/></svg>
        <svg id="partial-icon" width="24" height="24" viewBox="0 0 24 24">
            <rect width="24" height="24" fill="red"/>
            <rect class="show" width="12" height="12" fill="lime"/>
        </svg>
    </div>"#);
    let non_doc_defs: Vec<_> = h.put_svgs.iter().filter(|(handle, _)| *handle != SvgHandle::DOC_DEFS).collect();
    assert_eq!(non_doc_defs.len(), 2, "expected PutSvg for both inline SVGs, got {:?}", non_doc_defs);
    for (_, src) in &non_doc_defs {
        assert!(src.contains("visibility:hidden"), "expected inherited visibility:hidden on inline SVG, got {src}");
    }
    let hidden_pic = makepad_web_paint::SvgPicture::parse(&non_doc_defs[0].1).expect("parse hidden SVG");
    let hidden_fb = makepad_web_paint::rasterize_svg_document(&hidden_pic.doc, 24, 24, true);
    assert!(hidden_fb.rgba.iter().all(|&b| b == 0), "visibility:hidden inline SVG must draw zero opaque pixels");
    let partial_pic = makepad_web_paint::SvgPicture::parse(&non_doc_defs[1].1).expect("parse partial SVG");
    let partial_fb = makepad_web_paint::rasterize_svg_document(&partial_pic.doc, 24, 24, true);
    assert!(partial_fb.rgba.chunks_exact(4).any(|p| p[1] > 200 && p[3] == 255), "visibility:visible descendant must still draw");
    assert!(partial_fb.rgba.chunks_exact(4).all(|p| p[0] == 0), "hidden sibling rect must stay transparent");

    h.put_svgs.clear();
    assert_eq!(h.eval("document.getElementById('wrap').className = 'show'; 'ok'"), "ok");
    let updated: Vec<_> = h.put_svgs.iter().filter(|(handle, _)| *handle != SvgHandle::DOC_DEFS).collect();
    assert_eq!(updated.len(), 2, "toggling ancestor visibility must re-emit inline SVGs");
    assert!(!updated[0].1.contains("visibility:hidden"), "visible toggle must clear visibility:hidden, got {}", updated[0].1);
    assert_eq!(h.page.stats().js_errors, 0);
}
