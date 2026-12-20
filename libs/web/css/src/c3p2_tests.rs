#![forbid(unsafe_code)]

use crate::ua::tests::{read, El};
use crate::*;

fn engine(css: &str) -> StyleEngine {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(css));
    engine
}

fn element(engine: &StyleEngine, tag: &'static str, inline: &str) -> ComputedStyle {
    engine.compute_style(El(tag), None, &parse_inline_style(inline), Default::default())
}

#[test]
fn c3p2_url_image_set_keeps_modifiers() {
    let style = r#"background-image: image-set(url("a.png" referrer-policy(no-referrer) cross-origin(anonymous)) 1x)"#;
    let url = r#"url("a.png" cross-origin(anonymous) referrer-policy(no-referrer))"#;
    assert_eq!(get_inline_property(style, "background-image"), format!("image-set({url} 1x)"));
    assert_eq!(read(&element(&StyleEngine::new(), "div", style), "background-image"), format!("image-set({url} 1dppx)"));
    assert_eq!(get_inline_property("background-image:image-set(url(a.png) 1x)", "background-image"), r#"image-set(url("a.png") 1x)"#);
}

#[test]
fn c3p2_url_filter_keeps_modifiers() {
    let style = r#"filter:url("f.svg#a" integrity("x") cross-origin(anonymous)) blur(2px)"#;
    let e = StyleEngine::new();
    assert_eq!(read(&element(&e, "div", style), "filter"), r#"url("f.svg#a" cross-origin(anonymous) integrity("x")) blur(2px)"#);
    assert_eq!(read(&element(&e, "div", "filter:url(#a)"), "filter"), r##"url("#a")"##);
}

#[test]
fn c3p2_scope_document_root_is_virtual() {
    let e = engine("@scope { :scope{z-index:1} > html{order:1} > body{order:2} body{width:3px} } @scope { z-index:4 }");
    let html = element(&e, "html", "");
    let body = element(&e, "body", "");
    assert_eq!(read(&html, "order"), "1");
    assert_eq!(read(&html, "z-index"), "auto");
    assert_eq!(read(&body, "order"), "0");
    assert_eq!(read(&body, "width"), "3px");
    assert_eq!(read(&body, "z-index"), "auto");
}

#[test]
fn c3p2_scope_virtual_root_proximity_and_nesting() {
    let e = engine("@scope (html){body{order:2}} @scope{body{order:3}} @scope{@scope(body){:scope{z-index:5}}}");
    let body = element(&e, "body", "");
    assert_eq!(read(&body, "order"), "2");
    assert_eq!(read(&body, "z-index"), "5");
}

#[test]
fn c3p2_top_level_parent_selector() {
    let e = engine("& { order:3 } & > body { z-index:7 }");
    assert_eq!(read(&element(&e, "html", ""), "order"), "3");
    assert_eq!(read(&element(&e, "body", ""), "z-index"), "7");
}

#[test]
fn c3p2_keyframe_random_item() {
    let e = engine("@keyframes choose {from { color:random-item(fixed 0, red, blue) }}");
    let base = element(&e, "div", "");
    let frame = &e.keyframes("choose").unwrap().keyframes[0];
    let (style, props) = e.compute_keyframe_style(&base, None, &frame.declarations, Default::default());
    assert!(props.contains(&PropId::Color));
    assert_eq!(read(&style, "color"), "rgb(255, 0, 0)");
}

#[test]
fn c3p2_font_unit_ranges_and_parent_size() {
    fn face(name: &str, ranges: &[(u32,u32)], ratio: f32) -> FaceUnitEntry {
        FaceUnitEntry { family_lower: name.into(), weight_min: 400, weight_max: 400, italic: false,
            unicode_ranges: ranges.to_vec(), metrics: Some(FaceUnitMetrics { zero_h: Some(ratio), water_h: Some(ratio),
                x_height: Some(ratio), ..Default::default() }) }
    }
    let mut e = StyleEngine::new();
    e.set_font_unit_table(vec![face("f", &[(0x6c34,0x6c34)], 0.75), face("f", &[(0,127)], 0.25),
        face("digits", &[(0,127)], 0.125)].into());
    let parent = element(&e, "html", "font:80px F;width:1ch;height:1ic");
    assert_eq!(read(&parent, "width"), "20px");
    assert_eq!(read(&parent, "height"), "60px");
    let child = e.compute_style(El("div"), Some(&parent), &parse_inline_style("font:2ch digits,F;width:1ch;height:1ic"), Default::default());
    assert_eq!(read(&child, "font-size"), "40px");
    assert_eq!(read(&child, "width"), "5px");
    assert_eq!(read(&child, "height"), "30px");
}

#[test]
fn c3p2_container_size_query_tree_counts() {
    let e = engine("@container (width = calc(200px * sibling-count())) { body { order:2 } }
        @container (width = calc(100px * sibling-index())) { body { height:1px } }
        @container (width = calc(400px * sibling-index())) { body { z-index:1 } }
        @media (width = calc(400px * sibling-index())) { body { width:3px } }");
    let check = |tree| {
        let entries = [ContainerEntry { tree, names: vec![], kind: ContainerType::Size, size: Some(makepad_web_types::Size::new(400.,10.)), ..Default::default() }];
        e.compute_style_scoped_cq(El("body"), None, &[], ViewportCtx {width:400., ..Default::default()},
            None, Default::default(), ContainerScope { ancestors: &entries })
    };
    let second = check(Some(TreeCountCtx { element_key: None, sibling_index:2, sibling_count:2 }));
    assert_eq!(read(&second, "order"), "2");
    assert_eq!(read(&second, "height"), "auto");
    assert_eq!(read(&second, "z-index"), "auto");
    assert_eq!(read(&check(None), "z-index"), "1");
    assert_eq!(read(&check(None), "width"), "auto");
}

#[test]
fn c3p2_style_query_container_sibling_index() {
    #[derive(Clone, Copy)]
    struct Sibling(bool);
    impl SelectorElement for Sibling {
        fn local_name(&self) -> &str { "div" }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, _: &str) -> Option<&str> { None }
        fn parent_element(self) -> Option<Self> { None }
        fn prev_element_sibling(self) -> Option<Self> { self.0.then_some(Self(false)) }
        fn next_element_sibling(self) -> Option<Self> { (!self.0).then_some(Self(true)) }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { false }
        fn pseudo_state(self) -> PseudoState { Default::default() }
    }
    let e = engine("@property --length { syntax:'<length>'; inherits:true; initial-value:0px }");
    let parent = element(&e, "div", "--length:200px");
    let matches = |n| crate::container::eval_style_query(&tokenize(&format!("style(--length:calc({n}px * sibling-index()))")),
        |_| None, Some(crate::TreeCountCtx::for_element(Sibling(true))), &parent, e.registry(), Default::default());
    assert!(matches(100));
    assert!(!matches(300));
}

#[test]
fn c3p2_unloaded_font_falls_through_per_glyph_and_weight() {
    let absent = FaceUnitEntry { family_lower: "one".into(), weight_min: 900, weight_max: 900,
        italic: false, unicode_ranges: vec![], metrics: None };
    let loaded = FaceUnitMetrics { x_height: Some(0.8), zero_h: Some(0.25), ..Default::default() };
    let faces = [FaceUnitEntry { weight_min: 400, weight_max: 400, metrics: Some(loaded), ..absent.clone() },
        absent.clone(), FaceUnitEntry { family_lower: "two".into(), metrics: Some(loaded), ..absent }];
    let ratios = |families: &[&str]| font_units::resolve(&faces, &families.iter().map(|&f| std::sync::Arc::from(f)).collect::<Vec<_>>(),
        900, false, false, "mixed").unwrap();
    assert_eq!(ratios(&["one", "serif"]).ex, None);
    assert_eq!(ratios(&["one", "two"]).ch, Some(0.25));
    assert_eq!(ratios(&["serif", "two"]).ch, None);
}

#[test]
fn c3p2_fractional_font_weight_cascade_and_animation() {
    let e = StyleEngine::new();
    let a = element(&e, "div", "font-weight:185.5");
    let b = element(&e, "div", "font-weight:299.5");
    let mut mid = a.clone();
    interpolate_property(PropId::FontWeight, &a, &b, 0.5, &mut mid);
    assert_eq!(read(&mid, "font-weight"), "242.5");
    let child = e.compute_style(El("div"), Some(&mid), &parse_inline_style("font-weight:400"), Default::default());
    assert_eq!(read(&child, "font-weight"), "400");
}

#[test]
fn c3p2_part_selector_parse() {
    let list = parse_selector_str("#h::part(a b):hover::before").unwrap();
    let selector = &list.selectors[0];
    let part = selector.part.as_ref().unwrap();
    assert_eq!(part.names, ["a", "b"]);
    assert_eq!(part.state, [selector::SimpleSelector::Pseudo(selector::PseudoClass::Hover)]);
    assert_eq!(selector.pseudo_element, Some(PseudoElement::Before));
    assert_eq!(selector.specificity, selector::Specificity(1, 1, 2));
    assert_eq!(StyleEngine::format_selector(selector), "#h::part(a b):hover::before");
    for invalid in ["::part()", "::part(a,b)", "::part(1)", "::part(a/**/b)", "::part(a)::part(b)", "::part(a).c",
        "::part(a):first-child", "::slotted(i)::part(a)", "::part(a):is(:nth-child(2))"] {
        assert!(parse_selector_str(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn c3p2_raw_specified_text() {
    let css = "--v: a  b; --w: a b; color: var(--p)  /* c */ var(--p)";
    assert_eq!(crate::get_inline_property("color:/*edge*/ var(--a)  /*inside*/ var(--b) /*end*/", "color"),
        "var(--a)  /*inside*/ var(--b)");
    let parsed = crate::parse_inline_style(css);
    assert_eq!(parsed[0].raw.as_deref(), Some("a  b"));
    assert!(parsed[1].raw.is_none());
    for (name, value) in [("--v", "a  b"), ("--w", "a b"), ("color", "var(--p)  /* c */ var(--p)")] {
        assert_eq!(crate::get_inline_property(css, name), value);
    }
    let rules = crate::parser::cssom_rules("@media all { .é {--x:/*edge*/a\r\n b/*end*/ !important} }",
        crate::parser::RuleContext::Sheet, false);
    let body = rules[0].children[0].body.as_deref().unwrap();
    assert_eq!(crate::get_inline_property(body, "--x"), "a\r\n b");
}

#[test]
fn computed_custom_values_preserve_interior_comments_and_string_quotes() {
    let engine = StyleEngine::new();
    let style = |parent: Option<&ComputedStyle>, css| {
        engine.compute_style(El("div"), parent, &crate::parse_inline_style(css), Default::default())
    };
    let a = style(None, "--x: /*edge*/one/*inner*/two/*edge*/; --q:'/* open '; --y:var(--q)end; --z:var(--x)var(--q)");
    assert_eq!(read(&a, "--x"), "one/*inner*/two");
    assert_eq!(read(&a, "--y"), "'/* open 'end");
    assert_eq!(read(&a, "--z"), "one/*inner*/two'/* open '");
    let b = style(Some(&a), "--n:var(--x)three; --q:\"/* open \"; --r:var(--q); --w:8px/*gap*/solid; border:var(--w)");
    assert_eq!(read(&b, "--n"), "one/*inner*/two/**/three");
    assert_eq!(read(&b, "--r"), "\"/* open \"");
    assert_eq!(read(&b, "border-top-width"), "8px");
}

#[test]
fn c3p2_dynamic_container_flag_and_font_unit_index() {
    let mut static_engine = StyleEngine::new();
    static_engine.add_author_stylesheet(parse_stylesheet("@container (width > 100px) { div { color: green } }"));
    assert!(!static_engine.has_dynamic_container_queries());
    assert!(!static_engine.has_font_units());
    let mut dyn_engine = StyleEngine::new();
    dyn_engine.add_author_stylesheet(parse_stylesheet("@container (width = calc(100px * sibling-index())) { div { color: green } }"));
    assert!(dyn_engine.has_dynamic_container_queries());
}
