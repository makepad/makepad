#![forbid(unsafe_code)]
//! Runtime tests of the CSSOM, Typed OM, URL request modifier, cascade and animation work:
//! each loads a small page and reads what script observes.

use crate::fetch_worker::ResourceFetchOverride;
use crate::page::css_urls::{tag_filter, tagged_key, untag};
use crate::session_ext::CorsSetting;
use crate::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_css::{parse_url_request, tokenize, UrlCrossOrigin};
use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, ReferrerPolicy, Url};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::Duration;

const BASE: &str = "https://example.test/";

/// The test's handle on the transport a page fetches through: it reads the requests sent.
struct Shared(Arc<MockTransport>);
impl NetTransport for Shared {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

/// A page on `BASE` whose transport serves `files` (`path`, content type, body), settled.
fn page(files: &[(&str, &str, &str)], html: &str) -> PageSession {
    page_on_wire(files, html).0
}

/// [`page`], with the transport whose recorded requests show what went on the wire.
fn page_on_wire(files: &[(&str, &str, &str)], html: &str) -> (PageSession, Arc<MockTransport>) {
    let base = Url::parse(BASE).unwrap();
    let mut transport = MockTransport::default();
    for &(path, kind, body) in files {
        let mut r = RawHttpResponse::new(200, body.as_bytes().to_vec());
        r.headers.push(("Content-Type".into(), kind.into()));
        transport.insert("GET", &Url::parse_with_base(path, &base).unwrap(), r);
    }
    let transport = Arc::new(transport);
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), Shared(transport.clone()));
    page.handle_command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    (page, transport)
}

/// The `name` header of each request for `path`, in the order sent.
fn sent(wire: &MockTransport, path: &str, name: &str) -> Vec<String> {
    wire.requests().iter().filter(|r| r.url.path() == path)
        .map(|r| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("-".into(), |(_, v)| v.to_string())).collect()
}

/// The value of `source`, which must not throw.
fn js(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let result = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    });
    match result {
        Some((true, value)) => value,
        other => panic!("script failed: {other:?}\n{source}"),
    }
}

