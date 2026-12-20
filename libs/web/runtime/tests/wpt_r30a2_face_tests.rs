#![forbid(unsafe_code)]
//! CSSOM rules that script writes, the CSS Masking and SVG transform interfaces, and geometry receivers.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn page_with(body: &str) -> PageSession {
    let mut mock = MockTransport::default();
    let mut res = RawHttpResponse::new(200, body.as_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse(HOME).unwrap(), res);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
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
    value.expect("eval result")
}

#[test]
fn counter_style_rules_take_valid_names_and_descriptors() {
    let mut page = page_with("<style>@counter-style foo { system: fixed; symbols: A B C; }</style>");
    let result = eval(&mut page, r#"(() => {
        const rule = document.styleSheets[0].cssRules[0];
        for (const name of ['123', 'none', '', 'a {} b']) rule.name = name;
        const out = [rule.name];
        rule.name = 'bar';
        rule.system = 'cyclic';
        rule.system = 'fixed 3';
        rule.symbols = '1 *';
        rule.symbols = 'X Y';
        rule.pad = '3';
        rule.pad = '3 "0"';
        rule.fallback = 'none';
        rule.additiveSymbols = '';
        rule.prefix = '(';
        rule.suffix = '")"; range: 1 2';
        out.push(rule.system, rule.pad, rule.prefix, rule.cssText);
        return out.join('|');
    })()"#);
    assert_eq!(result, "foo|fixed 3|3 \"0\"||@counter-style bar { system: fixed 3; symbols: X Y; pad: 3 \"0\"; }");
}

#[test]
fn function_rules_expose_their_body_and_signature() {
    let mut page = page_with("<style>@function --f(--x <length>: 10px, --y, --z type(<length> | auto)) returns type(<color> | none) {
        --a: 1px; color: red; result: 2px !important; --a: 2px; .x { top: 0 } @supports (width: 1px) { result: 3px; } result: 4px; result: 5px; }
        @function --g() { } @function --h() { --q: 1; }</style>");
    let result = eval(&mut page, r#"(() => {
        const [f, g, h] = document.styleSheets[0].cssRules;
        const [first, supports, last] = f.cssRules;
        const out = [f instanceof CSSFunctionRule, f instanceof CSSGroupingRule, f.name, f.returnType, g.returnType,
            JSON.stringify(f.getParameters()), f.cssRules.length, first instanceof CSSFunctionDeclarations, first.cssText,
            supports instanceof CSSSupportsRule, supports.cssRules[0].style.result, last.style.result, g.cssText, h.cssText];
        const style = h.cssRules[0].style;
        style.cssText = '--q: 1px; color: red; result: 3px; --r: 2px;';
        out.push(style instanceof CSSFunctionDescriptors, [...style].join(), style.item(1), style[0], String(style.color), style.cssText);
        style.result = '6px';
        style.setProperty('--q', '7px', 'important');
        style.setProperty('color', 'red');
        style.removeProperty('--r');
        out.push(h.cssText);
        supports.cssRules[0].style.result = '8px';
        out.push(f.cssRules[1].cssRules[0].cssText, f.insertRule('@media print { result: 9px }', 0), f.cssRules[0].cssRules[0].style.result);
        return out.join('|');
    })()"#);
    assert_eq!(result, [
        "true|true|--f|<color> | none|*",
        r#"[{"name":"--x","type":"<length>","defaultValue":"10px"},{"name":"--y","type":"*"},{"name":"--z","type":"<length> | auto"}]"#,
        "3|true|--a: 2px;|true|3px|5px|@function --g() { }|@function --h() { --q: 1; }",
        "true|--q,result,--r|result|--q|undefined|--q: 1px; result: 3px; --r: 2px;",
        "@function --h() { --q: 1px; result: 6px; }|result: 8px;|0|9px",
    ].join("|"));
}

