//! CSSOM and CSSOM View behaviour the WPT `cssom` / `cssom-view` suites exercise: media
//! query lists, constructed style sheets, window scrolling arguments and element geometry.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

/// Loads `html` into a fresh page and returns what `source` evaluates to.
fn eval_on(html: &str, source: &str) -> String {
    let mut page = PageSession::with_transport(Size::new(300., 200.), Default::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: "about:blank".into(), html: html.into() }, &mut FixedTextMeasurer);
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some(if ok { value } else { format!("threw {value}") }),
        _ => None,
    }).expect("a result")
}

#[test]
fn media_query_lists_are_event_targets() {
    let source = "const m = matchMedia('all'); const calls = [];
        const object = { handleEvent(e) { calls.push('object', this === object) } };
        m.addListener(e => calls.push('legacy'));
        m.onchange = () => calls.push('onchange');
        m.addEventListener('change', object);
        m.addListener(object);
        m.addEventListener('change', () => calls.push('capture'), true);
        m.addEventListener('change', () => calls.push('once'), { once: true });
        m.dispatchEvent(new Event('change'));
        m.removeListener(object);
        m.onchange = null;
        m.dispatchEvent(new Event('change'));
        m.addEventListener('custom', e => e.preventDefault());
        calls.push(m.dispatchEvent(new Event('custom', { cancelable: true })), m instanceof EventTarget);
        calls.join()";
    assert_eq!(eval_on("", source),
        "capture,legacy,onchange,object,true,once,capture,legacy,false,true");
}

#[test]
fn media_query_list_events_can_be_constructed() {
    let source = "const a = new MediaQueryListEvent('test'), b = new MediaQueryListEvent('change',
            { media: 'screen', matches: true, bubbles: true });
        [a.type, a.media === '', a.matches, a.bubbles, b.media, b.matches, b.bubbles, b instanceof Event,
         b instanceof MediaQueryListEvent, matchMedia('::').media,
         matchMedia('(max-width: 1px), all and (min-width: 200px)').media].join('|')";
    assert_eq!(eval_on("", source),
        "test|true|false|false|screen|true|true|true|true|not all|(max-width: 1px), (min-width: 200px)");
}

#[test]
fn frame_media_queries_see_the_frame_viewport() {
    let html = r#"<iframe id=f width=200 height=100 style="border:none"></iframe><iframe id=g style="display:none"></iframe>"#;
    let source = "const q = (w, m) => w.matchMedia(m).matches;
        [q(f.contentWindow, '(width: 200px)'), q(f.contentWindow, '(max-height: 100px)'), q(window, '(width: 300px)'),
         q(g.contentWindow, '(min-width: 1px)'), q(g.contentWindow, '(min-width: 0)')].join()";
    assert_eq!(eval_on(html, source), "true,true,true,false,true");
}

#[test]
fn window_move_and_resize_requests_are_accepted() {
    let source = "resizeTo(-1, -1); resizeBy(1, 1); moveTo(0, 0); moveBy(1, 1);
        try { resizeTo(1) } catch (e) { e.name }";
    assert_eq!(eval_on("", source), "TypeError");
}

#[test]
fn constructed_sheets_keep_specified_colors_and_detach_replaced_rules() {
    let source = "const s = new CSSStyleSheet(); s.replaceSync('@media all { p { color: red } }');
        const old = s.cssRules[0], nested = old.cssRules[0];
        const before = [nested.cssText, old.parentStyleSheet === s, nested.parentStyleSheet === s];
        s.replaceSync('div { color: blue }');
        before.concat(old.parentStyleSheet, nested.parentStyleSheet, s.cssRules[0] !== old,
            s.cssRules[0].parentStyleSheet === s, s.cssRules[0].cssText).join('|')";
    assert_eq!(eval_on("", source), "p { color: red; }|true|true|||true|true|div { color: blue; }");
}

#[test]
fn font_feature_values_are_writable() {
    let html = "<style id=s>@font-feature-values a { @annotation { x: 6; y: 2 } @styleset { di: 1 2 } }</style>";
    let source = "const r = () => s.sheet.cssRules[0]; r().fontFamily = 'b'; r().styleset.set('di', 43);
        r().annotation.delete('x'); const out = [r().fontFamily, r().styleset.get('di'), r().annotation.size];
        r().annotation.clear(); out.concat(r().annotation.size, r().styleset.size).join('|')";
    assert_eq!(eval_on(html, source), "b|43|1|0|1");
}

