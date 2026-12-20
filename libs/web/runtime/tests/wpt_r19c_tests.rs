#![forbid(unsafe_code)]
//! Which realm a child window's objects and `this` checks belong to, and the legacy Window and
//! event handler behaviour around them.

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

const THROWS: &str = "const throws = (f, T) => { try { f(); return false } catch (e) { return e instanceof T } };";

#[test]
fn results_belong_to_the_receivers_realm() {
    let mut page = page("<body><iframe></iframe>");
    let source = "const w = document.querySelector('iframe').contentWindow, d = w.document;
        const call = (name, ...a) => Document.prototype[name].call(d, ...a);
        const range = d.createRange(), context = d.createElement('canvas').getContext('2d');
        [call('querySelectorAll', 'p'), call('createEvent', 'Event'), call('createRange'),
         call('createNodeIterator', d.body), call('createTreeWalker', d.body), call('getElementsByTagName', 'p'),
         Range.prototype.cloneRange.call(range), CanvasRenderingContext2D.prototype.createImageData.call(context, 1, 1)]
            .every(o => o instanceof w.Object) + ',' +
        (d.getElementsByTagName('p') === call('getElementsByTagName', 'p')) + ',' +
        (d.getElementsByClassName('a') !== d.getElementsByClassName('b'))";
    assert_eq!(eval(&mut page, source), "true,true,true");
}

#[test]
fn a_child_windows_constructor_keeps_its_realm_and_new_target_picks_the_prototype() {
    let mut page = page("<body><iframe></iframe>");
    let source = "const w = document.querySelector('iframe').contentWindow;
        const url = p => DOMParser.prototype.parseFromString.call(p, 'x', 'text/html').documentURI;
        const bad = new w.Function(); bad.prototype = 1;
        const made = Reflect.construct(DOMParser, [], bad);
        [url(new w.DOMParser()), url(new DOMParser()) === document.documentURI,
         Object.getPrototypeOf(made) === w.DOMParser.prototype, url(made) === document.documentURI].join()";
    assert_eq!(eval(&mut page, source), "about:blank,true,true,true");
}

