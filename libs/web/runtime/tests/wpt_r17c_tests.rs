#![forbid(unsafe_code)]
//! `Location`, a detached frame's `parent`, the window's named properties object, legacy platform
//! object definitions, and detached or resizable buffers.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

fn page() -> PageSession {
    let mut page = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    page.handle_command(PageCommand::Navigate { url: "data:text/html,<body><p id=named class=a></p>".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    value.expect("eval result")
}

#[test]
fn location_stays_extensible_and_keeps_an_emptied_fragment() {
    let mut page = page();
    assert_eq!(eval(&mut page, "[Reflect.preventExtensions(location), Object.isExtensible(location)].join()"), "false,true");
    assert_eq!(eval(&mut page, "location.hash = ''; location.href.includes('#')"), "false");
    assert_eq!(eval(&mut page, "location.hash = 'x'; location.hash = ''; location.href.slice(-1)"), "#");
}

#[test]
fn a_removed_frame_has_no_parent() {
    let mut page = page();
    let source = "const f = document.body.appendChild(document.createElement('iframe')), w = f.contentWindow;
        const before = w.parent === window; f.remove(); [before, w.parent].map(String).join()";
    assert_eq!(eval(&mut page, source), "true,null");
}

#[test]
fn named_properties_object_refuses_definitions() {
    let mut page = page();
    let source = "const p = Object.getPrototypeOf(Window.prototype);
        const d = Object.getOwnPropertyDescriptor(p, 'named');
        [Object.prototype.toString.call(p), d.writable, d.enumerable, d.configurable,
         Reflect.defineProperty(p, 'x', { value: 1 }), Reflect.deleteProperty(p, 'named'),
         Reflect.preventExtensions(p)].join()";
    assert_eq!(eval(&mut page, source), "[object WindowProperties],true,false,true,false,false,false");
}

#[test]
fn token_list_indices_cannot_be_redefined_and_expandos_are_listed() {
    let mut page = page();
    let source = "const l = named.classList; l.extra = 1;
        [Reflect.defineProperty(l, '5', { value: 1 }), Reflect.deleteProperty(l, '0'),
         Reflect.ownKeys(l).join(' ')].join()";
    assert_eq!(eval(&mut page, source), "false,false,0 extra");
}

#[test]
fn detached_and_resizable_buffers_are_refused() {
    let mut page = page();
    let source = "const o = new OffscreenCanvas(1, 1); structuredClone(o, { transfer: [o] });
        const names = [];
        try { o.getContext('2d') } catch (e) { names.push(e.name) }
        try { new Response(new Uint8Array(new ArrayBuffer(4, { maxByteLength: 8 }))) } catch (e) { names.push(e.name) }
        names.join()";
    assert_eq!(eval(&mut page, source), "InvalidStateError,TypeError");
}

#[test]
fn property_indexed_keyframes_leave_offsets_unset() {
    let mut page = page();
    let source = "const e = new KeyframeEffect(named, { left: ['1px', '2px'] });
        e.getKeyframes().map(k => k.offset + ':' + k.computedOffset).join()";
    assert_eq!(eval(&mut page, source), "null:0,null:1");
}

struct Server;

impl NetTransport for Server {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let mut res = RawHttpResponse::new(200, b"<!doctype html><body></body>");
        res.headers.push(("Content-Type".into(), "text/html".into()));
        Ok(res)
    }
}

#[test]
fn a_script_injected_into_a_frame_resolves_location_against_that_frame() {
    let mut page = PageSession::with_transport(Size::new(400., 200.), RuntimeConfig::default(), Server);
    page.handle_command(PageCommand::Navigate { url: "https://page.test/".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    eval(&mut page, "const f = document.body.appendChild(document.createElement('iframe')); f.src = 'sub/a.html'; 0");
    let deadline = Instant::now() + WAIT;
    while eval(&mut page, "f.contentDocument.URL") != "https://page.test/sub/a.html" {
        assert!(Instant::now() < deadline, "the frame never loaded");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
    let source = "const d = f.contentDocument, s = d.createElement('script');
        s.textContent = \"location.href = '#foo'\"; d.body.appendChild(s); f.contentWindow.location.href";
    assert_eq!(eval(&mut page, source), "https://page.test/sub/a.html#foo");
}