#[test]
fn style_attributes_cover_animation_ranges_and_logical_borders() {
    let mut page = page_with("<div id=t style='border: 3px solid red; animation: 1s a'></div>");
    let result = eval(&mut page, r#"(() => {
        const s = t.style, c = getComputedStyle(t);
        const out = [s.animationRangeStart, s['animation-range-end'], s.animationTimeline];
        s.animationRange = 'entry 10% exit';
        s.borderInlineStartWidth = '5px';
        const keys = Object.keys(Object.getPrototypeOf(c));
        out.push(s.animationRangeStart, s.animationRangeEnd, c.borderInlineStartWidth, c.borderRightWidth,
            ['borderBlockEndColor', 'border-block-end-color'].every(k => keys.includes(k)));
        s.cssText = 'font-stretch: 50%; animation-timeline: scroll(); animation-range-end: bogus';
        out.push(s.fontStretch, s.cssText);
        return out.join('|');
    })()"#);
    assert_eq!(result, "normal|normal|auto|entry 10%|exit|5px|3px|true|50%|font-stretch: 50%; animation-timeline: scroll();");
}

#[test]
fn clip_path_and_mask_elements_reflect_their_attributes() {
    let mut page = page_with("<svg><clipPath id=c transform='translate(2) scale(3)'/><mask id=m maskUnits=userSpaceOnUse x=4 /></svg>");
    let result = eval(&mut page, r#"[c instanceof SVGClipPathElement, c.clipPathUnits.baseVal, c.transform.baseVal.length,
        c.transform === c.transform, String(m), m.maskUnits.baseVal, m.maskContentUnits.baseVal, m.x.baseVal.value,
        SVGUnitTypes.SVG_UNIT_TYPE_OBJECTBOUNDINGBOX, c instanceof SVGGraphicsElement].join('|')"#);
    assert_eq!(result, "true|1|2|true|[object SVGMaskElement]|1|1|4|2|false");
}

#[test]
fn transform_lists_keep_items_in_step_with_the_attribute() {
    let mut page = page_with("<svg id=root><rect id=r transform='translate(1), rotate(90 5 5) scale(2)'/><g id=g /></svg>");
    let result = eval(&mut page, r#"(() => {
        const list = r.transform.baseVal, held = list.getItem(0), last = list[2];
        const text = () => r.getAttribute('transform');
        const out = [list.length, held.type, held.matrix.e, list[1].angle, held === list[0], 3 in list, Object.keys(list).join()];
        r.setAttribute('transform', 'translate(7 8) skewX(45)');
        out.push(held.matrix.f, held === list[0], last.type === SVGTransform.SVG_TRANSFORM_SCALE, list.length);
        held.setScale(2, 3);
        out.push(text());
        held.matrix.e = 9;
        out.push(text(), held.type, held.matrix === held.matrix);
        const fresh = root.createSVGTransform();
        fresh.setRotate(30, 1, 2);
        out.push(list.appendItem(fresh) === fresh, g.transform.baseVal.initialize(fresh) === fresh, text());
        list[1] = list[2];
        out.push(list.removeItem(0) === held, text(), list.length);
        list.consolidate();
        out.push(list.length, list[0].type, g.transform.baseVal.consolidate().matrix.a === list[0].matrix.a);
        list.clear();
        out.push(JSON.stringify(text()), list.consolidate());
        for (const f of [() => list.getItem(0), () => r.transform.animVal.clear(), () => list.appendItem({})]) {
            try { f(); out.push('no'); } catch (e) { out.push(e.name); }
        }
        r.setAttribute('transform', 'translate(1) bogus(2)');
        out.push(list.length);
        return out.join('|');
    })()"#);
    assert_eq!(result, [
        "3|2|1|90|true|false|0,1,2",
        "8|true|true|2",
        "scale(2 3) skewX(45)",
        "matrix(2 0 0 3 9 0) skewX(45)|1|true",
        "true|false|matrix(2 0 0 3 9 0) skewX(45) rotate(30 1 2)",
        "true|rotate(30 1 2) rotate(30 1 2)|2",
        "1|1|false",
        "\"\"|",
        "IndexSizeError|NoModificationAllowedError|TypeError",
        "0",
    ].join("|"));
}

