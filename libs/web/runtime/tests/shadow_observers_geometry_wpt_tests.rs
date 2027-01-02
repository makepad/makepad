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
fn line_breaks_between_blocks_have_client_and_intersection_rectangles() {
    let mut p = page();
    eval(&mut p, r#"
        d.style.lineHeight = '20px';
        d.innerHTML = '<div style="height:25px"></div><br><div style="height:15px"></div><br><div></div>';
        const breaks = d.querySelectorAll('br');
        let seen;
        new IntersectionObserver(([entry]) => seen = entry).observe(breaks[1]);
    "#);
    assert_eq!(settle(&mut p, r#"
        const a = breaks[0].getBoundingClientRect(), b = breaks[1].getBoundingClientRect();
        [a.top - d.getBoundingClientRect().top, a.width, a.height > 0, b.top - a.bottom,
         seen.isIntersecting, b.top === seen.boundingClientRect.top].join()
    "#), "25,0,true,15,true,true");
}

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

#[test]
fn intersection_state_changes_even_below_the_first_threshold() {
    let mut p = page();
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'position:fixed;left:-120px;top:10px;width:100px;height:20px';
        const records = [];
        new IntersectionObserver(([e]) => records.push(e.isIntersecting), {threshold:0.5}).observe(d);
    "#);
    assert_eq!(settle(&mut p, "records.join()"), "false");
    eval(&mut p, "d.style.left = '-90px'");
    assert_eq!(settle(&mut p, "records.join()"), "false,true");
    eval(&mut p, "d.style.left = '-80px'");
    assert_eq!(settle(&mut p, "records.join()"), "false,true");
}

#[test]
fn intersection_visibility_tracks_paint_order_and_defers_changed_targets() {
    let mut p = page();
    eval(&mut p, THROWS);
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'position:relative;width:40px;height:40px;background:green';
        const cover = document.body.appendChild(document.createElement('div'));
        cover.style.cssText = 'position:absolute;top:10px;left:40px;width:10px;height:10px;background:blue;opacity:0';
        const records = [];
        const io = new IntersectionObserver(([e]) => records.push(e), {trackVisibility:true, delay:100});
        io.observe(d);
    "#);
    assert_eq!(eval(&mut p, r#"
        cover.style.opacity = '1';
        [io.delay, io.trackVisibility, records.length, records[0].isVisible].join()
    "#), "100,true,1,true");
    p.advance_time(Duration::from_millis(110), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, r#"
        cover.style.zIndex = '-1';
        [records.length, records[1].isIntersecting, records[1].isVisible, records[1].time - records[0].time >= 100].join()
    "#), "2,true,false,true");
    p.advance_time(Duration::from_millis(110), false, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, r#"
        const init = {boundingClientRect:{x:1.25}, intersectionRatio:0, intersectionRect:{}, isIntersecting:false,
                      isVisible:true, rootBounds:null, target:d, time:2.5};
        const snapshot = new IntersectionObserverEntry(init);
        init.boundingClientRect.x = 4;
        [records.length, records[2].isVisible, snapshot.boundingClientRect.x, snapshot.time,
         snapshot.rootBounds === null, snapshot.target === d, snapshot.isVisible,
         throws(() => new IntersectionObserverEntry({...init, time:Infinity}))].join()
    "#), "3,true,1.25,2.5,true,true,true,TypeError");
}

#[test]
fn intersection_margins_and_clip_path_are_applied_in_the_container() {
    let mut p = page();
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'width:100px;height:100px;overflow:hidden;clip-path:inset(10px)';
        const child = d.appendChild(document.createElement('div'));
        child.style.cssText = 'margin-top:100px;width:50px;height:50px';
        const records = [];
        const io = new IntersectionObserver(([e]) => records.push(e), {scrollMargin:'15pt', rootMargin:'1in'});
        io.observe(child);
    "#);
    assert_eq!(settle(&mut p, r#"
        [io.rootMargin, io.scrollMargin, records[0].intersectionRect.height, records[0].isVisible].join()
    "#), "96px 96px 96px 96px,20px 20px 20px 20px,10,false");
}

#[test]
fn intersection_maps_a_clipped_frame_back_to_the_targets_viewport() {
    let mut p = page();
    eval(&mut p, r#"
        const frame = document.createElement('iframe');
        frame.style.cssText = 'position:absolute;left:750px;top:10px;width:100px;height:100px;border:0;transform-origin:0 0';
        frame.srcdoc = '<!doctype html><body style="margin:0"><div style="width:100px;height:40px"></div>';
        document.body.appendChild(frame);
    "#);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    eval(&mut p, r#"
        const widths = [], explicit = [];
        const child = frame.contentDocument.querySelector('div');
        new IntersectionObserver(([e]) => widths.push(
            [e.rootBounds.width, e.boundingClientRect.width, e.intersectionRect.width].join('/')
        ), {threshold:[0,0.5]}).observe(child);
        const io = new IntersectionObserver(entries => {
            for (const e of entries) explicit.push([e.isIntersecting, e.boundingClientRect.width, e.rootBounds.width].join('/'));
        }, {root:document});
        io.observe(child);
        io.observe(document.implementation.createHTMLDocument().body);
    "#);
    assert_eq!(settle(&mut p, "widths.join()"), "800/100/50");
    assert_eq!(eval(&mut p, "explicit.join()"), "false/0/0,false/0/0");
    eval(&mut p, "frame.style.transform = 'scale(2)'");
    assert_eq!(settle(&mut p, "widths.join()"), "800/100/50,800/100/25");
    eval(&mut p, "frame.style.transform = 'rotateX(90deg)'");
    assert_eq!(settle(&mut p, "widths.join()"), "800/100/50,800/100/25,800/100/0");
}

#[test]
fn observers_keep_svg_clips_and_filtered_ink_separate_from_layout_boxes() {
    let mut p = page();
    eval(&mut p, r##"
        const d = document.getElementById('d');
        d.style.cssText = 'position:absolute;left:8px;top:8px;width:40px;height:40px;background:green';
        document.body.insertAdjacentHTML('beforeend', `<svg width="100" height="100"
            style="position:absolute;top:80px;left:80px;overflow:visible">
            <clipPath id="cp"><rect width="8" height="10"/></clipPath>
            <g><g clip-path="url(#cp)"><rect id="paint" width="20" height="10"/></g></g></svg>`);
        const shape = document.getElementById('paint'), widths = [], seen = [];
        new IntersectionObserver(([e]) => widths.push(e.boundingClientRect.width, e.intersectionRect.width)).observe(shape);
        new IntersectionObserver(([e]) => seen.push(e.isVisible), {trackVisibility:true, delay:100}).observe(d);
    "##);
    assert_eq!(settle(&mut p, "widths.join() + '|' + seen.join()"), "20,8|true");
    eval(&mut p, "shape.parentNode.parentNode.style.filter = 'drop-shadow(-70px -70px blue)'");
    p.advance_time(Duration::from_millis(110), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "seen.join()"), "true,false");
}

#[test]
fn resize_tracks_changes_beyond_the_first_column() {
    let mut p = page();
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'width:200px;height:100px;columns:2;column-fill:auto;column-gap:0';
        const child = d.appendChild(document.createElement('div'));
        child.style.cssText = 'width:50px;height:150px';
        const sizes = [];
        new ResizeObserver(([e]) => sizes.push(e.contentBoxSize.map(s => s.blockSize).join('/'))).observe(child);
    "#);
    assert_eq!(settle(&mut p, "sizes.join()"), "100/50");
    eval(&mut p, "child.style.height = '170px'");
    assert_eq!(settle(&mut p, "sizes.join()"), "100/50,100/70");
}

#[test]
fn resize_snapshots_have_readonly_geometry_and_logical_dimensions() {
    let mut p = page();
    eval(&mut p, THROWS);
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.style.cssText = 'width:40px;height:20px;padding:3px;zoom:2';
        const records = [];
        const ro = new ResizeObserver(([entry]) => records.push(entry));
        ro.observe(d);
    "#);
    assert_eq!(settle(&mut p, r#"
        const first = records[0], size = first.contentBoxSize[0], rect = first.contentRect;
        [first instanceof ResizeObserverEntry, size instanceof ResizeObserverSize,
         Object.isFrozen(first.contentBoxSize), rect instanceof DOMRectReadOnly, rect instanceof DOMRect,
         rect.x, rect.width, size.inlineSize, first.borderBoxSize[0].blockSize,
         first.devicePixelContentBoxSize[0].inlineSize,
         throws(() => Object.getOwnPropertyDescriptor(ResizeObserverEntry.prototype, 'target').get.call({})),
         throws(() => ro.observe(d, 1))].join()
    "#), "true,true,true,true,false,3,40,40,26,80,TypeError,TypeError");
    eval(&mut p, "d.style.writingMode = 'vertical-rl'");
    assert_eq!(settle(&mut p, "records.map(e => e.contentBoxSize[0].inlineSize).join()"), "40,20");
}

#[test]
fn observer_svg_user_units_and_transformed_client_bounds() {
    let mut p = page();
    eval(&mut p, THROWS);
    eval(&mut p, r#"
        const d = document.getElementById('d');
        d.innerHTML = '<svg width="200" height="100" viewBox="0 0 100 50"><rect x="2" y="3" width="10" height="15"/></svg>';
        const shape = d.querySelector("rect"), sizes = [], intersections = [];
        const ro = new ResizeObserver(([e]) => sizes.push([e.contentRect.width, e.contentRect.height].join("/")));
        const io = new IntersectionObserver(([e]) => intersections.push([
            e.isIntersecting, e.boundingClientRect.width, e.rootBounds instanceof DOMRectReadOnly,
            e.boundingClientRect.left === shape.getBoundingClientRect().left
        ].join()), {threshold: [1, 0]});
        ro.observe(shape);
        io.observe(shape);
    "#);
    assert_eq!(settle(&mut p, "sizes.join() + '|' + intersections.join()"), "10/15|true,20,true,true");
    assert_eq!(eval(&mut p, r#"
        shape.setAttribute("width", "20");
        [Object.isFrozen(io.thresholds), io.thresholds.join("/"),
         throws(() => new IntersectionObserver(() => {}, {threshold: ["not a number"]}))].join()
    "#), "true,0/1,TypeError");
    assert_eq!(settle(&mut p, "sizes.join()"), "10/15,20/15");
    eval(&mut p, r#"
        const pixels = [];
        new ResizeObserver(([e]) => pixels.push(e.devicePixelContentBoxSize[0].inlineSize))
             .observe(shape, {box:'device-pixel-content-box'});
    "#);
    assert_eq!(settle(&mut p, "pixels.join()"), "20");
    eval(&mut p, "d.style.zoom = '2'");
    assert_eq!(settle(&mut p, "pixels.join()"), "20,40");
}
