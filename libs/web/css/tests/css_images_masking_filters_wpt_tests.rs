#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, BackgroundImage, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_types::geom::Size;
use makepad_web_types::Color;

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

fn style(css: &str) -> ComputedStyle {
    StyleEngine::new().compute_style(Div, None, &parse_inline_style(css), ViewportCtx::default())
}

/// The resolved `(offset, color)` stops of a `background-image` gradient on a 100px square.
fn stops(gradient: &str) -> Vec<(f32, Color)> {
    let s = style(&format!("background-image: {gradient}"));
    let BackgroundImage::Gradient(g) = &s.box_style.paint.background_images[0] else { panic!("{gradient} is a gradient") };
    g.resolve(Size::new(100.0, 100.0)).stops.iter().map(|s| (s.offset, s.color)).collect()
}

#[test]
fn a_missing_stop_component_takes_each_neighbour_on_its_own_side() {
    let rgb = Color::rgb;
    assert_eq!(
        stops("linear-gradient(to right in srgb, color(srgb 0.5 0 0), color(srgb none 0.5 0.5), color(srgb 1 1 1))"),
        vec![(0.0, rgb(128, 0, 0)), (0.5, rgb(128, 128, 128)), (0.5, rgb(255, 128, 128)), (1.0, rgb(255, 255, 255))],
    );
    assert_eq!(
        stops("linear-gradient(to right in srgb, rgb(none 255 none), yellow)"),
        vec![(0.0, rgb(255, 255, 0)), (1.0, rgb(255, 255, 0))],
        "the first stop borrows from the only neighbour it has",
    );
}

#[test]
fn an_interpolation_space_keeps_a_stop_hint() {
    let stops = stops("linear-gradient(in oklab, black, 25%, white)");
    let mid = stops.iter().find(|(at, _)| (at - 0.25).abs() < 1e-4).expect("a stop at the hint");
    assert!((120..=135).contains(&mid.1.r), "the hint is the half-way colour: {:?}", mid.1);
}

#[test]
fn min_max_and_clamp_order_negative_zero_below_zero() {
    // `1 / sign(±0)` is ±infinity, so the clamp tells the two zeros apart.
    let margin = |zero: &str| {
        style(&format!("margin-left: calc(10px * clamp(-1, 1 / sign({zero}), 1))")).box_style.margin.left
    };
    let px = makepad_web_css::LengthOrAuto::px;
    for negative in ["min(-0, 0)", "min(0, -0)", "clamp(-0, -0, 0)"] {
        assert_eq!(margin(negative), px(-10.0), "{negative}");
    }
    for positive in ["max(-0, 0)", "max(0, -0)", "clamp(0, 1, -0)"] {
        assert_eq!(margin(positive), px(10.0), "{positive}");
    }
}