#[test]
fn geometry_operations_check_their_receiver() {
    let mut page = page_with("<iframe id=f></iframe>");
    let result = eval(&mut page, r#"(() => {
        const type = f => { try { f(); return false; } catch (e) { return e instanceof TypeError; } };
        const calls = [[DOMPointReadOnly, 'toJSON'], [DOMPointReadOnly, 'matrixTransform'], [DOMRectReadOnly, 'toJSON'], [DOMQuad, 'toJSON'],
            [DOMMatrixReadOnly, 'toJSON'], [DOMMatrixReadOnly, 'toFloat32Array'], [DOMMatrix, 'setMatrixValue']];
        const other = f.contentWindow, json = other.DOMRectReadOnly.prototype.toJSON.call(new DOMRectReadOnly(1));
        return [calls.every(([c, k]) => type(() => c.prototype[k].call({}, '')) && type(() => c.prototype[k].call(null, ''))),
            type(() => new DOMMatrix().setMatrixValue()), new DOMMatrix().setMatrixValue('scale(2)').a,
            new DOMPoint(1, 2).toJSON().y, new DOMQuad().toJSON().p1.w,
            json.x, Object.getPrototypeOf(json) === other.Object.prototype,
            other.DOMQuad.prototype.toJSON.call(new DOMQuad()).p1 instanceof DOMPoint].join('|');
    })()"#);
    assert_eq!(result, "true|true|2|2|1|1|true|true");
}

#[test]
fn layer_statement_names_are_frozen() {
    let mut page = page_with("<style>@layer a, b.c;</style>");
    let result = eval(&mut page, "(l => [l.join(), Object.isFrozen(l)].join('|'))(document.styleSheets[0].cssRules[0].nameList)");
    assert_eq!(result, "a,b.c|true");
}

#[test]
fn rules_set_by_script_see_the_namespaces_of_their_sheet() {
    let mut page = page_with("<style>@namespace 'http://www.w3.org/1999/xhtml'; @namespace svg 'http://www.w3.org/2000/svg';
        svg|a { top: 0 } @media all { b { top: 0; i { left: 0 } } }</style><style>a { top: 0 }</style>");
    let result = eval(&mut page, r#"(() => {
        const [sheet, plain] = document.styleSheets, style = sheet.cssRules[2], media = sheet.cssRules[3], nested = media.cssRules[0];
        const out = [];
        for (const text of ['svg|*.x ', '*|*.y', ' *.z ', 'bad|p', 'a {} b', 'a } b']) {
            style.selectorText = text;
            out.push(style.selectorText);
        }
        nested.selectorText = 'svg|g';
        nested.cssRules[0].selectorText = 'svg|rect';
        nested.insertRule('svg|use { right: 0 }', 1);
        nested.insertRule('bottom: 0', 2);
        media.insertRule('svg|text { top: 1px }', 0);
        sheet.insertRule('svg|path { top: 2px }', 4);
        plain.cssRules[0].selectorText = 'svg|a';
        out.push(nested.selectorText, [...nested.cssRules].map(r => r.cssText).join(' '), media.cssRules[0].cssText,
            sheet.cssRules[4].cssText, plain.cssRules[0].selectorText);
        for (const text of ['} svg|a {}', 'bad|a {}', 'svg|a {} svg|b {}']) {
            try { media.insertRule(text, 0); out.push('inserted'); } catch (e) { out.push(e.name); }
        }
        return out.join('|');
    })()"#);
    assert_eq!(result, "svg|*.x|*|*.y|.z|.z|.z|.z|svg|g|& svg|rect { left: 0px; } & svg|use { right: 0px; } bottom: 0px;|\
        svg|text { top: 1px; }|svg|path { top: 2px; }|a|SyntaxError|SyntaxError|SyntaxError");
}

