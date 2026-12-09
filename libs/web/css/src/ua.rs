#![forbid(unsafe_code)]
//! The built-in HTML user-agent style sheet.

use std::sync::OnceLock;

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

pub const UA_STYLESHEET: &str = r#"
html { color: canvastext }
html, body, address, blockquote, center, div, figure, figcaption, footer, form,
header, hr, legend, listing, main, p, plaintext, pre, xmp, article, aside, h1,
h2, h3, h4, h5, h6, hgroup, nav, section, details, summary, dialog, fieldset,
ol, ul, menu, dir, dl, dt, dd, optgroup, option, search { display: block }

head, link, meta, script, style, title, template, base, noscript, area,
datalist, param, source, track, [hidden], input[type=hidden i],
dialog:not([open]) { display: none }

body { margin: 8px }
p, dl { margin: 1em 0 }
blockquote, figure { margin: 1em 40px }
h1 { font-size: 2em; margin: 0.67em 0; font-weight: bold }
h2 { font-size: 1.5em; margin: 0.83em 0; font-weight: bold }
h3 { font-size: 1.17em; margin: 1em 0; font-weight: bold }
h4 { margin: 1.33em 0; font-weight: bold }
h5 { font-size: 0.83em; margin: 1.67em 0; font-weight: bold }
h6 { font-size: 0.67em; margin: 2.33em 0; font-weight: bold }

ol, ul, menu { counter-reset: list-item }
ul, ol, menu, dir { margin: 1em 0; padding-left: 40px }
ul, menu, dir { list-style-type: disc }
ol { list-style-type: decimal }
ul ul, ol ul { list-style-type: circle }
ul ul ul, ul ol ul, ol ul ul, ol ol ul { list-style-type: square }
ul ul, ul ol, ol ul, ol ol { margin-top: 0; margin-bottom: 0 }
li { display: list-item }
dd { margin-left: 40px }

pre, listing, xmp, plaintext { white-space: pre; font-family: monospace; margin: 1em 0 }
textarea { white-space: pre-wrap; font-family: monospace }
code, kbd, samp, tt { font-family: monospace }
pre, code, kbd, samp, tt { text-autospace: no-autospace }
nobr { white-space: nowrap }
b, strong, th { font-weight: bold }
i, em, cite, var, dfn, address { font-style: italic }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
abbr[title] { text-decoration: underline }
small { font-size: smaller }
big { font-size: larger }
sub { vertical-align: sub; font-size: smaller }
sup { vertical-align: super; font-size: smaller }
mark { background-color: mark; color: marktext }
center { text-align: center }
q::before { content: "\201C" }
q::after { content: "\201D" }

a:any-link { color: linktext; text-decoration: underline; cursor: pointer }
a:visited { color: visitedtext }

hr { border: 1px solid gray; margin: 0.5em auto; overflow: hidden }

table { display: table; box-sizing: border-box; border-spacing: 2px }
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

input, select, button, textarea {
    display: inline-block; font-size: 13.333px; color: fieldtext; line-height: normal;
    text-align: start; text-transform: none; text-indent: 0; white-space: normal;
    font-weight: normal; font-style: normal; cursor: default
}
textarea { white-space: pre-wrap; overflow-wrap: break-word }
select { box-sizing: border-box }
input, select, textarea { padding: 1px 2px; border: 2px solid buttonborder; background-color: field }
button, input[type=button i], input[type=submit i], input[type=reset i], input[type=color i] {
    padding: 1px 6px; border: 2px solid buttonborder; text-align: center; color: buttontext;
    background-color: buttonface; box-sizing: border-box
}
button { align-content: safe center }
input[type=checkbox i], input[type=radio i] { margin: 3px 3px 3px 4px; padding: 0; border: 0 }
input[type=checkbox i], input[type=radio i], input[type=range i], input[type=file i],
input[type=image i] { background-color: initial }
/* The focus ring, in the colour of the native faces' focus edge. A control drawn with its native
   face shows focus in that face instead (`outline-style: auto`); an author's `outline` wins. */
input:focus-visible, select:focus-visible, textarea:focus-visible, button:focus-visible {
    outline: auto 2px #1a73e8
}
fieldset { margin: 0 2px; border: 2px solid gray; padding: 0.35em 0.75em 0.625em }
/* HTML §15.3.13: the legend's padding is flow-relative, so a vertical fieldset pads its legend
   above and below. */
legend { padding-inline: 2px }
iframe { border: 2px solid gray }
/* CSS Overflow 4 §3.1: replaced elements clip their content to the content box. `img` joins
   once the painter clips a scroll container at its padding box whatever its
   `overflow-clip-margin`: an `img` showing its alt text may scroll. */
video, canvas, iframe, embed, object { overflow: clip; overflow-clip-margin: content-box }
/* HTML §15.3.5: an element with a `dir` attribute takes its directionality as its direction
   (`dir=auto` resolves from its text) and isolates; `bdi` isolates and `bdo` overrides. */
[dir]:dir(ltr), bdi:dir(ltr) { direction: ltr }
[dir]:dir(rtl), bdi:dir(rtl) { direction: rtl }
[dir="ltr" i], [dir="rtl" i], [dir="auto" i], bdi { unicode-bidi: isolate }
bdo, bdo[dir] { unicode-bidi: isolate-override }
/* CSS Position 4 §4: top-layer boxes are fixed and their `overlay` is `auto`. Only a `popover`
   element can be `:popover-open`; naming the attribute keeps the rule out of the universal bucket. */
dialog:modal, [popover]:popover-open { position: fixed; overlay: auto }
slot { display: contents }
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
        assert_eq!(top(Top("dialog", false, false, false)), flow, "a non-modal dialog stays in flow");
        assert_eq!(top(Top("div", true, false, true)), fixed, "[popover]:popover-open");
        assert_eq!(top(Top("div", true, false, false)), flow, "a closed popover stays in flow");
        assert_eq!(top(Top("div", false, true, false)), flow, ":modal alone needs a dialog");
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
        assert_eq!(bidi("div", Some("sideways"), ""), pair("ltr", "normal"), "an unknown dir value is ignored");
        assert_eq!(bidi("bdi", None, ""), pair("ltr", "isolate"), "bdi isolates");
        assert_eq!(bidi("bdo", None, ""), pair("ltr", "isolate-override"), "bdo overrides");
        assert_eq!(bidi("bdo", Some("rtl"), ""), pair("rtl", "isolate-override"), "bdo[dir=rtl] keeps the override");
        assert_eq!(bidi("div", Some("rtl"), "direction: ltr; unicode-bidi: normal"), pair("ltr", "normal"), "author styles win");
        assert_eq!(read(&style(&engine, "img", ""), "overflow-x"), "visible", "img keeps overflow visible for now");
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