#[test]
fn rule_declarations_follow_edits_during_argument_coercion() {
    let mut p = page(&[], "<style>@media all { .first { width: 1px } .last { width: 2px } }</style>");
    let out = js(&mut p, r#"
        const sheet = document.styleSheets[0], media = sheet.cssRules[0], rules = media.cssRules;
        const rule = rules[1], style = rule.style;
        style.setProperty('width', {toString() {
            sheet.insertRule('.before {}', 0);
            media.insertRule('.middle { width: 3px }', 1);
            style.height = '4px';
            return '5px';
        }});
        const held = sheet.cssRules[1] === media && rules[2] === rule && rule.style === style;
        style.left = {toString() { media.deleteRule(0); return '6px'; }};
        [held, rule.parentStyleSheet === sheet, rule.parentRule === media, rules[1] === rule,
            rules[0].style.width, style.width, style.height, style.left].join('|')"#);
    assert_eq!(out, "true|true|true|true|3px|5px|4px|6px");
}

#[test]
fn cssom_preserves_logical_subsets_and_physical_side_order() {
    let mut p = page(&[], "<!doctype html><div id=t></div>");
    let out = js(&mut p, r#"
        const s = t.style;
        s.cssText = 'margin-inline-start: 4px; margin-left: 7px; padding: 1px 2px 3px 4px';
        const first = [s.marginInlineStart, s.marginLeft, s.paddingLeft, s.length];
        for (let i = 0; i < s.length; i++) first.push(s.item(i));
        s.cssText = 'border-width: 1px 2px 3px 4px; border-style: solid none hidden solid';
        const computed = t.computedStyleMap(), used = getComputedStyle(t);
        for (const side of ['top', 'right', 'bottom', 'left']) {
            const key = 'border-' + side + '-width';
            first.push(s.getPropertyValue(key), String(computed.get(key)), used.getPropertyValue(key));
        }
        first.join('|')"#);
    assert_eq!(out, "4px|7px|4px|6|margin-inline-start|margin-left|padding-top|padding-right|padding-bottom|padding-left|\
        1px|1px|1px|2px|2px|0px|3px|3px|0px|4px|4px|4px");
}

#[test]
fn computed_items_share_the_indexed_declaration_order() {
    let mut p = page(&[], r#"<!doctype html><div style="--z: 0; --A: 1"><i id=t style="--b: 2; --z: 3"></i></div>"#);
    let out = js(&mut p, r#"
        const s = getComputedStyle(t), n = s.length, bad = getComputedStyle(t, '::unknown');
        const entries = [s[n-3], s.item(n-2), s[n-1], s.item(n) === '', s[n] === undefined,
            s.item(-1) === '', s.item(NaN) === '', bad.length, bad.item(0) === '', bad[0] === undefined];
        t.style.setProperty('--aa', '4');
        entries.push(s.length - n, s.item(n-2), getComputedStyle(t, ':BEFORE').length > 0);
        entries.join('|')"#);
    assert_eq!(out, "--A|--b|--z|true|true|true|true|0|true|true|1|--aa|true");
}

#[test]
fn typed_om_computed_style_map_unit_keyword_math_and_transform_values() {
    let mut p = page(&[], r#"<!doctype html><div id=t style="width: 100px; display: block; opacity: 0.5;
        transform: translate(10px, 20%) rotate(45deg); --x: a b"></div>"#);
    let out = js(&mut p, r#"
        const m = t.computedStyleMap(), w = m.get('width'), d = m.get('display'), o = m.get('opacity');
        const tr = m.get('transform'), sum = new CSSMathSum(CSS.px(10), CSS.percent(5));
        let threw = false; try { m.get('no-such-property'); } catch (e) { threw = e instanceof TypeError; }
        try { CSSStyleValue.parse('no-such-property', '1px'); threw = false; } catch (e) { threw &&= e instanceof TypeError; }
        [w instanceof CSSUnitValue, w.value, w.unit, d instanceof CSSKeywordValue, d.value, o.unit,
         tr instanceof CSSTransformValue, tr.length, tr.is2D, tr[0] instanceof CSSTranslate, tr[1] instanceof CSSRotate,
         String(tr), String(sum), sum.values.length, String(CSS.px(5)), CSS.number(2).unit,
         CSSStyleValue.parse('width', 'calc(10px + 5%)') instanceof CSSMathSum, m.get('--x') instanceof CSSUnparsedValue,
         threw, typeof CSSStyleValue, Object.keys(window).includes('CSSUnitValue')].join('|')"#);
    assert_eq!(out, "true|100|px|true|block|number|true|2|true|true|true|translate(10px, 20%) rotate(45deg)|\
        calc(10px + 5%)|2|5px|number|true|true|true|function|false",
        "unit, keyword and math values, a reified transform list, factories, and lazily defined interfaces");
}

#[test]
fn css_url_modifiers_enforce_cors_referrer_policy_and_sri_integrity() {
    let spec = parse_url_request(&tokenize(r#"url("a.png" cross-origin(use-credentials) referrer-policy(no-referrer) integrity("sha256-x"))"#))
        .expect("a URL with modifiers parses");
    let fetch = ResourceFetchOverride::from_spec(Some(&spec), None);
    assert_eq!(fetch.cors, Some(CorsSetting::UseCredentials), "cross-origin() sets the request's mode");
    assert_eq!(fetch.referrer_policy, Some(ReferrerPolicy::NoReferrer), "referrer-policy() overrides the document's");
    assert_eq!(fetch.integrity.as_deref(), Some("sha256-x"));
    assert!(fetch.cache_key() != ResourceFetchOverride::default().cache_key(), "a modified request never shares a plain one's entry");
    // A fragment stays last, so a filter or mask reference keeps its element id.
    let key = tagged_key("https://x.test/f.svg#blur", "cross-origin(anonymous)");
    let (url, mods) = untag(&key);
    assert_eq!(url, "https://x.test/f.svg#blur");
    assert_eq!(mods.and_then(|m| m.cross_origin), Some(UrlCrossOrigin::Anonymous));
    assert_eq!(tag_filter(r#"url("f.svg#a" cross-origin(anonymous)) blur(2px)"#).as_deref(),
        Some("url(\"f.svg\u{0}cross-origin%28anonymous%29#a\") blur(2px)"), "a modified filter reference is tagged, its parentheses escaped");
    assert_eq!(tag_filter(r##"url("#f" cross-origin(anonymous))"##).as_deref(), Some(r##"url("#f")"##));
    let key = tagged_key("https://x.test/f.svg#blur", r#"cross-origin(use-credentials) integrity("sha256-a#b")"#);
    assert!(!key.contains(['(', ')', '"']) && key.ends_with("#blur"), "the tag hides what ends a url() or starts its fragment: {key:?}");
    let (url, mods) = untag(&key);
    assert_eq!(url, "https://x.test/f.svg#blur");
    let mods = mods.expect("the escaped modifiers parse back");
    assert_eq!((mods.cross_origin, mods.integrity.as_deref()), (Some(UrlCrossOrigin::UseCredentials), Some("sha256-a#b")));
    assert_eq!(tag_filter(r#"url("f.svg#a") blur(2px)"#), None, "a plain one is left alone");
    let base = Url::parse(BASE).unwrap();
    let resolve = |key, css| crate::cssom_runtime::resolve_computed_urls(key, css, &base);
    assert_eq!(resolve("filter", r#"url("f.svg#a" cross-origin(anonymous)) blur(2px)"#),
        r#"url("https://example.test/f.svg#a" cross-origin(anonymous)) blur(2px)"#, "a computed URL is absolute, its modifiers kept");
    assert_eq!(resolve("content", r#"url('i.png') "url("x")""#), r#"url("https://example.test/i.png") "url("x")""#,
        "a string outside url() stays as written");
    assert_eq!(resolve("clip-path", r##"url("#c")"##), r##"url("#c")"##, "a fragment-only URL stays as written");
    assert_eq!(resolve("cursor", r#"url("") 1 2, auto"#), r#"url("") 1 2, auto"#, "an empty URL stays as written");
    // `@import` integrity: a mismatched digest drops the sheet, a matching one applies it.
    let mut p = page(&[("bad.css", "text/css", "#t{--imported: yes}"), ("good.css", "text/css", "#u{--imported: yes}")],
        r#"<!doctype html><style>@import url("bad.css" integrity("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="));
        @import url("good.css" integrity("sha256-mgMULhOjsUwtsOe8eoK3dKu04cLVe1afeZBri6SbBvo="));</style><i id=t></i><i id=u></i>"#);
    let out = js(&mut p, "[getComputedStyle(t).getPropertyValue('--imported'), getComputedStyle(u).getPropertyValue('--imported')].join('|')");
    assert_eq!(out, "|yes", "SRI rejects the mismatched @import before it is decoded and keeps the matching one");
    // One URL three ways: a mismatched digest, a matching CORS one and a plain `<link>`. Loads
    // of one URL go one at a time, each answered as its own request; the `<style>` reports the
    // failed import though another finished after it, and the `<link>` waits for its own.
    let (mut p, wire) = page_on_wire(&[("s.css", "text/css", "i{--s: yes}"),
        ("nest.css", "text/css", r#"@import url("leaf.css"); @import url("leaf2.css" referrer-policy(no-referrer));"#),
        ("leaf.css", "text/css", ""), ("leaf2.css", "text/css", "")],
        r#"<!doctype html><link rel=stylesheet media=print href="s.css" onload="window.link = 'load'" onerror="window.link = 'error'">
        <style onload="window.style = 'load'" onerror="window.style = 'error'">
        @import url("s.css" integrity("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")) scope((.bad));
        @import url("s.css" cross-origin(anonymous) integrity("sha256-Q7uTWcfaEY7FowexxDQrIRHVuckFxqRpqTEPyzxqcRg=")) scope((.good));
        @import url("nest.css");</style><b class=bad><i id=x></i></b><b class=good><i id=y></i></b>"#);
    let out = js(&mut p, "[x, y].map(e => getComputedStyle(e).getPropertyValue('--s') || '-').concat(window.style, window.link).join('|')");
    assert_eq!(out, "-|yes|error|load", "each @import of one URL keeps its own integrity verdict and events");
    let mut modes = sent(&wire, "/s.css", "Sec-Fetch-Mode");
    modes.sort();
    assert_eq!(modes, ["cors", "no-cors", "no-cors"], "cross-origin() alone makes its request a CORS one");
    assert_eq!(sent(&wire, "/leaf.css", "Referer"), ["https://example.test/nest.css"], "a plain nested @import's referrer is its sheet");
    assert_eq!(sent(&wire, "/leaf2.css", "Referer"), ["-"], "referrer-policy(no-referrer) sends none");
}

#[test]
fn get_computed_style_grid_explicit_range_and_margin_trim_used_zeros() {
    let mut p = page(&[], r#"<!doctype html><body style="margin:0">
        <div id=g style="display: grid; width: 200px; grid-template-columns: [start] 50px [end]; grid-auto-columns: 20px">
            <div style="grid-column: 3">x</div><div style="grid-column: -3">y</div></div>
        <div id=f style="display: flex; margin-trim: inline; width: 200px">
            <div id=a style="margin-left: 7px; width: 10px"></div><div id=b style="margin-right: auto; width: 10px"></div></div>"#);
    let read = "[getComputedStyle(g).gridTemplateColumns, getComputedStyle(a).marginLeft, getComputedStyle(b).marginRight].join('|')";
    let untrimmed = js(&mut p, read);
    assert!(untrimmed.starts_with("20px [start] 50px [end] 20px 20px|7px|"),
        "implicit tracks before and after the explicit one are listed, its line names around it only: {untrimmed}");
    // Layout records each trimmed side on the box; the used value of a trimmed margin, `auto` included, is 0px.
    let h = &mut p.host;
    for (id, left) in [("a", true), ("b", false)] {
        let node = h.page.dom.get_element_by_id(h.page.doc, id).unwrap();
        let idx = h.paint_tree.index_of(crate::tree_build::layout_id(node)).unwrap();
        h.paint_tree.nodes[idx].edit_rare(|r| {
            if left { r.trimmed_margins.left = 7.0 } else { r.trimmed_margins.right = 1.0 }
        });
    }
    assert_eq!(js(&mut p, read), "20px [start] 50px [end] 20px 20px|0px|0px", "trimmed margins read 0px, before the auto-margin rule");
}

#[test]
fn at_import_scope_explicit_and_implicit_roots() {
    let mut p = page(&[("a.css", "text/css", "span { --hit: yes }"), ("b.css", "text/css", ":scope > span { --amp: yes }")], r#"<!doctype html>
        <style>@import url("a.css") scope((.root)); @import url("a.css") scope((.root3) to (.limit));
        @import url("b.css") scope((.root));</style>
        <div class=root><span id=in1></span><p><span id=deep></span></p></div><span id=out1></span>
        <section><style>@import url("a.css") scope();</style><span id=in2></span></section><span id=out2></span>
        <div class=root3><span id=in3></span><div class=limit><span id=lim></span></div></div>"#);
    let read = |p: &mut PageSession, prop: &str| js(p, &format!(
        "[in1, out1, in2, out2, in3, lim, deep].map(e => getComputedStyle(e).getPropertyValue('{prop}') || '-').join('|')"));
    assert_eq!(read(&mut p, "--hit"), "yes|-|yes|-|yes|-|yes",
        "one URL imported with explicit, implicit and limited scopes applies inside each root, above its limit");
    // (A top-level `&` would mean the same, but the style engine's parser drops it outside `@scope`.)
    assert_eq!(read(&mut p, "--amp"), "yes|-|-|-|-|-|-", "`:scope` in an imported sheet is its scope root");
}

#[test]
fn keyframe_revert_falls_back_to_ua_origin_value() {
    let mut p = page(&[], r#"<!doctype html><style>
        @keyframes k { from { margin-top: 0px; } 50% { margin-top: revert; } to { margin-top: 0px; } }
        @keyframes all { from { margin-top: 0px; } 50% { all: revert; } to { margin-top: 0px; } }
        #h, #a { margin-top: 0px; animation: k linear 1000s -500s paused; } #a { animation-name: all; }</style>
        <h1 id=h></h1><h1 id=a></h1><h1 id=r></h1>"#);
    let out = js(&mut p, "[h, a, r].map(e => getComputedStyle(e).marginTop).join('|')");
    let parts: Vec<&str> = out.split('|').collect();
    assert_ne!(parts[2], "0px", "the UA sheet gives <h1> a top margin");
    assert_eq!(parts[0], parts[2], "revert in a keyframe takes the user-agent origin's value");
    assert_eq!(parts[1], parts[2], "`all: revert` in a keyframe takes it for every longhand");
}

#[test]
fn lang_attribute_mutation_triggers_restyle_and_content_language_fallback() {
    assert_eq!(crate::dom_adapter::single_language("  de-CH "), Some("de-CH".into()));
    assert_eq!(crate::dom_adapter::single_language("en, fr"), None, "a list names no single language");
    assert_eq!(crate::dom_adapter::single_language(""), None);
    let mut p = page(&[], r#"<!doctype html><meta http-equiv="content-language" content="fr">
        <style>:lang(fr) { --l: fr } :lang(de) { --l: de }</style><div id=d></div><div id=e lang=de></div>"#);
    let out = js(&mut p, r#"
        const l = el => getComputedStyle(el).getPropertyValue('--l'), seen = [l(d), l(e)];
        e.setAttribute('lang', 'fr'); seen.push(l(e));
        e.lang = 'de'; seen.push(l(e), e.lang);
        e.removeAttribute('lang'); seen.push(l(e));
        seen.join('|')"#);
    assert_eq!(out, "fr|de|fr|de|de|fr", "the pragma sets the document language; lang edits restyle at once");
    let mut p = page(&[], r#"<!doctype html><meta http-equiv="content-language" content="">
        <meta http-equiv="content-language" content="en, fr"><meta http-equiv="content-language" content="de">
        <style>:lang(de) { --l: de }</style><div id=d></div>"#);
    assert_eq!(js(&mut p, "getComputedStyle(d).getPropertyValue('--l')"), "de", "an empty or listed pragma sets nothing; a later one does");
}

#[test]
fn css_text_folds_canonical_shorthands() {
    let mut p = page(&[], "<!doctype html><div id=t></div>");
    let cases = [
        ("margin: 1px 2px", "margin: 1px 2px;"),
        ("margin: var(--p); margin-top: 10px", "margin-right: ; margin-bottom: ; margin-left: ; margin-top: 10px;"),
        ("background: var(--p); background: green", "background: green;"),
        ("grid: 30px 40px / 50px 60px; grid-auto-flow: column",
            "grid-template: 30px 40px / 50px 60px; grid-auto-rows: auto; grid-auto-columns: auto; grid-auto-flow: column;"),
        ("size: 100px 200px", "width: 100px; height: 200px;"),
        ("word-wrap: break-word; overflow-wrap: anywhere", "overflow-wrap: anywhere;"),
        ("-webkit-flex: inherit", "flex: inherit;"),
        ("color: red; --x: 1", "color: red; --x: 1;"),
        ("inline-size: min-content", "inline-size: min-content;"),
        ("inline-size: 10px; block-size: 20px; width: 30px", "inline-size: 10px; block-size: 20px; width: 30px;"),
    ];
    for (input, expected) in cases {
        let got = js(&mut p, &format!("t.style.cssText = {input:?}; t.style.cssText"));
        assert_eq!(got, expected, "cssText of `{input}`");
    }
}

#[test]
fn layer_cssom_order_reverse_invalidates_font_face_and_counter_style() {
    // `@counter-style` is not parsed by the style engine yet, so only `@font-face`,
    // `@keyframes` and `@property` layer order are checked here.
    let mut p = page(&[], r#"<!doctype html><style>
        @layer a, b;
        @layer a {
            @font-face { font-family: F; src: url(/fonts/Ahem.ttf); }
            @keyframes k { from, to { --k: a; } }
            @property --p { syntax: '<length>'; inherits: false; initial-value: 1px; }
        }
        @layer b {
            @font-face { font-family: F; src: url(/fonts/other.woff); }
            @keyframes k { from, to { --k: b; } }
            @property --p { syntax: '<length>'; inherits: false; initial-value: 2px; }
        }
        #t { font: 20px F; width: 10ch; animation: k 1s paused; }</style><div id=t></div>"#);
    let read = "[getComputedStyle(t).width, getComputedStyle(t).getPropertyValue('--k'), getComputedStyle(t).getPropertyValue('--p')].join('|')";
    let before = js(&mut p, read);
    let after = js(&mut p, &format!("document.styleSheets[0].insertRule('@layer b, a;', 0); {read}"));
    assert_eq!(before, "120px|b|2px", "layer b wins: its face is not Ahem (the fallback ch), its keyframes and @property apply");
    assert_eq!(after, "200px|a|1px", "reversing the layer order makes the Ahem face, keyframes and @property of a win");
}

#[test]
fn longhand_removal_splits_shorthands_and_svg_boxes_resolve_percentages() {
    let mut p = page(&[], "<!doctype html><div id=t></div><svg width=300 height=150>\
        <rect id=r x=10 y=10 width=100 height=40 style='transform-box: fill-box; transform-origin: 50% 50%'/>\
        <rect id=v width=10 height=10 style='transform-origin: 50% 50%'/></svg>");
    assert_eq!(js(&mut p, "t.style.overflow = 'auto hidden'; t.style.overflowX = ''; t.style.cssText"), "overflow-y: hidden;",
        "removing a longhand keeps the rest of its shorthand");
    assert_eq!(js(&mut p, "t.style.overflowY = ''; t.style.overflow + t.style.cssText"), "", "removing the last longhand empties it");
    assert_eq!(js(&mut p, "t.style.cssText = 'inline-size: 5px; width: 6px'; t.style.width = ''; t.style.cssText"), "inline-size: 5px;",
        "removing a physical longhand keeps its logical counterpart");
    assert_eq!(js(&mut p, "t.style.cssText = 'inline-size: 5px; width: 6px'; t.style.inlineSize = ''; t.style.cssText"), "width: 6px;",
        "removing a logical longhand keeps its physical counterpart");
    assert_eq!(js(&mut p, "t.style.cssText = 'margin-top: 1px; margin-right: 1px; margin-bottom: 1px; margin-left: 1px'; t.style.cssText"),
        "margin: 1px;", "a complete set of longhands folds into its shorthand");
    let edits = [
        ("margin: var(--m)", "t.style.marginTop = ''", "", "a removal leaves no longhand waiting on the var()"),
        ("margin-inline: 1px 2px", "t.style.marginInlineStart = ''", "margin-inline-end: 2px;", "a logical longhand leaves its shorthand"),
        ("margin-block: 3px; margin-top: 4px", "t.style.marginBlock = ''", "margin-top: 4px;", "a logical shorthand keeps physical sides"),
        ("margin: 1px !important", "t.style.marginTop = '5px'", "margin-right: 1px !important; margin-bottom: 1px !important; \
            margin-left: 1px !important; margin-top: 5px;", "a normal set replaces an important longhand in place"),
        ("margin-top: 1px; margin-right: 1px; margin-inline-start: 9px; margin-bottom: 1px; margin-left: 1px", "",
            "margin-top: 1px; margin-right: 1px; margin-inline-start: 9px; margin-bottom: 1px; margin-left: 1px;",
            "sides never fold past a logical declaration of their group"),
    ];
    for (css, edit, expected, why) in edits {
        assert_eq!(js(&mut p, &format!("t.style.cssText = {css:?}; {edit}; t.style.cssText")), expected, "{why}: `{css}` then `{edit}`");
    }
    assert_eq!(js(&mut p, "t.style.cssText = 'font-stretch: 50%; animation-timeline: auto'; t.style.fontStretch + '|' + t.style['animation-timeline']"),
        "50%|auto", "declared-only properties read their declared text");
    assert_eq!(js(&mut p, "getComputedStyle(r).transformOrigin"), "50px 20px", "fill-box is the geometry's bounds");
    assert_eq!(js(&mut p, "getComputedStyle(v).transformOrigin"), "150px 75px", "view-box is the nearest SVG viewport");
    use crate::anim_extra::mix_fit_tolerance as mix;
    assert_eq!(mix("10px", "50px", -1.0).as_deref(), Some("0px"), "fit-tolerance clamps at zero");
    assert_eq!(mix("10px", "50%", 0.5).as_deref(), Some("calc(25% + 5px)"), "mixed units mix as calc()");
    assert_eq!(mix("calc(20% + 10px)", "calc(60% + 50px)", 0.25).as_deref(), Some("calc(30% + 20px)"), "calc() endpoints");
    assert_eq!(mix("normal", "50px", 0.5), None, "keywords flip discretely");
}

/// `c`, a canvas, and `x`, its 2D context; `px(i)` names pixel `i` of the top row.
const CANVAS: &str = "const c = document.createElement('canvas'); c.width = 3; c.height = 1;
    const x = c.getContext('2d'), px = i => Array.from(x.getImageData(i, 0, 1, 1).data).join(',');";

#[test]
fn canvas_composite_operations_and_blend_modes() {
    let mut p = page(&[], "<!doctype html>");
    // Red under pixels 0 and 2, blue over pixels 0 and 1.
    let out = js(&mut p, &format!("{CANVAS}
        const names = {{'255,0,0,255': 'r', '0,0,255,255': 'b', '255,0,255,255': 'm', '0,0,0,0': '-'}};
        ['source-over','source-in','source-out','source-atop','destination-over','destination-in','destination-out',
         'destination-atop','lighter','copy','xor'].map(op => {{
            x.reset(); x.fillStyle = 'red'; x.fillRect(0, 0, 1, 1); x.fillRect(2, 0, 1, 1);
            x.globalCompositeOperation = op; x.fillStyle = 'blue'; x.fillRect(0, 0, 2, 1);
            return [0, 1, 2].map(i => names[px(i)] || px(i)).join('');
        }}).join(' ')"));
    assert_eq!(out, "bbr b-- -b- b-r rbr r-- --r rb- mbr bb- -br", "the eleven Porter-Duff operators");
    let out = js(&mut p, "const blend = (op, alpha = 1) => {
            x.reset(); x.fillStyle = 'rgb(200,100,50)'; x.fillRect(0, 0, 1, 1);
            x.globalCompositeOperation = op; x.globalAlpha = alpha; x.fillStyle = 'rgb(100,200,150)'; x.fillRect(0, 0, 1, 1);
            return px(0);
        };
        [blend('multiply'), blend('screen'), blend('difference'), blend('difference', 0), blend('source-in', 0)].join(' ')");
    assert_eq!(out, "78,78,29,255 222,222,171,255 100,100,100,255 200,100,50,255 0,0,0,0");
    let out = js(&mut p, "const all = ['overlay','darken','lighten','color-dodge','color-burn','hard-light','soft-light',
            'exclusion','hue','saturation','color','luminosity'];
        x.reset(); const kept = all.every(op => { x.globalCompositeOperation = op; return x.globalCompositeOperation === op; });
        x.globalCompositeOperation = 'glow';
        // `copy` empties only what the clip lets through.
        x.reset(); x.fillStyle = 'red'; x.fillRect(0, 0, 3, 1); x.beginPath(); x.rect(0, 0, 2, 1); x.clip();
        x.globalCompositeOperation = 'copy'; x.fillStyle = 'blue'; x.fillRect(0, 0, 1, 1);
        const clipped = [px(0), px(1), px(2)].join(' ');
        x.globalCompositeOperation = 'xor'; x.globalCompositeOperation = 'nope';
        [kept, x.globalCompositeOperation, clipped].join('|')");
    assert_eq!(out, "true|xor|0,0,255,255 0,0,0,0 255,0,0,255", "names round-trip, unknown ones are ignored");
}

#[test]
fn canvas_to_blob_and_convert_to_blob() {
    let mut p = page(&[], "<!doctype html><canvas id=t width=2 height=2></canvas>");
    js(&mut p, "window.out = []; const x = t.getContext('2d'); x.fillRect(0, 0, 1, 1);
        const read = async (name, b) => {
            if (!b) return out.push(name + ':null');
            const u = new Uint8Array(await b.arrayBuffer());
            out.push(name + ':' + [b instanceof Blob, b.type, b.size === u.length, u[0], u[1], u[2], u[3]].join(','));
        };
        let called = false;
        t.toBlob(b => { called = true; read('png', b); });
        out.push('sync:' + called);
        t.toBlob(b => read('jpeg', b), 'IMAGE/JPEG', 0.5);
        t.toBlob(b => read('fallback', b), 'image/x-unknown');
        const empty = document.createElement('canvas'); empty.width = 0;
        empty.toBlob(b => read('empty', b));
        new OffscreenCanvas(2, 2).convertToBlob().then(b => read('offscreen', b));
        new OffscreenCanvas(0, 0).convertToBlob().catch(e => out.push('zero:' + e.name));
        try { t.toBlob(); } catch (e) { out.push('callback:' + e.name); }");
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    let mut out: Vec<String> = js(&mut p, "out.join(';')").split(';').map(String::from).collect();
    out.sort();
    assert_eq!(out, ["callback:TypeError", "empty:null", "fallback:true,image/png,true,137,80,78,71",
        "jpeg:true,image/jpeg,true,255,216,255,224", "offscreen:true,image/png,true,137,80,78,71",
        "png:true,image/png,true,137,80,78,71", "sync:false", "zero:IndexSizeError"]);
    for surface in p.host.canvases.values_mut() { surface.origin_clean = false; }
    let out = js(&mut p, "try { t.toBlob(() => {}); 'ran' } catch (e) { e.name }");
    assert_eq!(out, "SecurityError", "a tainted canvas is not exported");
}

#[test]
fn canvas_text_metrics_follow_alignment_and_baseline() {
    let mut p = page(&[], "<!doctype html>");
    let out = js(&mut p, &format!("{CANVAS}
        const keys = ['width','actualBoundingBoxLeft','actualBoundingBoxRight','actualBoundingBoxAscent','actualBoundingBoxDescent',
            'fontBoundingBoxAscent','fontBoundingBoxDescent','emHeightAscent','emHeightDescent','alphabeticBaseline',
            'hangingBaseline','ideographicBaseline'];
        const m = x.measureText('Ag'), w = m.width, round = v => Math.round(v * 100) / 100;
        const box = t => [t.fontBoundingBoxAscent, t.fontBoundingBoxDescent, t.alphabeticBaseline, t.hangingBaseline,
            t.ideographicBaseline].map(round).join(',');
        const out = [m instanceof TextMetrics, keys.every(k => Number.isFinite(m[k])), box(m)];
        x.textBaseline = 'top'; const topMetrics = x.measureText('Ag');
        out.push(box(topMetrics), round(m.actualBoundingBoxAscent - topMetrics.actualBoundingBoxAscent));
        x.textAlign = 'right'; const r = x.measureText('Ag');
        out.push(round(r.actualBoundingBoxLeft - m.actualBoundingBoxLeft - w), round(r.actualBoundingBoxRight - m.actualBoundingBoxRight + w));
        x.textAlign = 'start'; x.direction = 'rtl';
        out.push(x.measureText('Ag').actualBoundingBoxLeft === r.actualBoundingBoxLeft);
        x.letterSpacing = '2px'; x.letterSpacing = '5%'; x.wordSpacing = '1em';
        out.push(x.letterSpacing, round(x.measureText('A g').width - w));
        out.join('|')"));
    // A space advances 3/8 em, the word and letter spacing apply to it too.
    assert_eq!(out, "true|true|8,2,0,7,-2|0,10,-8,-1,-10|8|0|0|true|2px|19.75");
}

#[test]
fn canvas_image_data_color_space_reset_attributes_and_point_in_path() {
    let mut p = page(&[], "<!doctype html>");
    let thrown = "const thrown = f => { try { f(); return 'ran'; } catch (e) { return e.name; } };";
    let out = js(&mut p, &format!("{CANVAS} {thrown}
        const p3 = {{colorSpace: 'display-p3'}}, data = new Uint8ClampedArray(8);
        x.fillStyle = 'red'; x.fillRect(0, 0, 1, 1);
        const wide = x.getImageData(0, 0, 1, 1, p3);
        x.putImageData(wide, 1, 0);
        const back = x.getImageData(1, 0, 1, 1).data;
        [new ImageData(1, 1).colorSpace, new ImageData(1, 1, p3).colorSpace, new ImageData(data, 1, undefined, p3).height,
         x.createImageData(1, 1, p3).colorSpace, x.createImageData(wide).colorSpace,
         thrown(() => new ImageData(1, 1, {{colorSpace: 'rec2020'}})), thrown(() => ImageData(1, 1)),
         wide.colorSpace, Array.from(wide.data).join(','), back[0] >= 253 && back[1] <= 2 && back[2] <= 2].join('|')"));
    assert_eq!(out, "srgb|display-p3|2|display-p3|display-p3|TypeError|TypeError|display-p3|234,51,35,255|true");
    let out = js(&mut p, "x.save(); x.translate(1, 0); x.fillStyle = 'blue'; x.globalAlpha = 0.5; x.filter = 'blur(2px)';
        x.filter = 'sparkle'; x.imageSmoothingQuality = 'high'; x.imageSmoothingQuality = 'best';
        const set = [x.filter, x.imageSmoothingQuality];
        x.rect(0, 0, 3, 1); x.reset(); x.restore();
        [set, px(0), x.fillStyle, x.globalAlpha, x.filter, x.imageSmoothingQuality, x.direction, x.letterSpacing,
         x.getTransform().e, x.isPointInPath(1, 0.5)].join('|')");
    assert_eq!(out, "blur(2px),high|0,0,0,0|#000000|1|none|low|inherit|0px|0|false");
    let out = js(&mut p, "const o = document.createElement('canvas').getContext('2d',
            {alpha: false, colorSpace: 'display-p3', willReadFrequently: true});
        o.clearRect(0, 0, 9, 9);
        [JSON.stringify(x.getContextAttributes()), Array.from(o.getImageData(0, 0, 1, 1).data),
         o.createImageData(1, 1).colorSpace, JSON.stringify(o.getContextAttributes())].join('|')");
    assert_eq!(out, "{\"alpha\":true,\"colorSpace\":\"srgb\",\"colorType\":\"unorm8\",\"toneMapping\":{\"mode\":\"standard\"},\"desynchronized\":false,\"willReadFrequently\":false}|\
        0,0,0,255|display-p3|\
        {\"alpha\":false,\"colorSpace\":\"display-p3\",\"colorType\":\"unorm8\",\"toneMapping\":{\"mode\":\"standard\"},\"desynchronized\":false,\"willReadFrequently\":true}", "the settings of the call that made the context hold");
    let out = js(&mut p, "x.beginPath(); x.rect(0, 0, 10, 10); x.rect(2, 2, 4, 4);
        const q = new Path2D(); q.rect(20, 20, 5, 5);
        const inside = [x.isPointInPath(3, 3), x.isPointInPath(3, 3, 'evenodd'), x.isPointInPath(8, 8, 'evenodd'),
            x.isPointInPath(11, 3), x.isPointInPath(10, 3), x.isPointInPath(q, 22, 22), x.isPointInPath(22, 22),
            x.isPointInPath(NaN, 3), thrown(() => x.isPointInPath(3, 3, 'odd'))];
        x.translate(100, 0); x.beginPath(); x.rect(0, 0, 1, 1);
        [...inside, x.isPointInPath(100.5, 0.5), x.isPointInPath(0.5, 0.5)].join()");
    assert_eq!(out, "true,false,true,false,true,true,false,false,TypeError,true,false");
}