#[test]
fn a_child_windows_members_check_this_and_fall_back_to_their_own_window() {
    let mut page = page("<body><iframe></iframe>");
    let source = format!("{THROWS}
        const w = document.querySelector('iframe').contentWindow;
        const click = Object.getOwnPropertyDescriptor(w.HTMLElement.prototype, 'onclick').set;
        const navigate = Object.getOwnPropertyDescriptor(w, 'location').set;
        let heard; const add = w.addEventListener; add.call(null, 'ping', () => heard = true);
        w.dispatchEvent(new w.Event('ping'));
        [throws(() => click.call(Object.create(w.HTMLElement.prototype), null), w.TypeError),
         throws(() => new Proxy(w, {{}}).location = 'about:blank', w.TypeError), typeof navigate, heard].join()");
    assert_eq!(eval(&mut page, &source), "true,true,function,true");
}

#[test]
fn window_named_properties_are_read_through_their_own_object() {
    let mut page = page("<body><form name=a></form>");
    let source = "const named = Object.getPrototypeOf(Window.prototype);
        [named.a === document.forms[0], Reflect.get(named, 'a', {}) === document.forms[0],
         (document.fullscreenEnabled = false, document.fullscreenEnabled)].join()";
    assert_eq!(eval(&mut page, source), "true,true,true");
}

#[test]
fn simple_dialogs_answer_at_once() {
    let mut page = page("<body>");
    assert_eq!(eval(&mut page, "[alert('a'), confirm('b'), prompt('c'), print()].join()"), ",false,,");
}

#[test]
fn a_frame_without_its_srcdoc_loads_about_blank_again() {
    let mut page = page("<body><iframe srcdoc=x></iframe>");
    let text = "const f = document.querySelector('iframe'); f.contentDocument.body.textContent";
    assert_eq!(eval(&mut page, text), "x");
    eval(&mut page, "document.querySelector('iframe').removeAttribute('srcdoc')");
    assert_eq!(eval(&mut page, "[f.contentDocument.body.textContent === '', f.contentDocument.URL].join()"), "true,about:blank");
}

#[test]
fn noscript_is_markup_where_scripts_are_sandboxed_off() {
    let mut page = page("<body><iframe sandbox=allow-same-origin></iframe>");
    let source = "const d = document.querySelector('iframe').contentDocument;
        d.body.appendChild(d.createRange().createContextualFragment('<noscript><i></i></noscript>'));
        document.body.insertAdjacentHTML('beforeend', '<noscript><i></i></noscript>');
        [d.querySelector('noscript i') !== null, document.querySelector('noscript i') === null].join()";
    assert_eq!(eval(&mut page, source), "true,true");
}

#[test]
fn a_replaced_window_attribute_reads_back_through_the_window_proxy() {
    let mut page = page("<body><iframe></iframe>");
    let source = "const w = document.querySelector('iframe').contentWindow, mine = {};
        Reflect.set(w, 'self', mine, null); [w.self === mine, w.window === w, w.frames === w].join()";
    assert_eq!(eval(&mut page, source), "true,true,true");
}

#[test]
fn custom_property_transitions_are_css_transitions() {
    let html = "<!doctype html><style>@property --n { syntax: '<number>'; inherits: false; initial-value: 0 } \
        div { transition: --n 100s steps(2, start), --x 100s allow-discrete; --x: a }</style><div id=d></div>";
    let script = "const d = document.getElementById('d'); d.offsetTop; \
        d.style.setProperty('--n', '10'); d.style.setProperty('--x', 'b'); \
        const list = d.getAnimations().sort((a, b) => a.transitionProperty < b.transitionProperty ? -1 : 1); \
        const names = list.map(a => a.constructor.name + ':' + a.transitionProperty).join(); \
        const frames = list[1].effect.getKeyframes().map(k => k['--x'].trim()).join(); \
        const mid = getComputedStyle(d).getPropertyValue('--n').trim(); \
        list.forEach(a => a.finish()); \
        [names, frames, mid, getComputedStyle(d).getPropertyValue('--x').trim(), d.getAnimations().length].join('|');";
    assert_eq!(eval(&mut page(&html.replace('#', "%23")), script), "CSSTransition:--n,CSSTransition:--x|a,b|5|b|0");
}

const SCROLLER: &str = "<!doctype html><style>body { margin: 0 } \
    #s { width: 100px; height: 100px; overflow: scroll; container-type: scroll-state; scroll-snap-type: y mandatory } \
    #s div { height: 100px; scroll-snap-align: start } \
    %23t { --d: no } @container scroll-state(scrolled: bottom) { %23t { --d: yes } }</style>\
    <div id=s><div id=a><span id=t></span></div><div id=b></div><div id=c></div></div>";

#[test]
fn snap_events_name_the_newly_snapped_element() {
    let mut page = page(&SCROLLER.replace("#s", "%23s"));
    eval(&mut page, "window.seen = []; const s = document.getElementById('s'); s.offsetTop; \
        s.onscrollsnapchanging = e => seen.push('changing:' + e.snapTargetBlock.id); \
        s.addEventListener('scrollsnapchange', e => seen.push(e.constructor.name + ':' + e.snapTargetBlock.id + ':' + e.snapTargetInline)); \
        s.scrollTo(0, 90)");
    for _ in 0..3 {
        page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    let made = "new SnapEvent('x', {snapTargetBlock: s}).snapTargetBlock === s";
    assert_eq!(eval(&mut page, &format!("[seen.join(), s.scrollTop, {made}].join('|')")), "changing:b,SnapEvent:b:null|100|true");
}

#[test]
fn absolute_scrolls_leave_the_scrolled_state_alone() {
    let mut page = page(&SCROLLER.replace("#s", "%23s"));
    let read = "getComputedStyle(t).getPropertyValue('--d').trim()";
    let source = format!("const s = document.getElementById('s'), t = document.getElementById('t'); \
        const seen = [{read}]; s.scrollTop = 100; seen.push({read}); s.scrollTo(0, 0); seen.push({read}); \
        s.scrollBy(0, 100); seen.push({read}, s.scrollTop); seen.join()");
    assert_eq!(eval(&mut page, &source), "no,no,no,yes,100");
}
