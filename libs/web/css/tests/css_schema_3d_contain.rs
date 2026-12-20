use makepad_web_css::{
    css_property_for_idl, get_inline_property, parse_inline_style, parse_stylesheet,
    serialize_computed_property, validate_declaration, PseudoState, SelectorElement, StyleEngine,
    ViewportCtx,
};

#[derive(Clone, Copy)]
struct Element(&'static str);

impl SelectorElement for Element {
    fn local_name(&self) -> &str { self.0 }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { true }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

#[test]
fn schema_round_trips_and_inherits_on_the_correct_axis() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(
        "table { transform-style: preserve-3d; contain: paint layout inline-size;
                 content-visibility: hidden; caption-side: bottom; }",
    ));
    let parent = engine.compute_style(Element("table"), None, &[], ViewportCtx::default());
    let child = engine.compute_style(Element("caption"), Some(&parent), &[], ViewportCtx::default());
    for (idl, name, declared, inherited) in [
        ("transformStyle", "transform-style", "preserve-3d", "flat"),
        ("contain", "contain", "inline-size layout paint", "none"),
        ("contentVisibility", "content-visibility", "hidden", "visible"),
        ("captionSide", "caption-side", "bottom", "bottom"),
    ] {
        assert_eq!(css_property_for_idl(idl), Some(name));
        let read = |s| serialize_computed_property(s, None, None, Default::default(), name);
        assert_eq!(read(&parent), declared, "{name} on the table");
        assert_eq!(read(&child), inherited, "{name} on the caption");
    }
    assert!(parent.box_style.transform_style_preserve_3d());
    assert!(parent.box_style.skips_contents() && parent.box_style.has_paint_containment());
    assert!(child.inherited.caption_side_bottom());
    assert!(!child.box_style.transform_style_preserve_3d());

    let inline = parse_inline_style("transform-style: inherit; caption-side: initial");
    let reset = engine.compute_style(Element("caption"), Some(&parent), &inline, ViewportCtx::default());
    assert!(reset.box_style.transform_style_preserve_3d());
    assert!(!reset.inherited.caption_side_bottom());
    // The computed value takes the covering shorthand keyword; the specified one does not.
    let engine = StyleEngine::new();
    for (written, computed) in [("style layout paint", "content"), ("paint style size layout", "strict"),
        ("size layout paint", "size layout paint")] {
        let inline = parse_inline_style(&format!("contain: {written}"));
        let style = engine.compute_style(Element("div"), None, &inline, ViewportCtx::default());
        assert_eq!(serialize_computed_property(&style, None, None, Default::default(), "contain"), computed);
    }
    assert_eq!(get_inline_property("contain: style size paint", "contain"), "size style paint");
    for invalid in ["size inline-size", "style style", "strict paint", "none layout", "content none"] {
        assert!(validate_declaration("contain", invalid).is_none(), "{invalid}");
    }
}

#[test]
fn calc_size_preserves_an_independent_percentage_base() {
    use makepad_web_css::{tokenizer::tokenize, values::LengthCtx, CalcSizeBasis, CalcSizeExpr, PropId};
    let parse = |id, source: &str| CalcSizeExpr::parse(id, &tokenize(source), &LengthCtx::default());
    let keyword = |b: &CalcSizeBasis| match b {
        CalcSizeBasis::MinContent => Some(40.0),
        _ => None,
    };
    let calc = parse(PropId::Width, "calc-size(calc-size(min-content, size / 2), size + 10%)").unwrap();
    assert_eq!(calc.resolve(Some(300.0), &keyword), Some(50.0));
    assert_eq!(calc.resolve(None, &keyword), Some(20.0));
    let calc = parse(PropId::Height, "calc-size(25%, max(1em, size) * sign(size))").unwrap();
    assert_eq!(calc.resolve(Some(40.0), &keyword), Some(16.0));
    assert_eq!(calc.resolve(None, &keyword), None);
    assert!(parse(PropId::FlexBasis, "calc-size(content, size)").is_some());
    let tokens = tokenize("calc-size(calc-size(1in, size), 2em + size / 2)");
    assert_eq!(CalcSizeExpr::serialize(PropId::Width, &tokens, None).as_deref(),
        Some("calc-size(calc-size(96px, size), 2em + (0.5 * size))"));
    let ctx = LengthCtx { font_size: 10.0, ..Default::default() };
    assert_eq!(CalcSizeExpr::serialize(PropId::Width, &tokens, Some(&ctx)).as_deref(),
        Some("calc-size(calc-size(96px, size), 20px + (0.5 * size))"));
    for (id, value) in [
        (PropId::Width, "calc-size(content, size)"),
        (PropId::Width, "calc-size(any, sign(size) * 1px)"),
        (PropId::MaxWidth, "calc-size(auto, size)"),
        (PropId::Height, "calc-size(0, 0px)"),
        (PropId::Height, "calc-size(0px, 0)"),
        (PropId::Width, "calc-size(any, 10px trailing)"),
        (PropId::PaddingLeft, "calc-size(any, 10px)"),
    ] {
        assert!(parse(id, value).is_none(), "{id:?} rejects {value}");
    }
}
