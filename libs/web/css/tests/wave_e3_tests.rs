#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, serialize_computed_property, ComputedStyle, PropId, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_types::geom::Size;

#[derive(Clone, Copy)]
struct Div;

impl SelectorElement for Div {
    fn local_name(&self) -> &str { "div" }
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

fn style(engine: &StyleEngine, parent: Option<&ComputedStyle>, css: &str) -> ComputedStyle {
    engine.compute_style(Div, parent, &parse_inline_style(css), ViewportCtx::default())
}

fn read(s: &ComputedStyle, prop: &str) -> String {
    serialize_computed_property(s, None, None, Size::default(), prop)
}

#[test]
fn s1_border_width_inherits_computed_not_used() {
    let e = StyleEngine::new();
    let parent = style(&e, None, "font-size: 10px; border-width: 2em; border-style: none");
    let child = style(&e, Some(&parent), "border-width: inherit; border-style: solid");
    let grandchild = style(&e, Some(&child), "border-width: inherit");
    assert_eq!(read(&parent, "border-top-width"), "0px");
    assert_eq!(child.box_style.border_width.top, 20.0);
    assert_eq!(grandchild.box_style.border_width.top, 0.0);
    assert_eq!(grandchild.box_style.paint.border_width_computed.top, 20.0);

    let (frame, _) = e.compute_keyframe_style(&parent, None, &parse_inline_style("border-top-width: 10px"), ViewportCtx::default());
    let mut mid = parent.clone();
    makepad_web_css::anim::interpolate_property(PropId::BorderTopWidth, &parent, &frame, 0.5, &mut mid);
    assert_eq!(mid.box_style.border_width.top, 0.0, "undrawn animated border");
    assert_eq!(style(&e, Some(&mid), "border: inherit; border-style: solid").box_style.border_width.top, 15.0);
    for declaration in ["dashed", "dashed blue", "10px dashed blue"] {
        let p = style(&e, None, &format!("border: {declaration}"));
        let c = style(&e, Some(&p), "border: inherit");
        assert_eq!(c.box_style.border_width, p.box_style.border_width);
        assert_eq!(c.box_style.paint.border_style, p.box_style.paint.border_style);
        assert_eq!(c.box_style.paint.border_color, p.box_style.paint.border_color);
    }
}

#[test]
fn s1_outline_width_inherits_computed_not_used() {
    let e = StyleEngine::new();
    let parent = style(&e, None, "outline-width: 20px");
    let child = style(&e, Some(&parent), "outline: solid; outline-width: inherit");
    assert_eq!(read(&parent, "outline-width"), "0px");
    assert_eq!(child.box_style.paint.outline_width, 20.0);
    for declaration in ["dotted", "green dotted 10px", "green 15px dotted"] {
        let p = style(&e, None, &format!("outline: {declaration}"));
        let c = style(&e, Some(&p), "outline: red solid 15px; outline: inherit");
        assert_eq!(c.box_style.paint.outline_width, p.box_style.paint.outline_width);
        assert_eq!(c.box_style.paint.outline_style, p.box_style.paint.outline_style);
        assert_eq!(c.box_style.paint.outline_color, p.box_style.paint.outline_color);
    }
}

#[test]
fn s1_border_color_inherits_currentcolor_keyword() {
    let e = StyleEngine::new();
    let parent = style(&e, None, "color: red; border-right-color: blue; border-left-color: currentcolor");
    let child = style(&e, Some(&parent), "color: green; border-color: inherit");
    let grandchild = style(&e, Some(&child), "all: inherit; color: orange");
    for s in [&child, &grandchild] {
        assert_eq!(s.box_style.paint.border_color[0], s.inherited.color, "initial currentcolor");
        assert_eq!(s.box_style.paint.border_color[3], s.inherited.color, "explicit currentcolor");
        assert_eq!(s.box_style.paint.border_color[1], makepad_web_types::Color::rgb(0, 0, 255));
    }

    let (frame, _) = e.compute_keyframe_style(&parent, None, &parse_inline_style("color: orange"), ViewportCtx::default());
    assert_eq!(frame.box_style.paint.border_color[0], frame.inherited.color, "keyframe preserves computed currentcolor");
    let end = style(&e, None, "border-left-color: blue");
    let mut mid = parent.clone();
    makepad_web_css::anim::interpolate_property(PropId::BorderLeftColor, &parent, &end, 0.5, &mut mid);
    let inherited = style(&e, Some(&mid), "color: lime; border-left-color: inherit");
    assert_eq!(inherited.box_style.paint.border_color[3], makepad_web_types::Color::rgb(128, 0, 128), "animated color inherits as a color");
}

#[test]
fn s2_border_image_longhands_initial_and_noninherited() {
    let e = StyleEngine::new();
    let parent = style(&e, None, "border-image-outset: 2; border-image-repeat: round; border-image-slice: 10%; border-image-width: auto");
    let child = style(&e, Some(&parent), "");
    for (name, value, initial) in [
        ("border-image-outset", "2", "0"), ("border-image-repeat", "round", "stretch"),
        ("border-image-slice", "10%", "100%"), ("border-image-width", "auto", "1"),
    ] {
        assert_eq!(read(&parent, name), value, "{name} on parent");
        assert_eq!(read(&child, name), initial, "{name} on child");
    }
}

#[test]
fn s2_border_image_longhands_parse() {
    for (name, valid, invalid) in [
        ("border-image-slice", ["123", "10% 20 fill"], "-1"),
        ("border-image-width", ["123px", "auto 2"], "-1px"),
        ("border-image-outset", ["1", "1 2px"], "-1"),
        ("border-image-repeat", ["round", "round space"], "round round round"),
    ] {
        for value in valid {
            assert_eq!(makepad_web_css::validate_declaration(name, value).as_deref(), Some(value), "{name}");
        }
        assert!(makepad_web_css::validate_declaration(name, invalid).is_none(), "{name}: {invalid}");
    }
}

#[test]
fn s5_text_combine_upright_parse_compute() {
    let e = StyleEngine::new();
    let name = "text-combine-upright";
    for (input, specified, computed) in [
        ("none", "none", "none"), ("all", "all", "all"), ("DIGITS", "digits", "digits 2"),
        ("digits 3", "digits 3", "digits 3"), ("digits calc(5)", "digits calc(5)", "digits 4"),
        ("digits calc(2.5)", "digits calc(2.5)", "digits 3"),
    ] {
        assert_eq!(makepad_web_css::get_inline_property(&format!("{name}: {input}"), name), specified, "{input}");
        assert_eq!(read(&style(&e, None, &format!("{name}: {input}")), name), computed, "{input}");
    }
    for value in ["digits 1", "digits 5", "all 2"] {
        assert!(makepad_web_css::validate_declaration(name, value).is_none(), "{value}");
    }
}

#[test]
fn s5_text_combine_upright_inherits() {
    let e = StyleEngine::new();
    let parent = style(&e, None, "text-combine-upright: all");
    assert_eq!(read(&style(&e, Some(&parent), ""), "text-combine-upright"), "all");
}

#[test]
fn s4_row_gap_normal_bit_tracks_cascade_and_inherit() {
    let e = StyleEngine::new();
    for (css, normal) in [("", true), ("row-gap: normal", true), ("row-gap: 0px", false), ("row-gap: 10px", false)] {
        let parent = style(&e, None, css);
        assert_eq!(parent.box_style.row_gap_is_normal(), normal, "{css}");
        assert_eq!(style(&e, Some(&parent), "row-gap: inherit").box_style.row_gap_is_normal(), normal, "{css} inherited");
        assert!(style(&e, Some(&parent), "row-gap: initial").box_style.row_gap_is_normal());
    }
    let gaps = style(&e, None, "gap: 0; gap: normal 10px").box_style;
    assert!(gaps.row_gap_is_normal());
    assert!(!gaps.column_gap_is_normal());
}
