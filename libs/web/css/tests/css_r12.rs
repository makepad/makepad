#![forbid(unsafe_code)]
use makepad_web_css::{
    parse_declaration_list, parse_selector_str, parse_stylesheet, tokenize, PseudoState, SelectorElement, StyleEngine,
    ViewportCtx,
};
use makepad_web_types::Color;

/// One element of a shadow tree whose host is a `div#h`, or that host itself.
#[derive(Clone, Copy)]
struct El {
    tag: &'static str,
    part: Option<&'static str>,
    host: bool,
    /// The host as `:host()`'s argument sees it: an ordinary element.
    argument: bool,
}

impl SelectorElement for El {
    fn local_name(&self) -> &str { if self.host { "div" } else { self.tag } }
    fn id(&self) -> Option<&str> { self.host.then_some("h") }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, name: &str) -> Option<&str> { if name == "part" { self.part } else { None } }
    fn parent_element(self) -> Option<Self> { None }
    fn shadow_host_above(self) -> Option<Self> { (!self.host).then_some(El { part: None, host: true, ..self }) }
    fn shadow_host_argument(self) -> Option<Self> {
        (self.host && !self.argument).then_some(El { argument: true, ..self })
    }
    fn matches_shadow_host(&self) -> bool { self.host && !self.argument }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn engine(css: &str) -> StyleEngine {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(css));
    engine
}

#[test]
fn host_part_styles_the_tree_that_declares_it() {
    let engine = engine(":host::part(a) { color: red; } :host(#h)::part(a) { color: lime; } :host(.x)::part(a) { color: blue; }");
    let part = El { tag: "span", part: Some("a b"), host: false, argument: false };
    let color = engine.compute_style(part, None, &[], ViewportCtx::default()).inherited.color;
    assert_eq!(color, Color::rgb(0, 255, 0));
}

#[test]
fn slotted_skips_slots_of_a_shadow_tree() {
    let sheet = parse_stylesheet("::slotted(*) { color: red }");
    let makepad_web_css::CssRule::Style(rule) = &sheet.rules[0] else { panic!("style rule") };
    let selector = &rule.selectors.selectors[0];
    let slot = El { tag: "slot", part: None, host: false, argument: false };
    assert!(!selector.matches_slotted(slot, slot));
    assert!(selector.matches_slotted(El { tag: "span", ..slot }, slot));
}

#[test]
fn negation_about_the_host() {
    let host = El { tag: "div", part: None, host: true, argument: false };
    for (css, matches) in [(":not(div, :not(:host))", true), (":not(div)", false), (":not(div, :host)", false)] {
        let sheet = parse_stylesheet(&format!("{css} {{ top: 0 }}"));
        let makepad_web_css::CssRule::Style(rule) = &sheet.rules[0] else { panic!("style rule") };
        assert_eq!(rule.selectors.selectors[0].matches(host), matches, "{css}");
    }
}

#[test]
fn pseudo_elements_and_classes_after_part() {
    for ok in ["::part(a)::backdrop", "::part(a)::file-selector-button", "::part(a)::highlight(h)",
        "::part(a)::view-transition-group(*)", "::part(a):open", "::part(a):future",
        "::part(a):active-view-transition-type(t)"] {
        assert!(parse_selector_str(ok).is_ok(), "{ok}");
    }
    for bad in ["::part(a)::part(b)", "::part(a):host-context(:hover)", "::part(a)::nothing"] {
        assert!(parse_selector_str(bad).is_err(), "{bad}");
    }
}

#[test]
fn whole_value_block_stays_a_declaration() {
    let names = |css: &str| parse_declaration_list(&tokenize(css)).into_iter().map(|d| d.name).collect::<Vec<_>>();
    assert_eq!(names("color: { var(--x) }; top: 0"), ["color", "top"]);
    let block = "color: rgb(2, 2, 2); color:{var(--x)}; /* Valid */ background-color:rgb(1, 1, 1);";
    assert_eq!(makepad_web_css::get_inline_property(block, "color"), "{var(--x)}");
    let sheet = parse_stylesheet(&format!(".a {{ {block} }}"));
    let makepad_web_css::CssRule::Style(rule) = &sheet.rules[0] else { panic!("style rule") };
    assert_eq!(rule.declarations.len(), 3);
    assert_eq!(names("color: var(--x) { }; top: 0"), ["top"]);
}

#[test]
fn line_clamp_keeps_auto() {
    let style = |css: &str| {
        let decls = parse_declaration_list(&tokenize(css));
        StyleEngine::new().compute_style(El { tag: "div", part: None, host: false, argument: false }, None, &decls, ViewportCtx::default())
    };
    for (css, lines, auto) in [("display: block; line-clamp: 3 auto", Some(3), true),
        ("display: block; line-clamp: 3", Some(3), false), ("display: block; line-clamp: auto", None, true)] {
        let s = style(css);
        assert_eq!(s.box_style.standard_clamp().and_then(|c| c.lines), lines, "{css}");
        assert_eq!(s.box_style.line_clamp_auto(), auto, "{css}");
    }
}