#[test]
fn import_rules_serialize_their_media_queries() {
    let mut page = page_with("<style>@import 'data:text/css,' layer() screen, PRINT; @import 'data:text/css,' layer(a b) supports((top: 0)) screen;
        @import 'data:text/css,' layer(a) supports((top: 0)) SCREEN and (MIN-WIDTH:1px); @import 'data:text/css,' screen and (a: layer(b));</style>");
    let result = eval(&mut page, "[...document.styleSheets[0].cssRules].map(r => [r.cssText, r.layerName, r.media.mediaText].join()).join('|')");
    assert_eq!(result, [
        r#"@import url("data:text/css,") not all, print;,,not all, print"#,
        r#"@import url("data:text/css,") not all;,,not all"#,
        r#"@import url("data:text/css,") layer(a) supports((top: 0)) screen and (min-width: 1px);,a,screen and (min-width: 1px)"#,
        r#"@import url("data:text/css,") screen and (a: layer(b));,,screen and (a: layer(b))"#,
    ].join("|"));
}

#[test]
fn constructed_sheets_stay_with_the_document_that_made_them() {
    let mut page = page_with("<div id=h></div><template id=t></template><iframe id=f></iframe>");
    let result = eval(&mut page, r#"(() => {
        const frame = f.contentWindow, host = h, root = host.attachShadow({ mode: 'open' });
        const mine = new CSSStyleSheet(), theirs = new frame.CSSStyleSheet();
        const out = [];
        const adopt = (tree, sheet) => {
            try { tree.adoptedStyleSheets = [sheet]; out.push('ok'); }
            catch (e) { out.push(e.name, e instanceof DOMException || e instanceof frame.DOMException); }
        };
        adopt(document, theirs); adopt(frame.document, mine); adopt(frame.document, theirs); adopt(root, theirs); adopt(root, mine);
        const list = root.adoptedStyleSheets;
        t.content.append(host);
        out.push(root.adoptedStyleSheets.length);
        document.body.append(host);
        out.push(root.adoptedStyleSheets.length);
        frame.document.adoptNode(host);
        out.push(root.adoptedStyleSheets.length, root.adoptedStyleSheets === list);
        adopt(root, theirs);
        const d = frame.document, inner = d.createElement('div');
        inner.attachShadow({ mode: 'open' }).adoptedStyleSheets = [theirs];
        d.body.append(inner, 'text', d.createElement('p'));
        out.push(inner.shadowRoot.adoptedStyleSheets.length);
        return out.join();
    })()"#);
    assert_eq!(result, "NotAllowedError,true,NotAllowedError,true,ok,NotAllowedError,true,ok,1,1,0,true,ok,1");
}

#[test]
fn adopted_sheet_lists_define_items_as_plain_data() {
    let mut page = page_with("");
    let result = eval(&mut page, r#"(() => {
        const list = document.adoptedStyleSheets, sheet = new CSSStyleSheet();
        const define = (key, d) => Reflect.defineProperty(list, key, d);
        const out = [define(0, { get() {} }), define(0, { value: sheet, configurable: false }), list.length];
        out.push(define(0, { value: sheet }), list[0] === sheet, document.adoptedStyleSheets.length);
        out.push(define('length', { value: 0 }), document.adoptedStyleSheets.length, define('note', { value: 1 }), list.note);
        try { define(0, { value: {} }); } catch (e) { out.push(e.name); }
        return out.join();
    })()"#);
    assert_eq!(result, "false,false,0,true,true,1,true,0,true,1,TypeError");
}

