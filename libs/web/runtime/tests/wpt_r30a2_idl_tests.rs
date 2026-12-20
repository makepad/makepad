#![forbid(unsafe_code)]
//! CSSOM and WebIDL shapes: descriptor interfaces, `@view-transition`, window receivers and event attributes.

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
fn position_try_descriptors_have_their_own_attributes() {
    let mut page = page_with("<style>@position-try --a { top: 1px; color: red; }</style>");
    let result = eval(&mut page, r#"(() => {
        const rule = document.styleSheets[0].cssRules[0];
        const style = rule.style;
        const text = rule.cssText;
        style.color = 'blue';
        style.insetBlockStart = '2px';
        return [typeof CSSPositionTryDescriptors, style instanceof CSSPositionTryDescriptors, rule.name,
            text, style.top, style.color, style.getPropertyValue('color'), style.insetBlockStart,
            style.getPropertyValue('inset-block-start'), 'positionArea' in CSSPositionTryDescriptors.prototype].join('|')
    })()"#);
    assert_eq!(result, "function|true|--a|@position-try --a { top: 1px; }|1px|blue||2px|2px|true");
}

#[test]
fn view_transition_rule_keeps_valid_descriptors_and_is_readonly() {
    let mut page = page_with("<style>@view-transition { navigation: auto; types: a b; }</style>");
    let result = eval(&mut page, r#"(() => {
        const sheet = document.styleSheets[0];
        const rule = sheet.cssRules[0];
        rule.navigation = 'none';
        const out = [rule instanceof CSSViewTransitionRule, rule.cssText, rule.navigation, rule.types.join(), Object.isFrozen(rule.types)];
        sheet.insertRule('@view-transition { navigation: foo; types: none !important; }', 1);
        out.push(sheet.cssRules[1].cssText, JSON.stringify(sheet.cssRules[1].navigation));
        try { sheet.insertRule('@view-transition x {}', 0); } catch (e) { out.push(e.name); }
        return out.join('|');
    })()"#);
    assert_eq!(result, "true|@view-transition { navigation: auto; types: a b; }|auto|a,b|true|@view-transition { }|\"\"|SyntaxError");
}

#[test]
fn font_feature_values_maps_are_interface_instances() {
    let mut page = page_with("<style>@font-feature-values X { @styleset { s: 2 3; } @historical-forms { h: 1; } }</style>");
    let result = eval(&mut page, r#"(() => {
        const rule = document.styleSheets[0].cssRules[0];
        const map = rule.historicalForms;
        map.set('k', [4, 5]);
        return [typeof CSSFontFeatureValuesMap, map instanceof CSSFontFeatureValuesMap, map.get('h'), rule.styleset.get('s'),
            map.get('k'), CSSFontFeatureValuesMap.prototype.set.length].join('|')
    })()"#);
    assert_eq!(result, "function|true|1|2,3|4,5|2");
}

#[test]
fn media_query_list_event_and_caret_position_attributes_live_on_the_prototype() {
    let mut page = page_with("<p id=p>hello</p>");
    let result = eval(&mut page, r#"(() => {
        const e = new MediaQueryListEvent('change', { media: 'print', matches: true });
        const caret = document.caretPositionFromPoint(5, 5);
        const throws = f => { try { f(); return 'no'; } catch (x) { return x.constructor === TypeError ? 'TypeError' : String(x); } };
        return [e.media, e.matches, e.hasOwnProperty('media'), 'media' in MediaQueryListEvent.prototype,
            throws(() => Object.getOwnPropertyDescriptor(MediaQueryListEvent.prototype, 'media').get.call(MediaQueryListEvent.prototype)),
            'offsetNode' in CaretPosition.prototype, caret ? caret.hasOwnProperty('offset') : 'none',
            throws(() => matchMedia('all').addListener()), throws(() => matchMedia('all').removeListener()),
            throws(() => Object.getOwnPropertyDescriptor(MouseEvent.prototype, 'x').get.call(MouseEvent.prototype))].join('|')
    })()"#);
    assert_eq!(result, "print|true|false|true|TypeError|true|false|TypeError|TypeError|TypeError");
}

#[test]
fn window_and_element_receivers_and_members() {
    let mut page = page_with("<div id=d style='zoom:2'><span id=s></span></div><svg id=v></svg>");
    let result = eval(&mut page, r#"(() => {
        const throws = f => { try { f(); return 'no'; } catch (x) { return x.constructor === TypeError ? 'TypeError' : String(x); } };
        const vv = Object.getOwnPropertyDescriptor(window, 'visualViewport');
        window.visualViewport = 5;
        const replaced = window.visualViewport;
        return [typeof vv.get, typeof vv.set, replaced, throws(() => moveTo.call({}, 1, 2)), throws(() => matchMedia.call({}, 'all')),
            'offsetWidth' in HTMLElement.prototype, Element.prototype.hasOwnProperty('offsetWidth'),
            String(document.getElementById('v').offsetWidth), document.getElementById('s').currentCSSZoom, CSS.supports.length].join('|')
    })()"#);
    assert_eq!(result, "function|function|5|TypeError|TypeError|true|false|undefined|2|1");
}

#[test]
fn keyframes_rule_methods_need_an_argument_and_conditions_are_frozen() {
    let mut page = page_with("<style>@keyframes k { from { top: 0 } } @container c (width > 1px) { }</style>");
    let result = eval(&mut page, r#"(() => {
        const [k, c] = document.styleSheets[0].cssRules;
        const throws = f => { try { f(); return 'no'; } catch (x) { return x.constructor === TypeError ? 'TypeError' : String(x); } };
        return [throws(() => k.appendRule()), throws(() => k.deleteRule()), throws(() => k.findRule()),
            Object.isFrozen(c.conditions), 'onanimationstart' in window, Object.hasOwn(window, 'ontransitionend'),
            Object.hasOwn(Document.prototype, 'onanimationend')].join('|')
    })()"#);
    assert_eq!(result, "TypeError|TypeError|TypeError|true|true|true|true");
}

#[test]
fn unicode_range_and_unclosed_media_and_replace_arguments() {
    let mut page = page_with("<style>@font-face { font-family: f; src: url(x); }</style>\
        <svg><style id=sv>g{}</style></svg>");
    let result = eval(&mut page, r#"(() => {
        const style = document.styleSheets[0].cssRules[0].style;
        style.setProperty('unicode-range', 'U+1357');
        style.setProperty('unicode-range', 'u+efg');
        const kept = style.getPropertyValue('unicode-range');
        style.setProperty('unicode-range', 'u/**/+/**/a/**/?');
        const throws = f => { try { f(); return 'no'; } catch (x) { return x.constructor === TypeError ? 'TypeError' : String(x); } };
        return [kept, style.getPropertyValue('unicode-range'), matchMedia('( color  ').media,
            throws(() => new CSSStyleSheet().replaceSync()), matchMedia('(aspect-ratio:1/3) and (--FOO: bar)').media,
            typeof SVGStyleElement, document.getElementById('sv').sheet instanceof CSSStyleSheet,
            JSON.stringify(document.createProcessingInstruction('a', 'b').sheet)].join('|')
    })()"#);
    assert_eq!(result, "U+1357|U+A0-AF|(color)|TypeError|(aspect-ratio: 1 / 3) and (--FOO: bar)|function|true|null");
}
