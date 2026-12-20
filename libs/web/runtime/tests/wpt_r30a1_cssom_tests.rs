//! CSSOM interface shapes, `CSSPropertyRule`, `@page` descriptors and margin rules,
//! `CSS.registerProperty` defaults, repeated declaration sets.

use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

fn eval(html: &str, source: &str) -> String {
    let mut page = PageSession::new(Size::new(800.0, 600.0), RuntimeConfig::default());
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://cssom.test/".into(), html: format!("<!DOCTYPE html><body>{html}</body>").into() },
        &mut FixedTextMeasurer,
    );
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for event in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = event {
            assert!(ok, "script threw: {value}\n{source}");
            return value;
        }
    }
    panic!("no result for {source}");
}

#[test]
fn style_interfaces_are_plain_globals_with_webidl_members() {
    let got = eval("<style>a { color: red }</style>", r#"
        const global = n => Object.getOwnPropertyDescriptor(globalThis, n);
        const name = (o, k) => Object.getOwnPropertyDescriptor(o, k).get.name;
        const throwsType = f => { try { f(); return 'no'; } catch (e) { return e.constructor === TypeError ? 'TypeError' : e.name; } };
        const plain = ['MediaList', 'StyleSheet', 'StyleSheetList', 'CSSRule', 'CSSStyleRule', 'CSSPageRule', 'CSSMarginRule',
            'CSSPropertyRule', 'CSSStyleProperties', 'CSSPageDescriptors', 'CSSFontFaceDescriptors', 'CSS']
            .map(n => { const d = global(n); return d && 'value' in d && !d.enumerable; });
        [plain.every(Boolean), Object.getOwnPropertyDescriptor(MediaList, 'prototype').writable,
         name(MediaList.prototype, 'mediaText'), name(StyleSheet.prototype, 'type'),
         throwsType(() => MediaList.prototype.toString.call({})), throwsType(() => MediaList.prototype.mediaText),
         document.styleSheets instanceof StyleSheetList, document.styleSheets.item(0) === document.styleSheets[0],
         throwsType(() => document.styleSheets.item()), CSSRule.MARGIN_RULE,
         Object.getPrototypeOf(CSSStyleProperties.prototype) === CSSStyleDeclaration.prototype,
         document.body.style instanceof CSSStyleProperties, 'color' in CSSStyleProperties.prototype,
         Object.hasOwn(CSSStyleDeclaration.prototype, 'color'), Object.prototype.toString.call(getComputedStyle(document.body)),
         throwsType(() => document.body.style.getPropertyValue()), throwsType(() => getComputedStyle(document.body).item()),
         throwsType(() => Object.getOwnPropertyDescriptor(CSSStyleDeclaration.prototype, 'parentRule').get.call({}))].join()
    "#);
    assert_eq!(got, "true,false,get mediaText,get type,TypeError,TypeError,true,true,TypeError,9,true,true,true,false,\
        [object CSSStyleProperties],TypeError,TypeError,TypeError");
}

#[test]
fn property_rules_read_their_descriptors() {
    let got = eval(r#"<style id=s>
        @property --a { syntax: "<color> | none"; inherits: false; initial-value: red; }
        @property --b { syntax: "*"; inherits: true; }
        @property --bad { syntax: "<length>"; inherits: false; initial-value: 3em; }
        @property foo { }
    </style>"#, r#"
        const rules = [...s.sheet.cssRules];
        [rules.length, rules.every(r => r instanceof CSSPropertyRule && r.type === 0), rules[0].cssText, rules[1].cssText,
         rules[1].initialValue, rules[0].syntax, rules[0].inherits, rules[0].initialValue].join('|')
    "#);
    assert_eq!(got, "2|true|@property --a { syntax: \"<color> | none\"; inherits: false; initial-value: red; }|\
        @property --b { syntax: \"*\"; inherits: true; }||<color> | none|false|red");
}

#[test]
fn page_rules_hold_margin_rules_and_descriptors() {
    let got = eval(r#"<style id=s>
        @page :first { size: ledger landscape; page-orientation: rotate-right; margin: 1em 24px; @top-left { content: "x" } }
        @page other { size: 216mm; }
    </style>"#, r#"
        const [first, other] = s.sheet.cssRules, margin = first.cssRules[0], style = other.style;
        style.size = 'portrait'; style.size = 'nonsense'; style.pageOrientation = 'rotate-left';
        [first instanceof CSSGroupingRule, first.cssRules.length, margin instanceof CSSMarginRule, margin.name,
         margin.type, margin.style.content, first.style instanceof CSSPageDescriptors, first.style.size,
         first.style.getPropertyValue('page-orientation'), first.style.cssText, first.style.marginLeft,
         style.size, style['page-orientation'], 'cssFloat' in CSSPageDescriptors.prototype].join('|')
    "#);
    assert_eq!(got, "true|1|true|top-left|9|\"x\"|true|ledger landscape|rotate-right|size: ledger landscape; \
        page-orientation: rotate-right; margin: 1em 24px;|24px|portrait|rotate-left|false");
}

#[test]
fn font_face_descriptors_are_their_own_interface() {
    let got = eval("<style id=s>@font-face { font-family: x; unicode-range: U+41-5A; }</style>", r#"
        const style = s.sheet.cssRules[0].style;
        style.unicodeRange = 'U+61-7A';
        [style instanceof CSSFontFaceDescriptors, 'unicode-range' in CSSFontFaceDescriptors.prototype,
         Object.hasOwn(CSSFontFaceDescriptors.prototype, 'fontNamedInstance'),
         Object.getPrototypeOf(CSSFontFaceDescriptors.prototype) === CSSStyleDeclaration.prototype,
         style.unicodeRange, style.fontFamily].join()
    "#);
    assert_eq!(got, "true,true,true,true,U+61-7A,x");
}

#[test]
fn register_property_defaults_and_validates() {
    let got = eval("", r#"
        const name = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        [name(() => CSS.registerProperty({name: '--p1'})), name(() => CSS.registerProperty({name: '--p2', syntax: '<length>'})),
         name(() => CSS.registerProperty({name: '--p2', syntax: '<length>'})), name(() => CSS.registerProperty({})),
         name(() => CSS.registerProperty({name: 'p3'})), name(() => CSS.registerProperty({name: '--p4', syntax: '<length>', initialValue: '3em'})),
         Object.getOwnPropertyDescriptor(globalThis, 'CSS').enumerable].join()
    "#);
    assert_eq!(got, "ok,ok,InvalidModificationError,TypeError,SyntaxError,SyntaxError,false");
}

#[test]
fn setting_a_longhand_a_later_shorthand_took_over_applies_it_again() {
    let got = eval("<div id=t></div>", r#"
        const t = document.getElementById('t'), s = t.style;
        s.transitionBehavior = 'allow-discrete';
        s.transition = 'opacity 1s';
        const o = new MutationObserver(() => {});
        o.observe(t, {attributes: true});
        s.transitionBehavior = 'allow-discrete';
        const taken = o.takeRecords().length;
        s.transitionBehavior = 'allow-discrete';
        [taken, o.takeRecords().length, s.transitionBehavior].join()
    "#);
    assert_eq!(got, "1,0,allow-discrete", "the repeat set changes nothing");
}