#[test]
fn computed_styles_list_registered_and_inherited_custom_properties() {
    let mut page = page_with("<style>@property --a { syntax: '<length>'; inherits: false; initial-value: 1px }
        @property --b { syntax: '*'; inherits: false } #p { --c: 1; --b: 2 } #q { --d: 3 }</style><div id=p><i id=q></i></div>");
    let result = eval(&mut page, "[q, p].map(e => Array.from(getComputedStyle(e)).filter(n => n.startsWith('--')).join()).join('|')");
    assert_eq!(result, "--a,--c,--d|--a,--b,--c");
}

#[test]
fn declaration_blocks_fold_into_the_widest_shorthand() {
    let mut page = page_with("<div id=t></div>");
    for (written, expected) in [
        ("border-top: 1px; border-right: 1px; border-bottom: 1px; border-left: 1px; border-image: none", "border: 1px;"),
        ("border-top: 1px; border-right: 2px; border-bottom: 3px; border-left: 4px",
            "border-width: 1px 2px 3px 4px; border-style: none; border-color: currentcolor;"),
        ("border: 1px; border-top: 1px !important",
            "border-right: 1px; border-bottom: 1px; border-left: 1px; border-image: none; border-top: 1px !important;"),
        ("border: solid #fff 1px; border-radius: 2px", "border: 1px solid rgb(255, 255, 255); border-radius: 2px;"),
        ("border: none", "border: none;"), ("border-left: 0", "border-left: 0px;"), ("border: inherit", "border: inherit;"),
        ("border: var(--x)", "border: var(--x);"), ("border-top: 1px solid red", "border-top: 1px solid red;"),
        ("grid-row: 1 / 2; grid-column: 3 / 4", "grid-area: 1 / 3 / 2 / 4;"), ("grid-row: 1 / 2", "grid-row: 1 / 2;"),
        ("margin-left: 1px; margin-inline: 2px 3px", "margin-left: 1px; margin-inline: 2px 3px;"),
        ("margin-inline-start: 2px; margin-inline-end: 3px", "margin-inline: 2px 3px;"),
        ("inset-block-start: 2px; top: 1px; inset-block-end: 3px", "inset-block-start: 2px; top: 1px; inset-block-end: 3px;"),
        ("margin: 1px; margin-inline: 1px; margin-block: 1px; margin-inline-end: 1px",
            "margin: 1px; margin-inline-start: 1px; margin-block: 1px; margin-inline-end: 1px;"),
    ] {
        assert_eq!(eval(&mut page, &format!("t.style.cssText = '{written}'; t.style.cssText")), expected, "{written}");
    }
}

#[test]
fn logical_declarations_keep_their_own_names() {
    let mut page = page_with("<div id=t></div>");
    let result = eval(&mut page, r#"(() => {
        const s = t.style, out = [], names = text => { s.cssText = text; out.push([...s].join()); };
        names('margin-left: 1px; margin-inline: 2px 3px');
        out.push(s.marginLeft, s.marginInlineEnd, s.getPropertyValue('margin-right'), s.marginInline);
        s.removeProperty('margin-inline-start');
        out.push(s.cssText);
        names('border-spacing: 1px 2px'); names('inset-block: 1px'); names('border-inline-color: red'); names('padding: var(--p)');
        names('inline-size: 1px; border-start-end-radius: 2px; word-wrap: normal');
        names('border-inline: 1px solid red; border-left-width: 4px');
        s.removeProperty('border-inline-width');
        out.push(s.borderInlineStartWidth, s.borderInlineStartStyle, s.borderLeftWidth);
        s.cssText = 'top: 1px; inset-block-start: 2px';
        s.top = '1px';
        out.push([...s].join(), s.insetBlockStart);
        return out.join('|');
    })()"#);
    assert_eq!(result, [
        "margin-left,margin-inline-start,margin-inline-end|1px|3px||2px 3px|margin-left: 1px; margin-inline-end: 3px;",
        "border-spacing|inset-block-start,inset-block-end|border-inline-start-color,border-inline-end-color",
        "padding-top,padding-right,padding-bottom,padding-left|inline-size,border-start-end-radius,overflow-wrap",
        "border-inline-start-width,border-inline-start-style,border-inline-start-color,border-inline-end-width,border-inline-end-style,\
         border-inline-end-color,border-left-width||solid|4px|inset-block-start,top|2px",
    ].join("|"));
}

#[test]
fn declared_style_maps_keep_the_kind_of_a_value() {
    let mut page = page_with("<div id=t></div>");
    let result = eval(&mut page, r#"(() => {
        const map = t.attributeStyleMap, out = [], read = (name, value) => {
            map.set(name, value);
            const v = map.get(name);
            out.push(`${v.constructor.name} ${v}`);
        };
        read('opacity', CSS.percent(50)); read('opacity', CSS.number(0.5)); read('animation-timing-function', 'step-end');
        read('top', '0'); read('flex', 'none'); read('float', 'left');
        for (const value of [CSS.percent(5), CSS.number(0.2)]) {
            try { map.set('shape-image-threshold', value); out.push('set'); } catch (e) { out.push(e.name); }
        }
        return out.join('|') + '|' + t.style.opacity;
    })()"#);
    assert_eq!(result, "CSSUnitValue 50%|CSSUnitValue 0.5|CSSKeywordValue step-end|CSSUnitValue 0px|CSSStyleValue 0 0 auto|\
        CSSKeywordValue left|TypeError|set|0.5");
}

