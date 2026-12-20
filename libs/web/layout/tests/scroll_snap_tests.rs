#![forbid(unsafe_code)]
//! CSS Scroll Snap 1: where a snap container comes to rest.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Point, Size};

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
    fn is_empty(self) -> bool { false }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

/// Where a 600x600 scroller of `kind` with the absolute boxes `areas` comes to
/// rest after a scroll to `from`.
fn rest(kind: &str, areas: &[&str], from: (f32, f32)) -> Point {
    let engine = StyleEngine::new();
    let style = |css: &str, parent: Option<&ComputedStyle>| {
        engine.compute_style(Div, parent, &parse_inline_style(css), ViewportCtx::default())
    };
    let scroller = style(&format!("position:relative; width:600px; height:600px; overflow:hidden; scroll-snap-type:{kind}"), None);
    let space = style("width:2000px; height:2000px", Some(&scroller));
    let mut children = vec![LayoutInputNode::element(2, "div", space, vec![])];
    for (i, css) in areas.iter().enumerate() {
        let s = style(&format!("position:absolute; {css}"), Some(&scroller));
        children.push(LayoutInputNode::element(3 + i as u32, "div", s, vec![]));
    }
    let root = LayoutInputNode::element(1, "div", scroller, children);
    let body = LayoutInputNode::element(0, "div", style("display:block", None), vec![root]);
    let mut tree = compute_layout(&body, Size::new(800.0, 800.0), &mut FixedTextMeasurer);
    tree.set_scroll_offset(LayoutNodeId(1), Point::new(from.0, from.1));
    let watch = tree.scroll_watch();
    tree.snap_offset(&watch, Some(LayoutNodeId(1)), None).unwrap_or(Point::new(from.0, from.1))
}

#[test]
fn only_areas_in_the_snapport_are_snapped_to() {
    let area = |left: u32, top: u32| format!("left:{left}px; top:{top}px; width:200px; height:200px; scroll-snap-align:start");
    let (a, b, c) = (area(0, 0), area(0, 800), area(800, 0));
    let areas = [a.as_str(), b.as_str(), c.as_str()];
    // The nearer axis first, then what is visible there.
    assert_eq!(rest("both mandatory", &areas, (500.0, 600.0)), Point::new(0.0, 800.0));
    assert_eq!(rest("both mandatory", &areas, (600.0, 500.0)), Point::new(800.0, 0.0));
}

#[test]
fn pair_needs_both_alignments_and_a_large_area_holds_where_it_covers() {
    let at = |left: u32, align: &str| format!("left:{left}px; top:{left}px; width:100px; height:100px; scroll-snap-align:{align}");
    let (one, both) = (at(200, "start none"), at(400, "start"));
    assert_eq!(rest("pair mandatory", &[&one, &both], (0.0, 0.0)), Point::new(400.0, 400.0));
    let large = "left:100px; top:0; width:1000px; height:100px; scroll-snap-align:start";
    assert_eq!(rest("x mandatory", &[large], (250.0, 0.0)), Point::new(250.0, 0.0));
    assert_eq!(rest("x mandatory", &[large], (20.0, 0.0)), Point::new(100.0, 0.0));
}
