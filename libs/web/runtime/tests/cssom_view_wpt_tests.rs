//! CSSOM and CSSOM View behaviour the WPT `cssom` / `cssom-view` suites exercise.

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

/// `name(f)`: the name of the exception `f` throws.
const NAME: &str = "const name = f => { try { f(); return 'no throw'; } catch (e) { return e.name; } };\n";

#[test]
fn rendered_text_combines_block_breaks_and_keeps_explicit_breaks() {
    let html = "<div id=d> a <div></div><p> b </p><p>c </p>\
        <div style='white-space:pre-line'> d \n  e<br> f<br></div></div>";
    assert_eq!(eval_on(html, "[d.innerText, d.outerText === d.innerText].join('|')"),
        "a\n\nb\n\nc\n\nd\ne\nf\n|true");
}

#[test]
fn rendered_text_observes_atomic_boxes_visible_descendants_and_table_cells() {
    let html = "<div id=d>A <img> B<span style='visibility:hidden'>C<span style='visibility:visible'>D</span></span>\
        <table><tr><td>one<td><td>three<tr><td>four</table></div>";
    assert_eq!(eval_on(html, "d.outerText"), "A  BD\none\t\tthree\nfour");
}

#[test]
fn rendered_text_tracks_the_first_line_after_a_width_change() {
    let html = "<style>#d::first-line, #e::first-letter { text-transform: uppercase }</style>\
        <div id=d>red blue</div><div id=e>green</div>";
    let source = "const wide = d.innerText; d.style.width = '1px';
        [wide, d.outerText, e.innerText].join('|')";
    assert_eq!(eval_on(html, source), "RED BLUE|RED blue|Green");
}

