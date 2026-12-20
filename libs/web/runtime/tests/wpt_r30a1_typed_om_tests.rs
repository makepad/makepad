//! CSS Typed OM behaviours the WPT `css-typed-om` suite pins.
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

const THROWS: &str = "window.throws = f => { try { f(); return 'no' } catch (e) { return e.name } };
    window.box = (css = '') => { const e = document.createElement('div'); e.style.cssText = css; document.body.append(e); return e };";

#[test]
fn logical_pair_shorthands_act_as_longhands_and_real_shorthands_reject_typed_values() {
    let mut p = page();
    eval(&mut p, THROWS);
    let source = r#"const e = box();
        e.attributeStyleMap.set('margin-block', CSS.px(3));
        const block = e.attributeStyleMap.get('margin-block');
        e.attributeStyleMap.set('border-block-start', new CSSKeywordValue('none'));
        [block.constructor.name + ':' + block, e.attributeStyleMap.get('border-block-start').constructor.name,
         throws(() => e.attributeStyleMap.set('margin', CSS.px(3))), throws(() => e.attributeStyleMap.set('border-block', CSS.px(3))),
         throws(() => e.attributeStyleMap.set('background', CSS.px(0))), throws(() => e.attributeStyleMap.set('grid-row-start', CSS.number(3)))].join('|')"#;
    assert_eq!(eval(&mut p, source), "CSSUnitValue:3px|CSSKeywordValue|TypeError|TypeError|TypeError|TypeError");
}

#[test]
fn computed_values_keep_what_the_resolved_ones_lose() {
    let mut p = page();
    eval(&mut p, THROWS);
    let source = r#"const e = box('border-top-width: thin; border-top-color: currentcolor; outline-width: medium; line-height: 1.5; caret-color: auto');
        const m = e.computedStyleMap(), t = n => { const v = m.get(n); return v.constructor.name + ':' + v + (v.unit ? ':' + v.unit : '') };
        const pair = box('border-block-width: thick; border-block-style: solid').computedStyleMap().get('border-block-width');
        [t('border-top-width'), t('border-top-color'), t('outline-width'), t('line-height'), t('caret-color'), t('animation-duration'), String(pair)].join('|')"#;
    assert_eq!(eval(&mut p, source), "CSSUnitValue:1px:px|CSSKeywordValue:currentcolor|CSSUnitValue:3px:px|CSSUnitValue:1.5:number|CSSKeywordValue:auto|CSSKeywordValue:auto|5px");
}

#[test]
fn reification_covers_name_keywords_size_pairs_and_unsupported_lists() {
    let mut p = page();
    eval(&mut p, THROWS);
    let source = r#"const e = box('counter-reset: none; background-size: 10px; text-shadow: 1px 1px 2px red, 0 0 1em blue; will-change: contents, foo');
        const m = e.attributeStyleMap, c = n => m.get(n).constructor.name;
        [c('counter-reset'), c('background-size') + ':' + m.get('background-size'), c('text-shadow'), m.getAll('text-shadow').length,
         c('will-change'), m.getAll('will-change').length].join('|')"#;
    assert_eq!(eval(&mut p, source), "CSSKeywordValue|CSSUnitValue:10px|CSSStyleValue|1|CSSStyleValue|1");
}

#[test]
fn interfaces_follow_webidl_shape() {
    let mut p = page();
    eval(&mut p, THROWS);
    let source = r#"const d = Object.getOwnPropertyDescriptor(CSS, 'px'), l = Object.getOwnPropertyDescriptor(CSSUnparsedValue.prototype, 'length');
        const v = CSSStyleValue.parse('height', '10px');
        [d.enumerable, l.enumerable, CSSUnparsedValue.prototype.entries === Array.prototype.entries,
         CSSUnparsedValue.prototype[Symbol.iterator] === Array.prototype.values, StylePropertyMapReadOnly.prototype.forEach.length,
         throws(() => CSSNumericValue.prototype.to.call({}, 'foo')), throws(() => CSSStyleValue.prototype.toString.call({})),
         throws(() => Element.prototype.computedStyleMap.call({})), throws(() => Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'attributeStyleMap').get.call({})),
         String(v)].join('|')"#;
    assert_eq!(eval(&mut p, source), "true|true|true|true|1|TypeError|TypeError|TypeError|TypeError|10px");
}
