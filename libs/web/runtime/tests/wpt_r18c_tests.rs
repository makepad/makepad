#![forbid(unsafe_code)]
//! Window attributes on the global object, scroll snapping after a local layout, lazy frames and
//! smaller interface and embedded-content behaviour.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);

fn page(html: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    page.handle_command(PageCommand::Navigate { url: format!("data:text/html,{html}") }, &mut FixedTextMeasurer);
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

const THROWS: &str = "const throws = f => { try { f(); return false } catch (e) { return e instanceof TypeError } };";

#[test]
fn window_attributes_and_operations_check_their_receiver() {
    let mut page = page("<body>");
    let source = format!("{THROWS}
        const other = Object.create(globalThis);
        const get = k => Object.getOwnPropertyDescriptor(window, k).get;
        [throws(() => other.window), throws(() => other.self), throws(() => get('document').call(document.all)),
         throws(() => other.setTimeout(() => 1)), throws(() => btoa.call(other, '')),
         get('self').call(null) === window, get('name').call(undefined) === name].join()");
    assert_eq!(eval(&mut page, &source), "true,true,true,true,true,true,true");
}

#[test]
fn replaceable_window_attributes_become_data_properties() {
    let mut page = page("<body>");
    let source = format!("{THROWS}
        self = 1; innerWidth = 'w';
        const locked = k => {{ Object.defineProperty(window, k, {{ configurable: false }}); return throws(() => window[k] = 1) }};
        [self, innerWidth, Object.getOwnPropertyDescriptor(window, 'self').writable, locked('origin'),
         typeof Object.getOwnPropertyDescriptor(window, 'document').set,
         Object.getOwnPropertyDescriptor(window, 'window').configurable].join()");
    assert_eq!(eval(&mut page, &source), "1,w,true,true,undefined,false");
}

#[test]
fn a_child_window_has_attributes_of_its_own_realm() {
    let mut page = page("<body><iframe></iframe>");
    let source = "const w = document.querySelector('iframe').contentWindow;
        const own = Object.getOwnPropertyDescriptor(w, 'self').get;
        let error; try { own.call({}) } catch (e) { error = e }
        [w.self === w, w.window === w, w.parent === window, w.top === window, w.document !== document,
         typeof w.navigator.userAgent, error instanceof w.TypeError, own !== Object.getOwnPropertyDescriptor(window, 'self').get,
         own.call(null) === w, own.call(w) === w].join()";
    assert_eq!(eval(&mut page, source), "true,true,true,true,true,string,true,true,true,true");
}

#[test]
fn a_locally_laid_out_snap_target_is_snapped_to() {
    let mut page = page("<body><div id=s style='width:100px;height:100px;overflow:auto;scroll-snap-type:y mandatory;contain:strict'>\
<div style='height:100px;scroll-snap-align:start'></div><div id=t style='height:300px'></div></div>");
    eval(&mut page, "s.scrollTop");
    assert_eq!(eval(&mut page, "t.style.scrollSnapAlign = 'start'; t.style.marginTop = '20px'; s.scrollTop = 110; s.scrollTop"), "120");
}

#[test]
fn a_lazy_frame_loads_when_it_nears_the_viewport() {
    let mut page = page("<body><div style='height:5000px'></div><iframe loading=lazy srcdoc=x></iframe>");
    let text = "document.querySelector('iframe').contentDocument.body.textContent";
    assert_eq!(eval(&mut page, text), "");
    eval(&mut page, "document.querySelector('iframe').scrollIntoView()");
    assert_eq!(eval(&mut page, text), "x");
}

#[test]
fn a_parsed_html_document_is_an_html_document() {
    let mut page = page("<body>");
    let source = "[document instanceof HTMLDocument, Object.getPrototypeOf(new Document()) === Document.prototype,
        OffscreenCanvasRenderingContext2D.prototype.fill !== CanvasRenderingContext2D.prototype.fill].join()";
    assert_eq!(eval(&mut page, source), "true,true,true");
}

#[test]
fn a_frame_load_event_does_not_bubble() {
    let mut page = page("<body>");
    eval(&mut page, "var f = document.createElement('iframe'), seen; f.onload = e => seen = e.bubbles; document.body.append(f)");
    assert_eq!(eval(&mut page, "String(seen)"), "false");
}

#[test]
fn a_sizes_entry_with_a_stray_closer_is_skipped() {
    let mut page = page("<body><img sizes='(min-width:0) or (]) 100vw, 1px' srcset='data:,a 1w, data:,b 400w'>");
    assert_eq!(eval(&mut page, "document.querySelector('img').currentSrc"), "data:,a");
}

#[test]
fn another_window_checks_the_receiver_it_is_reached_through() {
    let mut page = page("<body><iframe></iframe>");
    let source = format!("{THROWS}
        const w = document.querySelector('iframe').contentWindow;
        const get = Object.getOwnPropertyDescriptor(window, 'location').get;
        [throws(() => get.call({{}})),
         get.call(w) === w.location, get.call(null) === window.location,
         (() => {{ try {{ Object.create(w).window }} catch (e) {{ return e instanceof w.TypeError }} }})(),
         (() => {{ try {{ Object.create(w).name = 'x' }} catch (e) {{ return e instanceof w.TypeError }} }})(),
         w.window === w].join()");
    assert_eq!(eval(&mut page, &source), "true,true,true,true,true,true");
}