#[test]
fn style_attributes_hold_canonical_values() {
    let mut page = page_with("<style>@scope (#t) { @media all { b { top: 0 } } } p { left: 0; i { top: 0 } }</style><div id=t></div>");
    let result = eval(&mut page, r#"(() => {
        const out = [], text = () => t.getAttribute('style');
        t.style.borderTop = 'solid #fff 1px'; out.push(text());
        t.style.cssText = 'COLOR: #00f; margin: 1px 1px; width: calc(1px + 1px); color: var(--x) !important'; out.push(text());
        const [scope, p] = document.styleSheets[0].cssRules, media = scope.cssRules[0];
        media.insertRule('top: 1px; left: 2px', 0);
        p.insertRule('top: 1px; left: 2px', 1);
        out.push(media.cssRules[0].constructor.name, media.cssRules[0].cssText, p.cssRules[1].cssText);
        t.style = '--a\\;b: 1; --\\31 c: 2; --\\\\: 3'; t.style.setProperty('--d e', '4');
        out.push(text(), [...t.style].join(' '), t.style.getPropertyValue('--a;b'), t.style.cssText);
        for (const text of ['top: 1px; b { left: 0 }', 'top: red; left: blue', 'bogus: 1px']) {
            try { p.insertRule(text, 0); out.push('inserted'); } catch (e) { out.push(e.name); }
        }
        for (const [name, value] of [['margin-left', 'calc(1px * sign(-0))'], ['color', 'color-mix(in hsl, hsl(0 0% 50%), blue)'], ['corner-block-start-shape', 'bevel']]) {
            t.style.cssText = ''; t.style.setProperty(name, value); out.push(text());
        }
        out.push([...t.style].join(), t.style.getPropertyValue('corner-start-end-shape'));
        return out.join('|');
    })()"#);
    assert_eq!(result, "border-top: 1px solid rgb(255, 255, 255);|color: rgb(0, 0, 255); margin: 1px; width: calc(1px + 1px); color: var(--x) !important;|\
        CSSNestedDeclarations|top: 1px; left: 2px;|top: 1px; left: 2px;|\
        --a\\;b: 1; --1c: 2; --\\\\: 3;|--a;b --1c --\\|1|--a\\;b: 1; --1c: 2; --\\\\: 3;|SyntaxError|SyntaxError|SyntaxError|\
        margin-left: calc(1px * sign(-0));|color: color-mix(in hsl, hsl(0 0% 50%), blue);|corner-block-start-shape: bevel;|\
        corner-start-start-shape,corner-start-end-shape|bevel");
}

#[test]
fn style_sheet_lists_are_live_and_one_per_tree() {
    let mut page = page_with("<style id=a></style><style id=b></style><div id=t></div>");
    let result = eval(&mut page, r#"(() => {
        const a = document.getElementById('a'), list = document.styleSheets, root = t.attachShadow({ mode: 'open' }), inner = root.styleSheets;
        const out = [list === document.styleSheets, list.length, inner === root.styleSheets, inner.length];
        const first = list[0], second = list[1];
        a.remove();
        out.push(list.length, list[0] === second, list.item(1), 1 in list, first.ownerNode);
        b.after(a);
        root.append(document.createElement('style'));
        out.push([...list].map(s => s.ownerNode.id).join(), inner.length, inner[0].ownerNode === root.firstChild);
        out.push(list instanceof StyleSheetList, String(inner), Object.keys(list).join());
        try { StyleSheetList.prototype.item.call(document.styleSheets[0].cssRules, 0); } catch (e) { out.push(e.name); }
        return out.map(String).join('|');
    })()"#);
    assert_eq!(result, "true|2|true|0|1|true|null|false|null|b,a|1|true|true|[object StyleSheetList]|0,1|TypeError");
}
