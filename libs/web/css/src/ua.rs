#![forbid(unsafe_code)]
//! The built-in HTML user-agent style sheet.

use std::sync::{Arc, OnceLock};

/// The user-agent sheet as every [`crate::StyleEngine`] starts from it: parsed, prepared and
/// indexed once per process.
pub(crate) struct UaTemplate {
    pub(crate) rules: crate::RuleSet,
}

static UA_TEMPLATE: OnceLock<UaTemplate> = OnceLock::new();

/// How many times the process built `UA_TEMPLATE` (once).
#[cfg(test)]
pub(crate) static UA_TEMPLATE_BUILDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The user-agent rule index. `StyleEngine::new` clones it: the clone copies the selectors and
/// buckets and shares each declaration block, with no tokenizing, parsing or bucketing.
pub(crate) fn ua_rules() -> &'static crate::RuleSet {
    &UA_TEMPLATE.get_or_init(|| {
        #[cfg(test)]
        UA_TEMPLATE_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        UaTemplate { rules: crate::StyleEngine::index_ua_sheet() }
    }).rules
}

/// CSS Forms 1 basic appearance defaults, in cascade order. Only controls
/// with a base appearance consult these rules. Their declarations precede
/// author styles, including when `appearance` itself came from a variable.
const BASE_APPEARANCE: &str = r#"
input, select, button, textarea, progress, meter, input::file-selector-button {
    font-family: inherit; font-size: inherit; font-weight: inherit; font-style: inherit;
    color: inherit; line-height: inherit; background-color: transparent; box-sizing: border-box;
    border: 1px solid currentcolor; padding: 0; cursor: default
}
textarea, input:not([type]), input[type=""], input[type=text i], input[type=search i], input[type=tel i],
input[type=url i], input[type=email i], input[type=password i], input[type=number i] { cursor: text }
button, input[type=button i], input[type=submit i], input[type=reset i], input::file-selector-button {
    display: inline-flex; padding: 0.25em 0.5em; border-radius: 0.5em
}
input[type=checkbox i], input[type=radio i] {
    font-size: max(1em, 24px);
    width: 1em; height: 1em; margin: 0; display: inline-flex; align-items: center; justify-content: center
}
input[type=radio i] { border-radius: 50% }
input[type=color i] { display: inline-flex; min-inline-size: 24px; min-block-size: 24px; border-radius: 0.5em; overflow: clip }
meter, progress { inline-size: 100%; vertical-align: middle; border: 0 }
progress { block-size: auto }
meter::slider-track, progress::slider-track { border: 1px solid currentcolor }
meter::slider-track { block-size: stretch }
progress::slider-track { block-size: 1em }
meter::slider-fill, progress::slider-fill { background-color: currentcolor }
meter:suboptimum::slider-fill { background-color: orange }
meter:even-less-good::slider-fill { background-color: red }
input:disabled, button:disabled, textarea:disabled, select:disabled, input:disabled::file-selector-button { cursor: not-allowed }
"#;

pub(crate) fn base_appearance(el: impl crate::SelectorElement, pseudo: Option<crate::PseudoElement>,
    longhands: &mut Vec<(crate::PropId, crate::scratch::Value, crate::scoping::Stage)>) {
    use crate::shorthand::{expand, Longhand};
    static RULES: OnceLock<Vec<(crate::SelectorList, Vec<Longhand>)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| crate::parse_stylesheet(BASE_APPEARANCE).rules.into_iter().filter_map(|rule| {
        let crate::CssRule::Style(rule) = rule else { return None };
        let mut values = Vec::new();
        for d in rule.declarations {
            expand(&d.name, &d.value, &mut values);
        }
        Some((rule.selectors, values))
    }).collect());
    let stage = crate::scoping::Stage { origin: 0, context: 0, layer_rank: 0, important: false, rule_id: 0 };
    let start = longhands.len();
    for (selectors, values) in rules {
        if selectors.selectors.iter().any(|s| s.pseudo_element == pseudo && s.matches(el)) {
            longhands.extend(values.iter().map(|(id, v)| (*id, crate::scratch::Value::Static(v), stage)));
        }
    }
    let before_author = longhands[..start].partition_point(|(_, _, st)| st.origin == 0);
    longhands[before_author..].rotate_left(start - before_author);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeterRegion { Optimum, Suboptimum, EvenLessGood }

/// HTML meter ranges and their relative quality. At an endpoint shared by
/// two regions, prefer the region closer to the optimum.
pub(crate) fn meter(el: impl crate::SelectorElement) -> (f32, MeterRegion) {
    use MeterRegion::*;
    let number = |name| el.attr(name)?.trim().parse::<f64>().ok().filter(|v| v.is_finite());
    if el.local_name() == "progress" {
        let max = number("max").filter(|&v| v > 0.).unwrap_or(1.);
        return ((number("value").unwrap_or(0.).clamp(0., max) / max) as f32, Optimum);
    }
    let min = number("min").unwrap_or(0.);
    let max = number("max").unwrap_or(1.).max(min);
    let low = number("low").unwrap_or(min).clamp(min, max);
    let high = number("high").unwrap_or(max).clamp(low, max);
    let best = number("optimum").unwrap_or(min * 0.5 + max * 0.5).clamp(min, max);
    let value = number("value").unwrap_or(0.).clamp(min, max);
    let region = if best < low {
        if value <= low { Optimum } else if value <= high { Suboptimum } else { EvenLessGood }
    } else if best > high {
        if value >= high { Optimum } else if value >= low { Suboptimum } else { EvenLessGood }
    } else if (low..=high).contains(&value) { Optimum } else { Suboptimum };
    let fraction = if min == max { 0. } else if (max - min).is_finite() {
        (value - min) / (max - min)
    } else {
        (value * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)
    };
    (fraction as f32, region)
}

/// Generated boxes of a control, after cascading their own pseudo rules.
#[derive(Clone, Debug, PartialEq)]
pub enum ControlParts {
    Checkmark(Arc<crate::ComputedStyle>),
    Slider { track: Arc<crate::ComputedStyle>, fill: Arc<crate::ComputedStyle> },
}

