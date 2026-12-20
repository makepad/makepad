//! Geometry Interfaces, CSS Typed OM, User Timing, View Transitions and Shadow DOM with
//! constructed style sheets, as their WPT suites observe them.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), Default::default(), MockTransport::default());
    let html = "<!doctype html><div id=d></div>".to_string();
    page.handle_command(PageCommand::LoadHtml { html, base_url: "https://app.example/".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

/// Turns the event loop a few times, then reads `expr`.
fn settle(page: &mut PageSession, expr: &str) -> String {
    for _ in 0..5 {
        page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    eval(page, expr)
}

const THROWS: &str = "window.throws = f => { try { f(); return 'no' } catch (e) { return e.name } };";

#[test]
fn geometry_interfaces_have_webidl_shapes_and_legacy_aliases() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const proto = DOMMatrixReadOnly.prototype;
        [Object.getOwnPropertyDescriptor(proto, 'translate').enumerable,
         Object.getOwnPropertyDescriptor(proto, 'm11').get.name,
         Object.getOwnPropertyDescriptor(DOMMatrix.prototype, 'a').set.name,
         Object.getOwnPropertyDescriptor(DOMPoint, 'fromPoint').enumerable,
         Object.prototype.hasOwnProperty.call(DOMMatrix, 'fromFloat32Array'),
         DOMMatrix.fromMatrix({a: 2}) instanceof DOMMatrix,
         SVGPoint === DOMPoint, SVGRect === DOMRect, SVGMatrix === DOMMatrix,
         throws(() => proto.is2D),
         throws(() => new DOMMatrix('scale(sibling-index())'))].join()"#),
        "true,get m11,set a,true,true,true,true,true,true,TypeError,SyntaxError");
}

#[test]
fn typed_om_reification_and_math_parsing() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const sum = CSSNumericValue.parse('calc(1px + calc(1px) + calc(1px * 2) + 1%)');
        [String(sum), sum.values.length,
         CSSNumericValue.parse('calc(2 * min(10px, 20%))').constructor.name,
         CSSStyleValue.parse('margin', 'inherit').constructor.name,
         CSSStyleValue.parse('vertical-align', 'middle').constructor.name,
         CSSStyleValue.parse('transform', 'perspective(none)')[0].length.value,
         new CSSPerspective(CSS.px(0)).toMatrix().m34,
         throws(() => CSSStyleValue.parse('--x', '')),
         document.createElement('div').computedStyleMap().get('width')].join('|')"#),
        "calc(4px + 1%)|2|CSSMathProduct|CSSKeywordValue|CSSStyleValue|none|-1|TypeError|");
    assert_eq!(eval(&mut p, r#"
        d.attributeStyleMap.append('filter', 'blur(1px)', 'grayscale(1)');
        d.attributeStyleMap.append('filter', 'invert(1)');
        d.style.filter"#), "blur(1px) grayscale(1) invert(1)");
}

#[test]
fn typed_om_interfaces_and_colors() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const get = (C, k) => Object.getOwnPropertyDescriptor(C.prototype, k);
        [get(CSSUnitValue, 'value').enumerable, get(CSSRGB, 'r').get.name,
         throws(() => get(CSSUnitValue, 'value').get.call({})), throws(() => CSSTranslate.prototype.x),
         CSSStyleValue.length, CSSTranslate.length, CSSRGB.length,
         String(new CSSLCH(0.2, 0.7, 8).c), throws(() => new CSSHWB(180, 0, 0)),
         new CSSColor('srgb', [0, 0.5, 1]).channels.length,
         new CSSMatrixComponent(new DOMMatrixReadOnly()).matrix instanceof DOMMatrix,
         throws(() => CSS.px(1).to())].join()"#),
        "true,get r,TypeError,TypeError,0,2,3,70%,TypeError,3,true,TypeError");
}

#[test]
fn performance_to_json_and_receiver_checks() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const json = performance.toJSON();
        [json.timeOrigin === performance.timeOrigin, typeof json.timing.navigationStart, typeof json.navigation.type,
         throws(() => performance.mark.call(null, 'a')), throws(() => performance.measure.call({}, 'a')),
         throws(() => performance.toJSON.call({})), performance.mark('a').name].join()"#),
        "true,number,number,TypeError,TypeError,TypeError,a");
}

#[test]
fn view_transition_types_active_transition_and_events() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        window.log = [];
        const before = document.activeViewTransition;
        window.t = document.startViewTransition({ types: ['a', 'a', 'b'] });
        const running = document.activeViewTransition === t;
        t.types.add('c');
        const e = new PageRevealEvent('pagereveal', { viewTransition: t });
        [before, running, t.types === t.types, t.types instanceof ViewTransitionTypeSet, [...t.types].join(''),
         e.viewTransition === t, e instanceof Event, new PageSwapEvent('pageswap').activation,
         throws(() => ViewTransition.prototype.types)].join()"#),
        ",true,true,true,abc,true,true,,TypeError");
    eval(&mut p, r#"
        Object.getOwnPropertyDescriptor(ViewTransition.prototype, 'ready').get.call({}).catch(e => log.push(e.name));
        addEventListener('unhandledrejection', e => { if (e.promise === t.ready) log.push('unhandled:' + e.reason.name); });
        t.skipTransition();
        log.push(String(document.activeViewTransition));"#);
    assert_eq!(settle(&mut p, "log.sort().join()"), "TypeError,null,unhandled:AbortError");
}