#[test]
fn rendered_text_cascades_into_options_but_leaves_unrendered_text_alone() {
    let html = "<select id=s><option style='text-transform:uppercase'>red</option><option>blue</option></select>\
        <div hidden><span id=d>  plain  text  </span></div>";
    let source = format!("{NAME}const read = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'outerText').get;
        [s.innerText, d.outerText, name(() => read.call(document))].join('|')");
    assert_eq!(eval_on(html, &source), "RED\nblue|  plain  text  |TypeError");
}

#[test]
fn outer_text_joins_only_the_two_replacement_edges() {
    let source = "const s = document.createElement('span'); d.append('a', 'b', s, 'd', 'e');
        s.outerText = 'c'; [...d.childNodes].map(n => n.data).join('|')";
    assert_eq!(eval_on("<div id=d></div>", source), "a|bcd|e");
}

#[test]
fn css_namespace_checks_its_arguments() {
    let source = format!("{NAME}[String(CSS), name(() => CSS.supports()), name(() => CSS.escape()),
        CSS.supports(' color', 'red'), CSS.supports('color', 'red')].join('|')");
    assert_eq!(eval_on("", &source), "[object CSS]|TypeError|TypeError|false|true");
}

#[test]
fn namespace_page_and_container_rules_are_exposed_and_serialized() {
    let html = r#"<style id=s>@namespace svg url(http://a); @namespace "http://b"; @nonsense x;
        @page :LEFT {} @container box (width > 1px) {} @media ALL and (COLOR) {} @media not all {}
        @namespace late url(http://c);</style>"#;
    let source = "const r = s.sheet.cssRules; const [ns, plain, page, container, media, never] = r;
        [r.length, ns.type, ns.prefix, ns.namespaceURI, ns.cssText, plain.prefix, plain.cssText,
         page.type, page.cssText, page.selectorText, container.containerName, container.containerQuery,
         media.cssText.split('\\n')[0], never.conditionText].join('|')";
    assert_eq!(eval_on(html, source), "6|10|svg|http://a|@namespace svg url(\"http://a\");||@namespace url(\"http://b\");|\
        6|@page :left { }|:left|box|(width > 1px)|@media (color) {|not all");
}

#[test]
fn page_selectors_can_be_set() {
    let source = "const p = s.sheet.cssRules[0]; const out = [];
        for (const v of ['named:First', 'a b', ':middle']) { p.selectorText = v; out.push(p.selectorText); }
        out.concat(p.cssText).join('|')";
    assert_eq!(eval_on("<style id=s>@page {}</style>", source), "named:first|named:first|named:first|@page named:first { }");
}

#[test]
fn insert_and_delete_rule_keep_namespaces_before_style_rules() {
    let source = format!("{NAME}const sheet = s.sheet, group = sheet.cssRules[1];
        [name(() => sheet.insertRule('a {{}}')), name(() => sheet.insertRule('a {{}} junk', 2)),
         name(() => group.insertRule('???', 9)), name(() => group.insertRule('@import \"x\";', 0)),
         name(() => sheet.insertRule('@namespace q url(u);', 0)), name(() => sheet.deleteRule(0)),
         sheet.cssRules.length].join('|')");
    assert_eq!(eval_on("<style id=s>@namespace url(n); @media all { b {} }</style>", &source),
        "HierarchyRequestError|SyntaxError|IndexSizeError|HierarchyRequestError|InvalidStateError|InvalidStateError|2");
}

#[test]
fn selector_text_is_canonical() {
    let html = r#"<style id=s>*|div>a~ b , :not( .c ) [ |lang = en ]:before{} [data-x]:nth-child( 2n + 1 ){} *.d{}</style>"#;
    let source = "[...s.sheet.cssRules].map(r => r.selectorText).join(' ; ')";
    assert_eq!(eval_on(html, source),
        "div > a ~ b, :not(.c) [lang=\"en\"]::before ; [data-x]:nth-child(2n+1) ; .d");
}

#[test]
fn keyframes_rules_index_their_keyframes_and_reject_trailing_text() {
    let html = r#"<style id=s>@keyframes "bar" { from {} } @keyframes "none" {}</style>"#;
    let source = "const [k, none] = s.sheet.cssRules; const first = k[0].keyText;
        k.appendRule('to {} junk'); k.appendRule('to {}');
        const after = [k.length, k[1].keyText, k[2] === undefined]; k.deleteRule('from');
        [first, ...after, k.length, k[0].keyText, k.cssText.split(' ')[1], none.cssText.split(' ')[1]].join('|')";
    assert_eq!(eval_on(html, source), "0%|2|100%|true|1|100%|bar|\"none\"");
}

#[test]
fn style_declarations_iterate_have_a_parent_rule_and_one_object_per_rule() {
    let html = r#"<style id=s>p { color: red; width: 1px }</style><div id=d style="left: 0"></div>"#;
    let source = "const rule = s.sheet.cssRules[0];
        [[...rule.style], rule.style === rule.style, rule.style.parentRule === rule, d.style.parentRule === null,
         getComputedStyle(d).parentRule === null, document.styleSheets.item(0) === s.sheet, document.styleSheets.item(1) === null].join('|')";
    assert_eq!(eval_on(html, source), "color,width|true|true|true|true|true|true");
}

#[test]
fn declarations_serialize_canonically() {
    let source = "const text = css => { d.style.cssText = css; return d.style.cssText; };
        [text('margin: 2px 2px 2px 2px'), text('color: #202FF2'), text('font: 10px/1 Ahem'),
         (text('margin-top: revert; margin-right: revert; margin-bottom: 1px; margin-left: 1px'), d.style.margin === '')]
         .join('|')";
    assert_eq!(eval_on("<div id=d></div>", source),
        "margin: 2px;|color: rgb(32, 47, 242);|font: 10px / 1 Ahem;|true");
}

#[test]
fn resolved_declarations_list_logical_longhands_and_skip_unrendered_elements() {
    let html = r#"<div id=host><span id=out></span></div><div id=ratio style="aspect-ratio: 2; width: 10px"></div>"#;
    let source = "host.attachShadow({mode: 'open'}); const names = [...getComputedStyle(document.body)];
        const sorted = names.every((n, i) => !i || (names[i-1][0] === '-') < (n[0] === '-')
            || (names[i-1][0] === '-') === (n[0] === '-') && names[i-1] < n);
        const gone = getComputedStyle(document.createElement('div'));
        [sorted, names.includes('block-size'), getComputedStyle(ratio).blockSize !== '',
         gone.length, gone.color, getComputedStyle(out).length, getComputedStyle(ratio).minWidth].join('|')";
    assert_eq!(eval_on(html, source), "true|true|true|0||0|auto");
}

#[test]
fn offset_parent_and_image_position() {
    let html = r#"<style>body { margin: 0 } #t { transform: translateX(1px) }</style>
        <div id=t><div><div id=f style="position: fixed"></div></div></div><div id=g style="position: fixed"></div>
        <img id=i style="position: absolute; left: 10px; top: 12px"><svg id=v style="border: 5px solid"></svg>"#;
    let source = "[f.offsetParent === t, g.offsetParent === null, document.body.offsetTop, i.x, i.y, v.clientTop,
        v.offsetParent === undefined].join('|')";
    assert_eq!(eval_on(html, source), "true|true|0|10|12|5|true");
}

#[test]
fn quirks_scrolling_element_is_null_when_the_body_scrolls_itself() {
    let source = "const before = document.scrollingElement === document.body;
        document.body.style.overflow = 'scroll'; const body = document.scrollingElement === document.body;
        document.documentElement.style.overflow = 'hidden'; [before, body, document.scrollingElement === null].join('|')";
    assert_eq!(eval_on("<body></body>", source), "true|true|true");
}

#[test]
fn scroll_into_view_honours_scroll_margin_and_padding() {
    let html = r#"<style>body { margin: 0 } #s { width: 100px; height: 100px; overflow: hidden; scroll-padding-top: 10px }
        #t { margin: 200px; width: 10px; height: 10px; scroll-margin: 4px 0 0 16px }</style>
        <div id=s><div style="width: 500px; height: 500px; display: flow-root"><div id=t></div></div></div>"#;
    let source = "t.scrollIntoView({block: 'start', inline: 'start'}); [s.scrollLeft, s.scrollTop].join('|')";
    assert_eq!(eval_on(html, source), "184|186");
}

#[test]
fn range_rects_are_dom_rects_and_document_without_a_view_hits_nothing() {
    let source = "const r = document.createRange(); r.selectNodeContents(p);
        const doc = document.implementation.createHTMLDocument('x');
        [String(r.getBoundingClientRect()), String(r.getClientRects()[0]), doc.elementFromPoint(1, 1) === null,
         doc.elementsFromPoint(1, 1).length].join('|')";
    assert_eq!(eval_on("<p id=p>text</p>", source), "[object DOMRect]|[object DOMRect]|true|0");
}

#[test]
fn elements_from_point_skips_table_rows() {
    let html = r#"<style>body { margin: 0 } td { width: 40px; height: 40px; padding: 0 } table { border-spacing: 0 }</style>
        <table id=t><tr><td id=c></td></tr></table>"#;
    let source = "document.elementsFromPoint(5, 5).map(e => e.localName).join()";
    assert_eq!(eval_on(html, source), "td,table,body,html");
}

#[test]
fn page_rule_styles_and_the_all_shorthand_round_trip() {
    let html = r#"<style id=s>@page { margin: 1px }</style>
        <div id=gone style="display: none; aspect-ratio: 2"></div>"#;
    let source = "const p = s.sheet.cssRules[0]; p.style.marginLeft = '9px';
        const d = document.createElement('div').style; let text = 'all: inherit; ';
        for (const name of getComputedStyle(document.body)) text += name + ': inherit; ';
        d.cssText = text;
        [p.style.marginLeft, s.sheet.cssRules[0].style.marginLeft, d.cssText, getComputedStyle(gone).minWidth].join('|')";
    assert_eq!(eval_on(html, source), "9px|9px|all: inherit; direction: inherit; unicode-bidi: inherit;|0px");
}

#[test]
fn scroll_into_view_leaves_a_stuck_target_in_the_scroll_padding() {
    let html = r#"<style>body { margin: 0 } #s { height: 100px; overflow: auto; scroll-padding-top: 40px }
        #h { position: sticky; top: 0; height: 10px }</style>
        <div id=s><div id=h><div id=t style="height: 10px"></div></div><div style="height: 900px"></div></div>"#;
    let source = "s.scrollTop = 200; t.scrollIntoView(); String(s.scrollTop)";
    assert_eq!(eval_on(html, source), "200");
}

#[test]
fn import_rules_expose_their_sheet() {
    let source = "const sheet = s.sheet; const [a, b] = sheet.cssRules; const child = a.styleSheet;
        const out = [a.href, b.supportsText, b.styleSheet, child.ownerNode, child.parentStyleSheet === sheet,
            child.ownerRule === a, child.media === a.media, a.styleSheet === child];
        sheet.deleteRule(0); out.concat(child.parentStyleSheet).join('|')";
    let html = "<style id=s>@import 'data:text/css,' screen; @import 'x.css' supports(not (display: flex));</style>";
    assert_eq!(eval_on(html, source), "data:text/css,|not (display: flex)|||true|true|true|true|");
}

#[test]
fn style_sheet_sets_and_disabled_flags_choose_what_applies() {
    let html = "<style title=a>#t { width: 10px }</style><style title=b id=b>#t { width: 20px }</style>
        <style id=c></style><div id=t></div>";
    let source = "const w = () => getComputedStyle(t).width; const out = [w(), b.disabled, b.sheet.disabled];
        b.disabled = false; out.push(w(), b.disabled);
        const detached = document.createElement('style'); detached.disabled = true; out.push(detached.disabled);
        c.disabled = true; out.push(c.sheet.disabled); out.join('|')";
    assert_eq!(eval_on(html, source), "10px|true|true|20px|false|false|true");
}

#[test]
fn declaration_blocks_index_their_longhands_and_record_only_changes() {
    let source = "const style = t.style; style.cssText = 'color: red; nonsense';
        const seen = new MutationObserver(() => {}); seen.observe(t, { attributes: true });
        style.color = 'red'; style.removeProperty('width'); style.cssText; style.color = undefined;
        [t.getAttribute('style'), seen.takeRecords().length, '0' in style, '1' in style, Object.keys(style).includes('0')].join('|')";
    assert_eq!(eval_on("<div id=t></div>", source), "color: red;|0|true|false|true");
}

#[test]
fn fullscreen_and_modal_states_end_when_the_element_is_removed() {
    let html = "<dialog id=d></dialog><div id=f></div>";
    let source = "const d = document.getElementById('d'), f = document.getElementById('f');
        const m = e => [e.matches(':modal'), e.matches(':fullscreen')].join();
        d.showModal(); f.requestFullscreen(); const out = [m(d), m(f)];
        d.remove(); f.remove(); document.body.append(d, f); out.concat(m(d), m(f), document.fullscreenElement).join('|')";
    assert_eq!(eval_on(html, source), "true,false|true,true|false,false|false,false|");
}

#[test]
fn fullscreen_is_scoped_to_the_document_and_retargeted_across_shadow_roots() {
    let source = r#"
        'use strict';
        const host = document.querySelector('div'), root = host.attachShadow({mode:'open'});
        const child = document.createElement('span'), other = new Document(), seen = [];
        root.append(child);
        child.onfullscreenchange = () => seen.push('child');
        document.onfullscreenchange = () => seen.push('doc');
        child.dispatchEvent(new Event('fullscreenchange', {bubbles:true, composed:true}));
        child.requestFullscreen();
        document.fullscreen = false;
        document.fullscreenElement = null;
        seen.push(document.fullscreen, document.fullscreenElement === host, root.fullscreenElement === child,
            other.fullscreen, other.fullscreenElement === null);
        host.remove();
        seen.push(document.fullscreen);
        seen.join()
    "#;
    assert_eq!(eval_on("<div></div>", source), "child,doc,true,true,true,false,true,false");
}