pub(crate) fn control_parts(el: impl crate::SelectorElement, style: &crate::ComputedStyle,
    mut pseudo: impl FnMut(crate::PseudoElement, &crate::ComputedStyle) -> Option<crate::ComputedStyle>) -> Option<ControlParts> {
    use crate::{LengthOrAuto, LengthPercentage, PseudoElement as P, TransformOp};
    let base = style.box_style.ext.as_ref().and_then(|e| e.extra(crate::PropId::Appearance)) == Some("base");
    match el.local_name() {
        "input" if base && el.attr("type").is_some_and(|v| v.eq_ignore_ascii_case("checkbox") || v.eq_ignore_ascii_case("radio")) => {
            let mark = pseudo(P::Checkmark, style)?;
            if matches!(mark.box_style.misc.content, crate::Content::None) { return None; }
            Some(ControlParts::Checkmark(Arc::new(mark)))
        }
        "progress" | "meter" => {
            let track = pseudo(P::SliderTrack, style)?;
            let mut fill = pseudo(P::SliderFill, &track)?;
            let pct = meter(el).0 * 100.;
            let mode = track.inherited.writing_mode();
            let b = &mut fill.box_style;
            let size = if mode.is_vertical() { &mut b.height } else { &mut b.width };
            if *size == LengthOrAuto::Auto {
                *size = LengthOrAuto::Length(LengthPercentage::Percent(pct));
            } else {
                // An explicitly sized fill slides within its track instead of stretching.
                let offset = if mode.is_inline_reversed(track.inherited.direction) { 100. - pct } else { pct - 100. };
                let (shift, zero) = (LengthPercentage::Percent(offset), LengthPercentage::ZERO);
                let op = if mode.is_vertical() { TransformOp::Translate(zero, shift) } else { TransformOp::Translate(shift, zero) };
                b.fx_mut().transform.insert(0, op);
            }
            Some(ControlParts::Slider { track: Arc::new(track), fill: Arc::new(fill) })
        }
        _ => None,
    }
}