#[test]
fn shadow_root_options_and_get_html() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const d = document.getElementById('d');
        const root = d.attachShadow({ mode: 'open', serializable: true, clonable: true });
        root.innerHTML = '<slot></slot>';
        const closed = document.createElement('div'), hidden = closed.attachShadow({ mode: 'closed' });
        hidden.innerHTML = '<b></b>';
        const host = document.createElement('div');
        host.append(d, closed);
        [root.clonable, root.serializable, hidden.clonable,
         d.getHTML(),
         d.getHTML({ serializableShadowRoots: true }),
         closed.getHTML({ shadowRoots: [hidden] }),
         root.getHTML(),
         throws(() => d.getHTML({ shadowRoots: [d] }))].join('|')"#),
        "true|true|false||<template shadowrootmode=\"open\" shadowrootserializable=\"\" shadowrootclonable=\"\"><slot></slot></template>|<template shadowrootmode=\"closed\"><b></b></template>|<slot></slot>|TypeError");
}

#[test]
fn constructed_sheets_and_the_observable_adopted_array() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const d = document.getElementById('d');
        const sheet = new CSSStyleSheet({ media: 'screen, print' });
        sheet.replaceSync('#d { color: rgb(1, 2, 3) }');
        const list = document.adoptedStyleSheets;
        const color = () => getComputedStyle(d).color;
        const out = [sheet.media.length, throws(() => new CSSStyleSheet({ baseURL: 'https://a:b/' }))];
        list.push(sheet);
        out.push(list === document.adoptedStyleSheets, list.length, color());
        list.length = 0;
        out.push(document.adoptedStyleSheets.length, color());
        document.adoptedStyleSheets = [sheet];
        out.push(list.length, list[0] === sheet);
        list.splice(0, 1);
        out.push(list.length, throws(() => list.push({})), list.length);
        out.join('|')"#),
        "2|NotAllowedError|true|1|rgb(1, 2, 3)|0|rgb(0, 0, 0)|1|true|0|TypeError|0");
    assert_eq!(eval(&mut p, r#"
        let seen = 0;
        Object.defineProperty(Array.prototype, '1', { configurable: true, set() { seen++ } });
        document.adoptedStyleSheets = [sheet, new CSSStyleSheet()];
        delete Array.prototype['1'];
        [seen, document.adoptedStyleSheets.length].join()"#), "0,2");
}

#[test]
fn custom_element_registry_promises_and_definition_steps() {
    let mut p = page();
    eval(&mut p, THROWS);
    assert_eq!(eval(&mut p, r#"
        const first = customElements.whenDefined('x-a'), read = [];
        let inner;
        class A extends HTMLElement { static get disabledFeatures() { return ['shadow'] } }
        const spy = new Proxy(A.prototype, { get(t, k) { read.push(k); return t[k] } });
        // Reading B's prototype tries a second definition while B's is running.
        const B = new Proxy(function () {}, { get(t, k) {
            if (k === 'prototype') inner = throws(() => customElements.define('x-c', class extends HTMLElement {}));
            return t[k] } });
        const same = first === customElements.whenDefined('x-a');
        customElements.define('x-a', A);
        customElements.define('x-b', B);
        function C() {}
        C.prototype = spy;
        customElements.define('x-d', C);
        [same, inner, throws(() => document.createElement('x-a').attachShadow({ mode: 'open' })),
         read.join(), throws(() => customElements.getName({}))].join('|')"#),
        "true|NotSupportedError|NotSupportedError|connectedCallback,disconnectedCallback,connectedMoveCallback,adoptedCallback,attributeChangedCallback|TypeError");
}

#[test]
fn resize_observer_boxes_and_intersection_scroll_margin() {
    let mut p = page();
    eval(&mut p, THROWS);
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'width:100px;height:40px;padding:5px;border:2px solid;writing-mode:vertical-rl';
        window.seen = [];
        window.ro = new ResizeObserver(entries => { const e = entries[0];
            seen.push([e.contentBoxSize[0].inlineSize, e.borderBoxSize[0].inlineSize, e.devicePixelContentBoxSize[0].blockSize].join('/')) });
        ro.observe(d, { box: 'border-box' });"#);
    assert_eq!(settle(&mut p, "seen.join()"), "40/54/100");
    // A padding change moves the observed border box alone.
    eval(&mut p, "document.getElementById('d').style.padding = '10px';");
    assert_eq!(settle(&mut p, "seen.join()"), "40/54/100,40/64/100");
    assert_eq!(eval(&mut p, r#"
        const io = new IntersectionObserver(() => {}, { rootMargin: '', scrollMargin: '10px 5%' });
        [io.rootMargin, io.scrollMargin, throws(() => new IntersectionObserver(() => {}, { scrollMargin: '1em' })),
         throws(() => ro.observe(document.body, { box: 'margin-box' }))].join('|')"#),
        "0px 0px 0px 0px|10px 5% 10px 5%|SyntaxError|TypeError");
}