#[test]
fn sticky_percentage_insets_resolve_against_the_scrollport_content_box() {
    let html = "<div style='overflow:hidden;width:200px;height:100px;padding:1px 2px'>
        <div id=t style='position:sticky;top:10%;left:25%'></div></div>";
    assert_eq!(eval_on(html, "const c = getComputedStyle(t); c.top + ' ' + c.left"), "10px 50px");
}

#[test]
fn carets_are_found_from_points() {
    let html = "<style>body{margin:0}div{display:inline-block;font:10px monospace}input{display:block}</style>
        <div id=d>abcd</div><input id=i>";
    let source = "const r = d.getBoundingClientRect(), w = r.width / 4;
        const p = document.caretPositionFromPoint(r.left + 2 * w, r.top + r.height / 2);
        const range = document.caretRangeFromPoint(r.left + 2 * w, r.top + r.height / 2);
        const b = i.getBoundingClientRect(), c = document.caretPositionFromPoint(b.left + 5, b.top + 5);
        [p instanceof CaretPosition, p.offsetNode === d.firstChild, p.offset, range.startOffset, range.collapsed,
         p.getClientRect().width, c.offsetNode === i, c.offset, document.caretPositionFromPoint(-1, 0),
         document.implementation.createHTMLDocument('').caretRangeFromPoint(0, 0)].join('|')";
    assert_eq!(eval_on(html, source), "true|true|2|2|true|0|true|0||");
}

#[test]
fn font_face_rules_have_descriptor_blocks() {
    let html = "<style id=s>@font-face { src: url(http://a/f.ttf); unicode-range: U+0-7F }</style>";
    let source = "const d = s.sheet.cssRules[0].style;
        [String(d), d.src, 'unicode-range' in d, d.unicodeRange !== '', d instanceof CSSStyleDeclaration].join('|')";
    assert_eq!(eval_on(html, source), "[object CSSFontFaceDescriptors]|url(\"http://a/f.ttf\")|true|true|true");
}

#[test]
fn scrolling_elements_and_scroll_parents() {
    let html = "<div id=o style='overflow:scroll;height:100px'><div id=h></div></div>
        <iframe id=f style='width:100px;height:100px'></iframe>";
    let source = "const root = h.attachShadow({mode:'closed'});
        root.innerHTML = \"<div style='overflow:scroll;height:50px'><slot></slot></div>\";
        h.innerHTML = '<p id=p>x</p>';
        const d = f.contentDocument; d.body.innerHTML = \"<div style='height:1000px'></div>\";
        d.documentElement.scrollTo(0, 40);
        const root_scrolls = d.documentElement.scrollTop;
        d.scrollingElement.scrollTo(0, 40); d.scrollingElement.scrollBy(0, 2);
        [document.getElementById('p').scrollParent() === o, d.compatMode, root_scrolls,
         d.scrollingElement === d.body, d.body.scrollTop].join()";
    // The initial document of a frame is in quirks mode, where the body scrolls the viewport.
    assert_eq!(eval_on(html, source), "true,BackCompat,0,true,42");
}

#[test]
fn offsets_in_an_inline_offset_parent_start_at_its_first_fragment() {
    let html = "<div style='position:relative;font:20px monospace'>XX <span id=s style='position:relative;border:10px solid;padding:5px'>XX<i id=e style='display:inline-block;width:5px;height:5px'></i></span></div>";
    let source = "const a = s.getClientRects()[0], b = e.getClientRects()[0];
        [e.offsetParent === s, e.offsetLeft - Math.round(b.left - a.left), e.offsetTop - Math.round(b.top - a.top)].join()";
    assert_eq!(eval_on(html, source), "true,0,0");
}

#[test]
fn computed_styles_are_empty_outside_a_rendered_flat_tree() {
    let html = "<div id=host><div id=child></div></div><iframe id=f style='display:none'></iframe>";
    let source = "host.attachShadow({mode:'open'}); const inner = f.contentDocument.documentElement;
        [getComputedStyle(child).color === '', getComputedStyle(inner).color === '', getComputedStyle(host).color].join('|')";
    assert_eq!(eval_on(html, source), "true|true|rgb(0, 0, 0)");
}