pub const UA_STYLESHEET: &str = r#"
@namespace html url(http://www.w3.org/1999/xhtml);
@namespace svg url(http://www.w3.org/2000/svg);
:root { color: canvastext }
html, body, address, blockquote, center, div, figure, figcaption, footer, form,
header, hr, legend, listing, main, p, plaintext, pre, xmp, article, aside, h1,
h2, h3, h4, h5, h6, hgroup, nav, section, details, summary, dialog, fieldset,
ol, ul, menu, dir, dl, dt, dd, optgroup, option, search { display: block }

head, link, meta, script, style, title, template, base, noscript, area,
datalist, param, source, track, [hidden], input[type=hidden i],
dialog:not([open]) { display: none }

body { margin: 8px }
p, dl { margin-block: 1em }
blockquote, figure { margin-block: 1em; margin-inline: 40px }
h1 { font-size: 2em; margin-block: 0.67em; font-weight: bold }
h2 { font-size: 1.5em; margin-block: 0.83em; font-weight: bold }
h3 { font-size: 1.17em; margin-block: 1em; font-weight: bold }
h4 { margin-block: 1.33em; font-weight: bold }
h5 { font-size: 0.83em; margin-block: 1.67em; font-weight: bold }
h6 { font-size: 0.67em; margin-block: 2.33em; font-weight: bold }

ol, ul, menu { counter-reset: list-item }
html|ol[reversed] { counter-reset: reversed(list-item) }
ul, ol, menu, dir { margin-block: 1em; padding-inline-start: 40px }
ul, menu, dir { list-style-type: disc }
ol { list-style-type: decimal }
ul ul, ol ul { list-style-type: circle }
ul ul ul, ul ol ul, ol ul ul, ol ol ul { list-style-type: square }
ul[type=disc i], li[type=disc i] { list-style-type: disc }
ul[type=circle i], li[type=circle i] { list-style-type: circle }
ul[type=square i], li[type=square i] { list-style-type: square }
ol[type="1"], li[type="1"] { list-style-type: decimal }
ol[type=a s], li[type=a s] { list-style-type: lower-alpha }
ol[type=A s], li[type=A s] { list-style-type: upper-alpha }
ol[type=i s], li[type=i s] { list-style-type: lower-roman }
ol[type=I s], li[type=I s] { list-style-type: upper-roman }
ul ul, ul ol, ol ul, ol ol { margin-block: 0 }
li { display: list-item }
dd { margin-inline-start: 40px }

pre, listing, xmp, plaintext { white-space: pre; font-family: monospace; margin-block: 1em }
textarea { white-space: pre-wrap; font-family: monospace }
code, kbd, samp, tt { font-family: monospace }
font[size="1"], font[size="-2"], font[size="-3"] { font-size: x-small }
font[size="2"], font[size="-1"] { font-size: small }
font[size="3"], font[size="+0"], font[size="-0"] { font-size: medium }
font[size="4"], font[size="+1"] { font-size: large }
font[size="5"], font[size="+2"] { font-size: x-large }
font[size="6"], font[size="+3"] { font-size: xx-large }
font[size="7"], font[size="+4"] { font-size: xxx-large }
pre, code, kbd, samp, tt { text-autospace: no-autospace }
nobr { white-space: nowrap }
b, strong, th { font-weight: bold }
i, em, cite, var, dfn, address { font-style: italic }
u, ins { text-decoration: underline }
html|s, html|strike, html|del { text-decoration: line-through }
abbr[title] { text-decoration: underline }
br[clear=left i] { clear: left }
br[clear=right i] { clear: right }
br[clear=all i], br[clear=both i] { clear: both }
small { font-size: smaller }
big { font-size: larger }
sub { vertical-align: sub; font-size: smaller }
sup { vertical-align: super; font-size: smaller }
ruby { display: ruby }
rb { display: ruby-base; unicode-bidi: isolate }
rt { display: ruby-text }
rtc { display: ruby-text-container }
rt, rtc { unicode-bidi: isolate; font-size: 50%; line-height: normal; text-indent: 0 }
rt:lang(zh), rtc:lang(zh) { ruby-align: center }
rt:lang(zh-TW), rtc:lang(zh-TW) { font-size: 30% }
rtc > rt, rtc > rt:lang(zh-TW) { font-size: inherit }
rp { display: none }
mark { background-color: mark; color: marktext }
center { text-align: center }
li::marker { unicode-bidi: isolate; font-variant-numeric: tabular-nums; text-transform: none; text-indent: 0; white-space: pre }
html|q::before { content: open-quote }
html|q::after { content: close-quote }

a:any-link { color: linktext; text-decoration: underline; cursor: pointer }
a:visited { color: visitedtext }

hr { border: 1px solid gray; margin: 0.5em auto; overflow: hidden }

table { display: table; box-sizing: border-box; border-spacing: 2px }
/* HTML table rules suppress the outer frame. In the collapsed model
   hidden edges win over the group's own rules along the perimeter. */
html|table:is([rules=none i], [rules=groups i], [rules=rows i], [rules=cols i], [rules=all i]) {
    border-collapse: collapse; border-style: hidden
}
html|table[rules=groups i] > thead, html|table[rules=groups i] > tbody,
html|table[rules=groups i] > tfoot { border-block: 1px solid }
html|table[rules=groups i] > colgroup { border-inline: 1px solid }
html|table[rules=rows i] > :is(thead, tbody, tfoot) > tr { border-block: 1px solid }
html|table[rules=cols i] > colgroup > col { border-inline: 1px solid }
html|table[rules=all i] > :is(thead, tbody, tfoot) > tr > td,
html|table[rules=all i] > :is(thead, tbody, tfoot) > tr > th { border: 1px solid }
/* The border attribute defaults to a single pixel. A numeric presentational
   hint supplies the actual width when the attribute parses. */
html|table[border]:not([border="0"]) { border: 1px outset gray }
html|table[border]:not([border="0"]) > :is(thead, tbody, tfoot) > tr > td,
html|table[border]:not([border="0"]) > :is(thead, tbody, tfoot) > tr > th { border-color: gray }
thead { display: table-header-group }
tbody { display: table-row-group }
tfoot { display: table-footer-group }
tr { display: table-row }
td, th { display: table-cell; padding: 1px }
thead, tbody, tfoot, table > tr { vertical-align: middle }
tr, td, th { vertical-align: inherit }
th { text-align: center }
caption { display: table-caption; text-align: center }
colgroup { display: table-column-group }
col { display: table-column }

label { cursor: default }
input, select, button, textarea, progress, meter { appearance: auto }
meter, progress { display: inline-block; block-size: 1em; vertical-align: -0.2em }
meter { inline-size: 5em }
progress { inline-size: 10em }
meter::slider-track, progress::slider-track, meter::slider-fill, progress::slider-fill {
    display: block; block-size: 100%; appearance: inherit
}
meter::slider-track, progress::slider-track { overflow: clip }
meter::slider-fill, progress::slider-fill { box-sizing: border-box }
input[type=checkbox i]::checkmark { content: "✓" }
input[type=radio i]::checkmark { content: "●" }
input:not(:checked)::checkmark { visibility: hidden }
input[type=checkbox i]:indeterminate::checkmark { content: "─"; visibility: visible }
input::file-selector-button { appearance: inherit }
input, select, button, textarea {
    display: inline-block; font-size: 13.333px; color: fieldtext; line-height: normal;
    text-align: start; text-transform: none; text-indent: 0; white-space: normal;
    font-weight: normal; font-style: normal; cursor: default
}
textarea { white-space: pre-wrap; overflow-wrap: break-word }
select { box-sizing: border-box }
input, select, textarea { padding-block: 1px; padding-inline: 2px; border: 2px solid buttonborder; background-color: field }
button, input[type=button i], input[type=submit i], input[type=reset i], input[type=color i] {
    padding: 1px 6px; border: 2px solid buttonborder; text-align: center; color: buttontext;
    background-color: buttonface; box-sizing: border-box
}
button { align-content: safe center }
input[type=checkbox i], input[type=radio i] { margin: 3px 3px 3px 4px; padding: 0; border: 0 }
input[type=checkbox i], input[type=radio i], input[type=range i], input[type=file i] { background-color: initial }
input[type=image i] { background-color: initial; padding: 0; border: 0; cursor: pointer }
/* The focus ring, in the colour of the native faces' focus edge. A control drawn with its native
   face shows focus in that face instead (`outline-style: auto`); an author's `outline` wins. */
input:focus-visible, select:focus-visible, textarea:focus-visible, button:focus-visible,
[tabindex]:focus-visible, a:any-link:focus-visible, area:any-link:focus-visible,
summary:focus-visible, [contenteditable]:focus-visible {
    outline: auto 2px #1a73e8
}
fieldset { margin-inline: 2px; border: 2px solid gray; padding-block: 0.35em 0.625em; padding-inline: 0.75em }
/* HTML §15.3.13: the legend's padding is flow-relative, so a vertical fieldset pads its legend
   above and below. */
legend { padding-inline: 2px }
iframe { border: 2px solid gray }
/* An image may fall back to scrollable alt text, which needs the padding
   edge. The replaced picture itself clips at its content edge in paint. */
html|img[src], html|img[srcset], html|picture > img { overflow: clip }
video, canvas, iframe, embed, object { overflow: clip; overflow-clip-margin: content-box }
/* Non-root SVG viewports clip unless overflow is made visible. */
svg|svg:not(:root):not([overflow="visible" i]) { overflow: hidden }
/* HTML §15.4.3: an auto-sized image takes no size from the picture it selects for its width. */
img:is([sizes="auto" i], [sizes^="auto," i]) { contain: size !important; contain-intrinsic-size: 300px 150px }
/* HTML §15.3.5: an element with a `dir` attribute takes its directionality as its direction
   (`dir=auto` resolves from its text) and isolates; `bdi` isolates and `bdo` overrides. */
[dir]:dir(ltr), bdi:dir(ltr) { direction: ltr }
[dir]:dir(rtl), bdi:dir(rtl) { direction: rtl }
[dir="ltr" i], [dir="rtl" i], [dir="auto" i], bdi { unicode-bidi: isolate }
bdo, bdo[dir] { unicode-bidi: isolate-override }
pre[dir="auto" i], textarea[dir="auto" i] { unicode-bidi: plaintext }
/* HTML §15.3.3 and §15.3.14: a dialog is centred, a modal one in the viewport, and a popover is
   fixed and centred, hidden until it shows. */
dialog {
    position: absolute; inset-inline-start: 0; inset-inline-end: 0; width: fit-content; height: fit-content;
    margin: auto; border: solid; padding: 1em; background-color: canvas; color: canvastext
}
dialog:modal {
    overflow: auto; inset-block-start: 0; inset-block-end: 0;
    max-width: calc(100% - 6px - 2em); max-height: calc(100% - 6px - 2em)
}
[popover] {
    position: fixed; inset: 0; width: fit-content; height: fit-content; margin: auto; border: solid;
    padding: 0.25em; overflow: auto; color: canvastext; background-color: canvas
}
[popover]:not(:popover-open):not(dialog[open]) { display: none }
dialog:popover-open { display: block }
/* CSS Position 4 §4: top-layer boxes are fixed and their `overlay` is `auto`, each above its
   `::backdrop`, which covers the viewport. Only a `popover` element can be `:popover-open`;
   naming the attribute keeps the rule out of the universal bucket. */
dialog:modal, [popover]:popover-open { position: fixed; overlay: auto }
::backdrop { display: block; position: fixed; inset: 0; overlay: auto }
dialog::backdrop { background: rgba(0, 0, 0, 0.1) }
[popover]:popover-open::backdrop { pointer-events: none !important; background-color: transparent }
/* A modal dialog escapes an inherited inertness, never its own. */
dialog:modal { interactivity: auto }
[inert], dialog[inert]:modal { interactivity: inert !important }
/* HTML §15.3.1: only an HTML `slot` is transparent; an SVG or MathML one is an ordinary element. */
html|slot { display: contents }
"#;

#[cfg(test)]
pub(crate) mod tests {
    use crate::{parse_inline_style, serialize_computed_property, ComputedStyle, PseudoState, SelectorElement, StyleEngine};

    /// An element named `tag` under an `<html>` root.
    #[derive(Clone, Copy)]
    pub(crate) struct El(pub(crate) &'static str);

    impl SelectorElement for El {
        fn local_name(&self) -> &str { self.0 }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, _: &str) -> Option<&str> { None }
        fn parent_element(self) -> Option<Self> { (self.0 != "html").then_some(El("html")) }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { self.0 == "html" }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    }

    /// A top-layer candidate under an `<html>` root: `(tag, has popover attr, modal, popover open)`.
    #[derive(Clone, Copy)]
    struct Top(&'static str, bool, bool, bool);

    impl SelectorElement for Top {
        fn local_name(&self) -> &str { self.0 }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, name: &str) -> Option<&str> { (self.1 && name == "popover").then_some("") }
        fn parent_element(self) -> Option<Self> { (self.0 != "html").then_some(Top("html", false, false, false)) }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { self.0 == "html" }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
        fn is_modal(self) -> bool { self.2 }
        fn is_popover_open(self) -> bool { self.3 }
    }

    pub(crate) fn read(s: &ComputedStyle, name: &str) -> String {
        serialize_computed_property(s, None, None, Default::default(), name)
    }

    #[test]
    fn ruby_inlinifies_through_spans_and_stops_at_atomic_boxes() {
        let engine = StyleEngine::new();
        let node = |name, parent: &ComputedStyle, css: &str| engine.compute_style(
            El(name), Some(parent), &parse_inline_style(css), Default::default());
        let ruby = node("ruby", &ComputedStyle::default(), "");
        assert_eq!(read(&ruby, "display"), "ruby");
        assert_eq!(read(&node("rp", &ruby, ""), "display"), "none");
        let span = node("span", &ruby, "");
        let block = node("div", &span, "");
        assert_eq!(read(&block, "display"), "inline-block");
        let mut absolute = block.clone();
        absolute.box_style.position = crate::Position::Absolute;
        assert_eq!(read(&absolute, "display"), "block");
        assert_eq!(read(&node("div", &block, ""), "display"), "block");
        assert_eq!(read(&node("div", &span, "display:block ruby"), "display"), "ruby");
        assert_eq!(read(&node("rt", &ruby, "float:left"), "display"), "block");
        let rt = node("rt", &ruby, "");
        assert_eq!(read(&rt, "display"), "ruby-text");
        assert_eq!(rt.inherited.font_size, ruby.inherited.font_size * 0.5);
    }

    fn style(engine: &StyleEngine, tag: &'static str, css: &str) -> ComputedStyle {
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        engine.compute_style(El(tag), Some(&root), &parse_inline_style(css), Default::default())
    }

    #[test]
    fn ua_replaced_elements_default_to_clip_content_box_and_top_layer_overlay() {
        let engine = StyleEngine::new();
        for tag in ["video", "canvas", "iframe", "embed", "object"] {
            let s = style(&engine, tag, "");
            assert_eq!((read(&s, "overflow-x"), read(&s, "overflow-y")), ("clip".into(), "clip".into()), "{tag} clips");
            assert_eq!(read(&s, "overflow-clip-margin"), "content-box", "{tag} clips at its content box");
        }
        let div = style(&engine, "div", "");
        assert_eq!(read(&div, "overflow-x"), "visible", "non-replaced elements keep visible");
        let image = |css: &str| engine.compute_style(WithAttr("img", Some(("src", "picture.png"))),
            Some(&div), &parse_inline_style(css), Default::default());
        assert_eq!(read(&image(""), "overflow-x"), "clip");
        assert_eq!(read(&image("overflow: scroll"), "overflow-clip-margin"), "0px");
        assert_eq!(read(&image("overflow: visible"), "overflow-x"), "visible");
        // An author `overflow` still overrides the UA default.
        assert_eq!(read(&style(&engine, "video", "overflow: visible"), "overflow-x"), "visible");
        // The top-layer rule's declarations are valid, so the UA sheet keeps them.
        assert!(super::UA_STYLESHEET.contains("dialog:modal, [popover]:popover-open { position: fixed; overlay: auto }"));
        assert!(crate::validate_declaration("overlay", "auto").is_some(), "overlay: auto parses");
        let root = engine.compute_style(Top("html", false, false, false), None, &[], Default::default());
        let top = |el: Top| {
            let s = engine.compute_style(el, Some(&root), &[], Default::default());
            (read(&s, "position"), read(&s, "overlay"))
        };
        let fixed = ("fixed".to_owned(), "auto".to_owned());
        let flow = ("static".to_owned(), "none".to_owned());
        assert_eq!(top(Top("dialog", false, true, false)), fixed, "dialog:modal");
        assert_eq!(top(Top("dialog", false, false, false)), ("absolute".to_owned(), "none".to_owned()),
            "a non-modal dialog is positioned but stays out of the top layer");
        assert_eq!(top(Top("div", true, false, true)), fixed, "[popover]:popover-open");
        assert_eq!(top(Top("div", true, false, false)), ("fixed".to_owned(), "none".to_owned()), "a closed popover");
        assert_eq!(top(Top("div", false, true, false)), flow, ":modal alone needs a dialog");
    }

    #[test]
    fn html_ua_rules_do_not_style_foreign_elements_of_the_same_name() {
        #[derive(Clone, Copy)]
        struct Element(&'static str, &'static str, bool);
        impl SelectorElement for Element {
            fn local_name(&self) -> &str { self.1 }
            fn id(&self) -> Option<&str> { None }
            fn has_class(self, _: &str) -> bool { false }
            fn attr(&self, _: &str) -> Option<&str> { None }
            fn namespace_uri(&self) -> Option<&str> { Some(self.0) }
            fn parent_element(self) -> Option<Self> { None }
            fn prev_element_sibling(self) -> Option<Self> { None }
            fn next_element_sibling(self) -> Option<Self> { None }
            fn first_element_child(self) -> Option<Self> { None }
            fn is_empty(self) -> bool { true }
            fn is_root(self) -> bool { self.2 }
            fn pseudo_state(self) -> PseudoState { PseudoState::default() }
        }
        let engine = StyleEngine::new();
        let display = |ns| read(&engine.compute_style(Element(ns, "slot", false), None, &[], Default::default()), "display");
        assert_eq!(display("http://www.w3.org/1999/xhtml"), "contents");
        assert_eq!(display("http://www.w3.org/2000/svg"), "inline");
        let decoration = |ns| read(&engine.compute_style(Element(ns, "s", false), None, &[], Default::default()), "text-decoration-line");
        assert_eq!(decoration("http://www.w3.org/1999/xhtml"), "line-through");
        assert_eq!(decoration("urn:example"), "none");
        let quoted = |ns| engine.compute_pseudo_style(Element(ns, "q", false), crate::PseudoElement::Before,
            &ComputedStyle::default(), Default::default()).is_some();
        assert!(quoted("http://www.w3.org/1999/xhtml"));
        assert!(!quoted("urn:example"));
        let overflow = |root, css| {
            let svg = Element("http://www.w3.org/2000/svg", "svg", root);
            read(&engine.compute_style(svg, None, &parse_inline_style(css), Default::default()), "overflow-x")
        };
        assert_eq!(overflow(false, ""), "hidden");
        assert_eq!(overflow(false, "overflow:visible"), "visible");
        assert_eq!(overflow(true, ""), "visible");
    }

    #[test]
    fn ua_button_aligns_its_contents_safe_center() {
        let engine = StyleEngine::new();
        let content = |tag, css| read(&style(&engine, tag, css), "align-content");
        assert_eq!(content("button", ""), "safe center", "button centers its contents in the block axis");
        assert_eq!(content("button", "align-content: normal"), "normal", "an author value wins");
        assert_eq!(content("input", ""), "normal", "the rule is for button alone");
        assert_eq!(content("div", ""), "normal", "other elements keep normal");
    }

    /// An element under an `<html>` root with one optional attribute.
    #[derive(Clone, Copy)]
    struct WithAttr(&'static str, Option<(&'static str, &'static str)>);

    impl SelectorElement for WithAttr {
        fn local_name(&self) -> &str { self.0 }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, name: &str) -> Option<&str> { self.1.filter(|(k, _)| *k == name).map(|(_, v)| v) }
        fn parent_element(self) -> Option<Self> { (self.0 != "html").then_some(WithAttr("html", None)) }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { self.0 == "html" }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    }

    #[test]
    fn list_type_attributes_select_counter_styles_by_name() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet("@counter-style lower-roman { symbols: x }"));
        let el = |tag, ty| engine.compute_style(WithAttr(tag, Some(("type", ty))), None, &[], Default::default());
        assert_eq!(read(&el("ul", "Circle"), "list-style-type"), "circle");
        assert_eq!(read(&el("li", "I"), "list-style-type"), "upper-roman");
        assert_eq!(crate::counter_text(2, el("ol", "i").inherited.list_style_type), "xx");
        assert_eq!(read(&el("li", "a"), "list-style-type"), "lower-alpha");
        assert_eq!(read(&el("ol", "A"), "list-style-type"), "upper-alpha");
    }

    #[test]
    fn reversed_lists_count_down_from_the_start_hint() {
        let engine = StyleEngine::new();
        let root = style(&engine, "body", "");
        let el = WithAttr("ol", Some(("reversed", "")));
        let list = engine.compute_style(el, Some(&root), &[], Default::default());
        assert!(crate::CounterState::needs_count(&list));
        let hint = crate::RuleSet::from_presentational_hints(crate::parse_stylesheet("* { counter-reset: list-item 6 }"));
        let list = engine.compute_style_with_hints(el, Some(&root), &[], Default::default(), &hint);
        let mut counters = crate::CounterState::default();
        counters.enter(0, &list, false);
        for expected in [7, 6] {
            counters.enter(1, &style(&engine, "li", ""), true);
            assert_eq!(counters.value("list-item"), expected);
            counters.leave(1);
        }
    }

    #[test]
    fn select_listbox_depends_on_size_and_multiple_independent_of_face() {
        let engine = StyleEngine::new();
        let listbox = |attr, css: &str| {
            let el = WithAttr("select", attr);
            let style = engine.compute_style(el, None, &parse_inline_style(css), Default::default());
            style.box_style.ext.as_ref().is_some_and(|e| e.select_listbox)
        };
        assert!(listbox(Some(("multiple", "")), ""));
        assert!(listbox(Some(("multiple", "")), "appearance: none"));
        assert!(listbox(Some(("size", "2")), "border: none"));
        assert!(!listbox(Some(("size", "1")), "border: none"));
    }

    #[test]
    fn line_break_clearance_hints_yield_to_author_styles() {
        let engine = StyleEngine::new();
        let clear = |value, css: &str| {
            let el = WithAttr("br", Some(("clear", value)));
            read(&engine.compute_style(el, None, &parse_inline_style(css), Default::default()), "clear")
        };
        assert_eq!(clear("ALL", ""), "both");
        assert_eq!(clear("left", ""), "left");
        assert_eq!(clear("right", "clear:none"), "none");
    }

    #[test]
    fn attr_function_names_keep_case_and_fall_back_to_html_lowercase() {
        let engine = StyleEngine::new();
        let width = |attr: &'static str, css: &str| {
            let el = WithAttr("div", Some((attr, "7")));
            read(&engine.compute_style(el, None, &parse_inline_style(css), Default::default()), "width")
        };
        assert_eq!(width("dataW", "width:attr(dataW px, 1px)"), "7px");
        assert_eq!(width("dataw", "width:attr(dataW px, 1px)"), "7px");
        assert_eq!(width("dataW", "width:attr(dataw px, 1px)"), "1px");
    }

    #[test]
    fn picker_is_element_backed_but_checkmark_is_terminal() {
        for selector in ["::checkmark", "::slotted(*)::checkmark", "::part(item)::checkmark",
            "::picker(select)::before", "::picker(select)::placeholder", "::picker(select)::picker(SELECT)"] {
            assert!(crate::parse_selector_str(selector).is_ok(), "{selector}");
        }
        for selector in ["::checkmark::before", "::checkmark::checkmark", "::picker(button)", "::before::picker(select)"] {
            assert!(crate::parse_selector_str(selector).is_err(), "{selector}");
        }
    }

    #[test]
    fn base_controls_use_inherited_ink_and_fonts_below_author_styles() {
        let engine = StyleEngine::new();
        let parent = style(&engine, "div", "font: italic bold 20px monospace; color: green; field-sizing: content");
        let control = |tag, css| engine.compute_style(El(tag), Some(&parent), &parse_inline_style(css), Default::default());
        assert_eq!(read(&parent, "appearance"), "none");
        assert_eq!(read(&parent, "field-sizing"), "content");
        assert_eq!(read(&control("button", "appearance: bogus"), "appearance"), "auto");
        let field = control("input", "appearance: base");
        for prop in ["font-size", "font-family", "font-weight", "font-style", "color"] {
            assert_eq!(read(&field, prop), read(&parent, prop), "{prop}");
        }
        assert_eq!(read(&field, "field-sizing"), "fixed");
        assert_eq!(read(&field, "box-sizing"), "border-box");
        assert_eq!(read(&field, "cursor"), "text");
        assert_eq!(read(&field, "background-color"), "rgba(0, 0, 0, 0)");
        assert!(field.box_style.paint.appearance_none);
        let file_button = engine.compute_pseudo_style(El("input"), crate::PseudoElement::FileSelectorButton, &field, Default::default()).unwrap();
        assert_eq!(read(&file_button, "box-sizing"), "border-box");
        assert_eq!(read(&file_button, "display"), "inline-flex");
        let button = control("button", "color: blue; --look: base; appearance: var(--look); padding: 3px");
        assert_eq!(read(&button, "appearance"), "base");
        assert_eq!(read(&button, "display"), "inline-flex");
        assert_eq!(read(&button, "cursor"), "default");
        assert_eq!(read(&button, "color"), "rgb(0, 0, 255)");
        assert_eq!(read(&button, "padding-left"), "3px");
    }

    #[test]
    fn ua_form_controls_border_box_and_textarea_wrap() {
        let engine = StyleEngine::new();
        let root = engine.compute_style(WithAttr("html", None), None, &[], Default::default());
        let control = |tag, ty: Option<&'static str>, css: &str| {
            engine.compute_style(WithAttr(tag, ty.map(|v| ("type", v))), Some(&root), &parse_inline_style(css), Default::default())
        };
        for (tag, ty, expected) in [("button", None, "border-box"), ("select", None, "border-box"),
            ("input", Some("submit"), "border-box"), ("input", Some("text"), "content-box")] {
            assert_eq!(read(&control(tag, ty, ""), "box-sizing"), expected, "{tag} {ty:?}");
        }
        for tag in ["input", "select", "textarea"] {
            let vertical = control(tag, None, "writing-mode:vertical-rl");
            assert_eq!(read(&vertical, "padding-left"), "1px");
            assert_eq!(read(&vertical, "padding-top"), "2px");
        }
        for (tag, inline) in [("progress", "100px"), ("meter", "50px")] {
            let vertical = control(tag, None, "writing-mode:vertical-rl;font-size:10px");
            assert_eq!(read(&vertical, "display"), "inline-block");
            assert_eq!(read(&vertical, "width"), "10px");
            assert_eq!(read(&vertical, "height"), inline);
            assert_eq!(read(&control(tag, None, "width:41px"), "width"), "41px");
        }
        let image = control("input", Some("ImAgE"), "");
        for side in ["top", "right", "bottom", "left"] {
            assert_eq!(read(&image, &format!("padding-{side}")), "0px");
            assert_eq!(read(&image, &format!("border-{side}-width")), "0px");
        }
        assert_eq!(read(&image, "cursor"), "pointer");
        assert_eq!(read(&control("input", Some("image"), "padding:3px"), "padding-left"), "3px");
        assert_eq!(read(&control("textarea", None, ""), "overflow-wrap"), "break-word");
        assert_eq!(read(&control("button", None, "box-sizing:content-box"), "box-sizing"), "content-box");
        assert_eq!(read(&control("button", None, ""), "align-content"), "safe center");
    }

    #[test]
    fn ua_dir_rtl_ltr_bdo_bdi_defaults() {
        let engine = StyleEngine::new();
        let root = engine.compute_style(WithAttr("html", None), None, &[], Default::default());
        let bidi = |tag, dir: Option<&'static str>, css: &str| {
            let s = engine.compute_style(WithAttr(tag, dir.map(|v| ("dir", v))), Some(&root), &parse_inline_style(css), Default::default());
            (read(&s, "direction"), read(&s, "unicode-bidi"))
        };
        let pair = |d: &str, b: &str| (d.to_owned(), b.to_owned());
        assert_eq!(bidi("div", None, ""), pair("ltr", "normal"), "no dir attribute");
        assert_eq!(bidi("div", Some("RTL"), ""), pair("rtl", "isolate"), "dir=rtl matches case-insensitively");
        assert_eq!(bidi("p", Some("ltr"), ""), pair("ltr", "isolate"), "dir=ltr isolates");
        assert_eq!(bidi("span", Some("auto"), ""), pair("ltr", "isolate"), "dir=auto without text resolves left to right");
        assert_eq!(bidi("pre", Some("auto"), ""), pair("ltr", "plaintext"), "pre[dir=auto] resolves each paragraph");
        assert_eq!(bidi("div", Some("sideways"), ""), pair("ltr", "normal"), "an unknown dir value is ignored");
        assert_eq!(bidi("bdi", None, ""), pair("ltr", "isolate"), "bdi isolates");
        assert_eq!(bidi("bdo", None, ""), pair("ltr", "isolate-override"), "bdo overrides");
        assert_eq!(bidi("bdo", Some("rtl"), ""), pair("rtl", "isolate-override"), "bdo[dir=rtl] keeps the override");
        assert_eq!(bidi("div", Some("rtl"), "direction: ltr; unicode-bidi: normal"), pair("ltr", "normal"), "author styles win");
        assert_eq!(read(&style(&engine, "img", ""), "overflow-x"), "visible", "a sourceless image can show fallback text");
    }

    #[test]
    fn overflow_clip_pairs_with_scroll_without_coercion() {
        let engine = StyleEngine::new();
        let pair = |css: &str| {
            let s = style(&engine, "div", css);
            (read(&s, "overflow-x"), read(&s, "overflow-y"))
        };
        // CSSWG #5572: `clip` stays `clip` beside a scroller; only `visible` becomes `auto`.
        assert_eq!(pair("overflow-x: clip; overflow-y: scroll"), ("clip".into(), "scroll".into()));
        assert_eq!(pair("overflow-x: auto; overflow-y: clip"), ("auto".into(), "clip".into()));
        assert_eq!(pair("overflow-x: visible; overflow-y: hidden"), ("auto".into(), "hidden".into()));
        assert_eq!(pair("overflow: clip visible"), ("clip".into(), "visible".into()));
    }

    #[test]
    fn currentcolor_gradient_defers_across_inherit() {
        let engine = StyleEngine::new();
        let root = engine.compute_style(El("html"), None, &[], Default::default());
        let parent = engine.compute_style(El("div"), Some(&root),
            &parse_inline_style("color: red; background-image: linear-gradient(currentcolor, blue)"), Default::default());
        assert_eq!(read(&parent, "background-image"), "linear-gradient(rgb(255, 0, 0), rgb(0, 0, 255))");
        let child = engine.compute_style(El("p"), Some(&parent),
            &parse_inline_style("color: green; background-image: inherit"), Default::default());
        assert_eq!(read(&child, "background-image"), "linear-gradient(rgb(0, 128, 0), rgb(0, 0, 255))",
            "an inherited currentcolor stop takes the child's own color");
        let plain = engine.compute_style(El("p"), Some(&parent), &parse_inline_style("color: green"), Default::default());
        assert_eq!(read(&plain, "background-image"), "none", "background-image does not inherit by default");
    }

    #[test]
    fn fieldset_spacing_follows_its_writing_mode() {
        let s = style(&StyleEngine::new(), "fieldset", "font-size:20px; writing-mode:vertical-rl");
        assert_eq!(read(&s, "margin-left"), "0px");
        assert_eq!(read(&s, "margin-top"), "2px");
        assert_eq!(read(&s, "padding-top"), "15px");
        assert_eq!(read(&s, "padding-right"), "7px");
        assert_eq!(read(&s, "padding-left"), "12.5px");
    }

    #[test]
    fn metric_overrides_follow_face_width_and_adjust_only_the_used_size() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@font-face { font-family: Test; src: local(Ahem); font-stretch: condensed;
                size-adjust: 200%; size-adjust: -10%; ascent-override: 50%; descent-override: 25%; line-gap-override: 10% }
             @font-face { font-family: Test; src: local(Ahem); font-width: normal expanded }"));
        let test = |width| style(&engine, "p", &format!("font: 20px Test; font-width: {width}; width: 1em"));
        let narrow = test("90%");
        assert_eq!(narrow.inherited.font().size_px, 40.);
        assert_eq!(read(&narrow, "font-size"), "20px");
        assert_eq!(read(&narrow, "width"), "20px");
        let metrics = narrow.inherited.ext.as_ref().unwrap().font_metrics.as_ref().unwrap();
        let m = metrics.apply(40., makepad_web_types::FontMetrics { ascent: 32., descent: 8., line_height: 40. });
        assert_eq!((m.ascent, m.descent, m.line_height), (20., 10., 34.));
        assert_eq!(test("normal").inherited.font().size_px, 20.);
    }

    #[test]
    fn adjusted_faces_distinguish_italic_from_oblique() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "@font-face { font-family: A; src: local(Ahem) }
             @font-face { font-family: A; font-style: italic; src: local(Ahem); size-adjust: 50% }
             @font-face { font-family: B; src: local(Ahem) }
             @font-face { font-family: B; font-style: oblique; src: local(Ahem); size-adjust: 75% }"));
        let size = |font| style(&engine, "span", &format!("font: {font}")).inherited.font().size_px;
        assert_eq!(size("italic 20px A"), 10.);
        assert_eq!(size("oblique 20px A"), 20.);
        assert_eq!(size("oblique 15deg 20px B"), 15.);
        assert_eq!(size("italic 20px B"), 15.);
    }

    #[test]
    fn named_highlights_are_case_sensitive_and_resolve_each_range() {
        for invalid in ["::highlight(*)", "::highlight(x):hover", "::highlight(initial)", "::highlight(a b)"] {
            assert!(crate::parse_selector_str(invalid).is_err(), "{invalid}");
        }
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            r"p::highlight(foo) { color: lime; background: green; font-size: 4px; display: block;
                animation: pulse 2s linear; animation-delay: calc(100ms * range-index());
                transition: color 3s ease-in 500ms; opacity: .25 }
              p::highlight(Foo) { color: blue }
              p::highlight(\*) { opacity: 1 }"));
        let p = style(&engine, "p", "font-size: 20px");
        let highlight = |name, index| engine.compute_highlight_style(El("p"), name, index, &p, Default::default()).unwrap();
        let foo = highlight("foo", 1);
        assert_eq!(read(&foo, "color"), "rgb(0, 255, 0)");
        assert_eq!(read(&foo, "background-color"), "rgb(0, 128, 0)");
        assert_eq!(read(&foo, "font-size"), "20px");
        assert_eq!(read(&foo, "display"), "inline");
        assert_eq!(read(&foo, "opacity"), "0.25");
        assert_eq!(read(&foo, "animation-name"), "pulse");
        assert_eq!(read(&foo, "animation-delay"), "0.1s");
        assert_eq!(read(&highlight("foo", 2), "animation-delay"), "0.2s");
        assert_eq!(read(&foo, "transition-delay"), "0.5s");
        assert_eq!(read(&highlight("Foo", 1), "color"), "rgb(0, 0, 255)");
        assert_eq!(read(&highlight("Foo", 1), "opacity"), "auto");
        assert_eq!(read(&highlight("*", 1), "opacity"), "1");
        assert!(engine.compute_highlight_style(El("p"), "bar", 1, &p, Default::default()).is_none());
    }

    #[test]
    fn range_index_is_a_unitless_function_with_no_arguments() {
        let delay = |s: &str| crate::get_inline_property(&format!("animation-delay: {s}"), "animation-delay");
        assert_eq!(delay("calc(100ms * RANGE-INDEX( ))"), "calc(0.1s * range-index())");
        assert_eq!(delay("calc(100ms * (-1 + range-index()))"), "calc(0.1s * (-1 + range-index()))");
        for bad in ["range-index()", "calc(100ms * range-index(1))", "calc(range-index() + 1s)"] {
            assert_eq!(delay(bad), "", "{bad}");
        }
    }

    #[test]
    fn line_and_highlight_inheritance_use_distinct_parents() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "p::first-line { color:green; font-size:2em }
             p::first-letter { color:inherit; font-size:1.5em }
             p::selection { color:blue; font-size:32px; line-height:50px; text-decoration-thickness:1em }"));
        let block = style(&engine, "p", "font-size:10px; line-height:14px");
        let letter = block.box_style.first_letter.as_ref().unwrap();
        assert_eq!(read(letter, "color"), "rgb(0, 128, 0)");
        assert_eq!(read(letter, "font-size"), "30px");
        let sel = engine.compute_pseudo_style(El("p"), crate::PseudoElement::Selection, &block, Default::default()).unwrap();
        assert_eq!(read(&sel, "font-size"), "10px");
        assert_eq!(read(&sel, "line-height"), "14px");
        assert_eq!(read(&sel, "color"), "rgb(0, 0, 255)");
        assert_eq!(read(&sel, "text-decoration-thickness"), "10px");
    }

    #[test]
    fn marker_display_follows_the_items_list_position() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "li::marker { display:none; float:left; position:absolute; list-style:inside decimal; color:red }"));
        for (css, display) in [("", "inline-block"), ("list-style-position:inside", "inline")] {
            let item = style(&engine, "li", css);
            let marker = engine.compute_list_marker_style(El("li"), &item, Default::default()).unwrap();
            assert_eq!(read(&marker, "display"), display);
            assert_eq!(read(&marker, "position"), "static");
            assert_eq!(read(&marker, "float"), "none");
            assert_eq!(read(&marker, "list-style-type"), "disc");
            let position = read(&item, "list-style-position");
            assert_eq!(read(&item, "list-style"), position);
            assert_eq!(read(&marker, "list-style"), format!("{position} none disc"));
            assert_eq!(read(&marker, "color"), "rgb(255, 0, 0)");
        }
    }

    #[test]
    fn line_and_letter_filter_box_properties_after_substitution() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "p::first-line, p::first-letter { --pad: 6px; padding:var(--pad); border:2px solid;
              color:red; position: absolute; word-break:break-all; animation-name: pulse }"));
        let block = style(&engine, "p", "word-break: keep-all");
        let line = block.box_style.ext.as_ref().unwrap().first_line.as_ref().unwrap();
        let letter = block.box_style.first_letter.as_ref().unwrap();
        for pseudo in [line, letter] {
            assert_eq!(read(pseudo, "color"), "rgb(255, 0, 0)");
            assert_eq!(read(pseudo, "position"), "static");
            assert_eq!(read(pseudo, "word-break"), "keep-all");
            assert_eq!(read(pseudo, "animation-name"), "pulse");
        }
        assert_eq!(read(line, "padding-left"), "0px");
        assert_eq!(read(line, "border-top-width"), "0px");
        assert_eq!(read(letter, "padding-left"), "6px");
        assert_eq!(read(letter, "border-top-width"), "2px");
    }

    #[test]
    fn control_keywords_compute_independently_of_the_native_face() {
        let engine = StyleEngine::new();
        for keyword in ["button", "textfield", "menulist-button", "checkbox"] {
            let field = style(&engine, "input", &format!("appearance:{keyword}"));
            assert_eq!(read(&field, "appearance"), keyword);
            assert!(!field.box_style.paint.appearance_none);
        }
        assert!(crate::validate_declaration("appearance", "push-button").is_none());
        let parent = style(&engine, "div", "resize:both; nav-left:#Next ROOT");
        let child = engine.compute_style(El("div"), Some(&parent), &[], Default::default());
        assert_eq!(read(&parent, "resize"), "both");
        assert_eq!(read(&parent, "nav-left"), "#Next root");
        assert_eq!(read(&child, "resize"), "none");
        assert_eq!(read(&child, "nav-left"), "auto");
        assert!(crate::validate_declaration("resize", "horizontal vertical").is_none());
        assert!(crate::validate_declaration("nav-left", "auto root").is_none());
    }

    #[test]
    fn rolling_back_all_preserves_the_ua_baseline_components() {
        let engine = StyleEngine::new();
        for rollback in ["all:revert", "all:revert-layer"] {
            assert_eq!(read(&style(&engine, "sub", rollback), "baseline-shift"), "sub");
            assert_eq!(read(&style(&engine, "tbody", rollback), "alignment-baseline"), "middle");
        }
    }

    #[test]
    fn computed_background_shorthand_serializes_whole_layers() {
        let engine = StyleEngine::new();
        let background = |css| read(&style(&engine, "div", css), "background");
        assert_eq!(background("background:blue"),
            "rgb(0, 0, 255) none repeat scroll 0% 0% / auto padding-box border-box");
        assert_eq!(background("background:none fixed, red none no-repeat 50% 20% / cover content-box"),
            "none repeat fixed 0% 0% / auto padding-box border-box, rgb(255, 0, 0) none no-repeat scroll 50% 20% / cover content-box content-box");
        assert_eq!(background("background-repeat:repeat, no-repeat"), "");
    }

    #[test]
    fn computed_currentcolor_survives_inheritance_and_ui_color_resets() {
        use crate::PropId;
        let engine = StyleEngine::new();
        let parent = style(&engine, "div", "color: red; accent-color:currentcolor; caret-color:currentcolor; background-color:currentcolor");
        let child = |s| engine.compute_style(El("div"), Some(&parent), &parse_inline_style(s), Default::default());
        let own = child("color:blue; background-color:inherit; fill-color:currentcolor; flood-color:currentcolor; stop-color:red");
        for id in [PropId::AccentColor, PropId::CaretColor, PropId::BackgroundColor, PropId::FillColor, PropId::FloodColor] {
            assert!(own.is_current_color(id), "{id:?}");
            assert_eq!(read(&own, id.name()), "rgb(0, 0, 255)", "{id:?}");
        }
        assert!(!own.is_current_color(PropId::StopColor));
        let reset = child("color:blue; accent-color:initial; caret-color:red");
        assert!(!reset.is_current_color(PropId::AccentColor));
        assert!(!reset.is_current_color(PropId::CaretColor));
        assert_eq!(read(&reset, "accent-color"), "auto");
        assert_eq!(read(&reset, "caret-color"), "rgb(255, 0, 0)");
    }

    #[test]
    fn accent_keywords_use_the_element_except_in_accent_color_itself() {
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet(
            "p { background: AccentColor; border-color: AccentColorText }"));
        let parent = style(&engine, "div", "color:green; accent-color:navy");
        let child = |s| engine.compute_style(El("p"), Some(&parent), &parse_inline_style(s), Default::default());
        let own = child("color: AccentColorText; accent-color:white");
        assert_eq!(read(&own, "color"), "rgb(0, 0, 0)");
        assert_eq!(read(&own, "background-color"), "rgb(255, 255, 255)");
        let inherited = child("accent-color:AccentColor");
        assert_eq!(read(&inherited, "background-color"), "rgb(0, 0, 128)");
        assert_eq!(read(&inherited, "border-top-color"), "rgb(255, 255, 255)");
        let cyclic = child("accent-color:currentcolor; color:AccentColor");
        assert_eq!(read(&cyclic, "color"), "rgb(0, 128, 0)");
        let current = child("accent-color:currentcolor; color:red");
        assert_eq!(read(&current, "background-color"), "rgb(255, 0, 0)");
        let system = style(&engine, "p", "accent-color:AccentColor");
        assert_eq!(read(&system, "border-top-color"), read(&style(&engine, "p", ""), "border-top-color"));
    }

    #[test]
    fn outline_keywords_resolve_after_style_and_width() {
        let engine = StyleEngine::new();
        let parent = style(&engine, "div", "outline-offset:inset; outline:5px auto; outline-color:auto");
        assert_eq!(read(&parent, "outline-color"), "auto");
        assert_eq!(read(&parent, "outline-offset"), "inset");
        assert_eq!(parent.box_style.paint.outline_offset, -5.0);
        let child = engine.compute_style(El("div"), Some(&parent), &parse_inline_style(
            "color:red; outline:solid 2px; outline-offset:inherit; outline-color:auto"), Default::default());
        assert_eq!(child.box_style.paint.outline_offset, -2.0);
        assert_eq!(read(&child, "outline-color"), "rgb(255, 0, 0)");
        let reset = style(&engine, "div", "outline:solid; outline-width:calc(1px - 2px); outline-offset:inset; outline-offset:4px");
        assert_eq!(read(&reset, "outline-width"), "0px");
        assert_eq!(read(&reset, "outline-offset"), "4px");
        assert!(crate::validate_declaration("outline-width", "-1px").is_none());
        assert!(crate::validate_declaration("outline", "solid invert").is_none());
        assert_eq!(crate::get_inline_property("outline: auto dashed", "outline"), "dashed auto");
        assert_eq!(crate::get_inline_property("outline: dashed auto", "outline-color"), "auto");
    }

    #[test]
    fn first_line_rules_fill_the_style_ext_seam() {
        let line = |s: &ComputedStyle| s.box_style.ext.as_ref().and_then(|e| e.first_line.clone());
        assert!(line(&style(&StyleEngine::new(), "p", "")).is_none(), "no ::first-line rule, no style");
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(crate::parse_stylesheet("p::first-line { color: red }"));
        let p = style(&engine, "p", "color: green");
        assert_eq!(read(&p, "color"), "rgb(0, 128, 0)", "the element keeps its own colour");
        let first = line(&p).expect("a matched ::first-line style");
        assert_eq!(read(&first, "color"), "rgb(255, 0, 0)", "the ::first-line rule applies to the line");
        assert!(line(&style(&engine, "div", "")).is_none(), "an unmatched element gets no line style");
    }
}
