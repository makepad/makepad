#![forbid(unsafe_code)]
//! CSS Anchor Positioning 1: `anchor()`, `anchor-size()`, `@position-try`,
//! try tactics, `anchor-scope` and `position-area` overflow, from the cascade
//! through layout.

use makepad_web_css::{
    parse_inline_style, parse_stylesheet, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Point, Rect, Size};

#[derive(Clone, Copy)]
enum Div {
    Light,
    Shadow(u64),
    Host(u64),
}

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
    fn shadow_host_above(self) -> Option<Self> {
        if let Self::Shadow(id) = self { Some(Self::Host(id)) } else { None }
    }
    fn shadow_host_argument(self) -> Option<Self> {
        matches!(self, Self::Host(_)).then_some(self)
    }
    fn nth_cache_keys(self) -> Option<(u64, u64, u64)> {
        if let Self::Host(id) = self { Some((id, 0, 0)) } else { None }
    }
}

struct Node(u32, String, Vec<Node>);

fn node(id: u32, css: &str, children: Vec<Node>) -> Node {
    Node(id, css.into(), children)
}

/// Lays `children` out in a 400x400 containing block under `sheet`.
fn layout(sheet: &str, children: Vec<Node>) -> PaintableTree {
    fn build(engine: &StyleEngine, node: Node, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        let Node(id, css, children) = node;
        let s = engine.compute_style(Div::Light, parent, &parse_inline_style(&css), ViewportCtx::default());
        let children = children.into_iter().map(|n| build(engine, n, Some(&s))).collect();
        LayoutInputNode::element(id, "div", s, children)
    }
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(parse_stylesheet(sheet));
    let cb = node(0, "position:relative; width:400px; height:400px", children);
    compute_layout(&build(&engine, cb, None), Size::new(800.0, 600.0), &mut FixedTextMeasurer)
}

fn rect(t: &PaintableTree, id: u32) -> Rect {
    t.border_box(LayoutNodeId(id)).unwrap()
}

/// A 100x50 anchor `--a` at (100, 100).
fn anchor() -> Node {
    node(1, "anchor-name:--a; position:absolute; left:100px; top:100px; width:100px; height:50px", vec![])
}

fn positioned(id: u32, css: &str) -> Node {
    node(id, &format!("position:absolute; {css}"), vec![])
}

#[test]
fn anchor_names_are_visible_to_descendant_trees_but_scopes_are_tree_local() {
    let engine = StyleEngine::new();
    let node = |id, el, css: &str, children| {
        let style = engine.compute_style(el, None, &parse_inline_style(css), ViewportCtx::default());
        LayoutInputNode::element(id, "div", style, children)
    };
    let root = node(0, Div::Light, "position:relative; width:400px; height:400px", vec![
        node(1, Div::Light, "position:absolute; left:10px; anchor-name:--a", vec![]),
        node(2, Div::Shadow(1), "position:absolute; left:20px; anchor-name:--a", vec![]),
        node(3, Div::Shadow(2), "position:absolute; left:30px; anchor-name:--a", vec![]),
        node(4, Div::Light, "anchor-scope:all", vec![
            node(5, Div::Shadow(1), "position:absolute; position-anchor:--a; left:anchor(left, 1px)", vec![]),
        ]),
        node(6, Div::Shadow(3), "position:absolute; left:anchor(--a left, 1px)", vec![]),
        node(7, Div::Light, "position:absolute; left:anchor(--a left, 1px)", vec![]),
    ]);
    let t = compute_layout(&root, Size::new(800.0, 600.0), &mut FixedTextMeasurer);
    assert_eq!([rect(&t, 5).x, rect(&t, 6).x, rect(&t, 7).x], [20., 10., 10.]);
}

#[test]
fn anchor_and_anchor_size_resolve_in_insets_sizes_and_margins() {
    let t = layout("", vec![
        anchor(),
        positioned(2, "left:anchor(--a right); top:anchor(--a top); width:anchor-size(--a width); height:anchor-size(--a height)"),
        positioned(3, "position-anchor:--a; right:anchor(left); bottom:anchor(top); width:10px; height:10px"),
        positioned(4, "left:calc(anchor(--a left) + 10px); top:anchor(--a 50%); width:calc(anchor-size(--a width) / 2); height:5px"),
        positioned(5, "left:anchor(--none left, 7px); top:max(anchor(--a bottom), 160px); width:5px; height:5px"),
        positioned(6, "left:0; top:0; margin-left:anchor-size(--a width); width:5px; height:5px"),
        positioned(7, "left:anchor(--a outside); right:anchor(--a inside); top:0; height:5px"),
        positioned(8, "left:anchor(--a top, 3px); top:0; width:5px; height:5px"),
    ]);
    assert_eq!(rect(&t, 2), Rect::new(200.0, 100.0, 100.0, 50.0));
    assert_eq!(rect(&t, 3), Rect::new(90.0, 90.0, 10.0, 10.0));
    assert_eq!(rect(&t, 4), Rect::new(110.0, 125.0, 50.0, 5.0));
    assert_eq!(rect(&t, 5), Rect::new(7.0, 160.0, 5.0, 5.0));
    assert_eq!(rect(&t, 6), Rect::new(100.0, 0.0, 5.0, 5.0));
    // `outside` of `left` is the anchor's right edge; `inside` of `right` its right edge.
    assert_eq!((rect(&t, 7).x, rect(&t, 7).width), (200.0, 0.0));
    // A side of the other axis is invalid: the fallback.
    assert_eq!(rect(&t, 8).x, 3.0);
}

#[test]
fn position_try_rules_and_tactics_apply_until_the_box_fits() {
    let sheet = "@position-try --right { left: anchor(--a right); right: auto; width: 60px; }
                 @position-try --right { left: anchor(--a right); right: auto; width: 50px; height: 20px !important; }";
    let t = layout(sheet, vec![
        anchor(),
        // Too wide left of the anchor: the last `--right` rule, its `!important` ignored.
        positioned(2, "right:anchor(--a left); top:anchor(--a top); width:150px; height:10px; position-try-fallbacks:--right"),
        // Above the anchor does not fit; `flip-block` puts it below.
        positioned(3, "bottom:anchor(--a top); left:anchor(--a left); width:10px; height:150px; position-try-fallbacks:flip-block"),
        // `flip-start` turns "left of the anchor, at its top" into "above it, at its left".
        node(5, "anchor-name:--b; position:absolute; left:100px; top:200px; width:100px; height:50px", vec![]),
        positioned(4, "right:anchor(--b left); top:anchor(--b top); width:150px; height:20px; position-try-fallbacks:flip-start"),
    ]);
    assert_eq!(rect(&t, 2), Rect::new(200.0, 100.0, 50.0, 10.0));
    assert_eq!(rect(&t, 3), Rect::new(100.0, 150.0, 10.0, 150.0));
    assert_eq!(rect(&t, 4), Rect::new(100.0, 50.0, 20.0, 150.0));
}

#[test]
fn scrolling_tries_another_inset_only_when_the_last_success_overflows() {
    let mut t = layout("@position-try --below { top:anchor(bottom); bottom:auto }", vec![
        node(1, "overflow:auto; height:400px", vec![
            node(2, "height:200px", vec![]),
            node(3, "anchor-name:--a; width:80px; height:50px", vec![]),
            node(4, "height:600px", vec![]),
        ]),
        positioned(5, "position-anchor:--a; left:anchor(left); bottom:anchor(top); width:60px; height:100px; position-try-fallbacks:--below"),
    ]);
    for (scroll, y) in [(0., 100.), (100., 0.), (101., 149.), (50., 200.), (0., 250.)] {
        let to = Point::new(0., scroll);
        assert_eq!(t.set_scroll_offset(LayoutNodeId(1), to), Some(to));
        assert_eq!(t.bounding_client_rect(LayoutNodeId(5)).unwrap().y, y, "scroll {scroll}");
    }
}

#[test]
fn document_areas_include_the_root_margin_box_except_for_fixed_positioning() {
    let engine = StyleEngine::new();
    let element = |id, css: &str, children| {
        let style = engine.compute_style(Div::Light, None, &parse_inline_style(css), ViewportCtx::default());
        LayoutInputNode::element(id, "div", style, children)
    };
    let root = element(0, "height:900px; margin-bottom:100px", vec![
        element(1, "anchor-name:--a; width:80px; height:100px", vec![]),
        element(2, "position:absolute; position-anchor:--a; position-area:bottom; width:20px; height:50%", vec![]),
        element(3, "position:fixed; position-anchor:--a; position-area:bottom; width:20px; height:50%", vec![]),
    ]);
    let t = compute_layout(&root, Size::new(500., 500.), &mut FixedTextMeasurer);
    assert_eq!(rect(&t, 2).height, 450.);
    assert_eq!(rect(&t, 3).height, 200.);
}

#[test]
fn scrolled_areas_recompute_the_percentage_basis_and_preserve_a_fitting_flip() {
    let mut t = layout("", vec![
        node(1, "overflow:auto; height:400px", vec![
            node(2, "height:200px", vec![]),
            node(3, "anchor-name:--a; margin-left:100px; width:80px; height:50px", vec![]),
            node(4, "height:600px", vec![]),
        ]),
        positioned(5, "position-anchor:--a; position-area:top left; width:50%; height:50%; min-height:60px;
            box-sizing:border-box; border:2px solid; position-try-fallbacks:flip-block"),
        positioned(6, "position-anchor:--a; position-area:top center; place-self:stretch; position-visibility:no-overflow;
            min-height:60px"),
    ]);
    for (scroll, y, height, fits) in [(0., 100., 100., true), (50., 75., 75., true), (150., 100., 150., false),
        (0., 250., 75., true)] {
        let to = Point::new(0., scroll);
        assert_eq!(t.set_scroll_offset(LayoutNodeId(1), to), Some(to));
        assert_eq!(t.bounding_client_rect(LayoutNodeId(5)), Some(Rect::new(50., y, 50., height)), "scroll {scroll}");
        assert_eq!(t.find(LayoutNodeId(5)).unwrap().content_box.height, height - 4.);
        assert_eq!(t.find(LayoutNodeId(6)).unwrap().anchor_fits(), Some(fits));
    }
}

#[test]
fn an_inset_fallback_can_stop_following_its_anchor() {
    let mut t = layout("@position-try --edge { left:0; right:auto }", vec![
        node(1, "overflow:auto; width:400px; height:400px", vec![
            node(2, "anchor-name:--a; margin-left:100px; width:50px; height:50px", vec![]),
            node(3, "width:800px; height:800px", vec![]),
        ]),
        positioned(4, "position-anchor:--a; right:anchor(left); top:50px; width:80px; height:100px;
            position-try-fallbacks:--edge"),
    ]);
    for (x, y, left) in [(0., 0., 20.), (0., 300., 20.), (100., 300., 0.)] {
        let to = Point::new(x, y);
        assert_eq!(t.set_scroll_offset(LayoutNodeId(1), to), Some(to));
        assert_eq!(t.bounding_client_rect(LayoutNodeId(4)), Some(Rect::new(left, 50., 80., 100.)));
    }
}

#[test]
fn viewport_scroll_switches_fixed_insets_on_each_axis() {
    let mut t = layout("", vec![
        node(1, "width:1600px; height:1200px", vec![]),
        positioned(2, "anchor-name:--a; left:800px; top:600px; width:40px; height:40px"),
        node(3, "position:fixed; position-anchor:--a; top:anchor(bottom); left:anchor(right); width:100px; height:100px; position-try-fallbacks:flip-block, flip-inline, flip-block flip-inline", vec![]),
    ]);
    // When the double flip leaves the top edge, the original option
    // fits again on both axes at (800 + 40 - 200, 600 + 40 - 550).
    for (x, y, left, top) in [(0., 0., 700., 500.), (200., 200., 500., 300.), (200., 550., 640., 90.), (750., 550., 90., 90.)] {
        let to = Point::new(x, y);
        assert_eq!(t.set_viewport_scroll(to), to);
        let b = t.bounding_client_rect(LayoutNodeId(3)).unwrap();
        assert_eq!((b.x, b.y), (left, top), "scroll {x},{y}");
    }
}

#[test]
fn anchor_scope_limits_a_name_to_its_subtree() {
    let item = |id: u32, top: u32| {
        node(id, &format!("anchor-scope:--i; position:static; margin-top:{top}px; height:20px"), vec![
            node(id + 1, "anchor-name:--i; width:30px; height:20px", vec![]),
            positioned(id + 2, "left:anchor(--i right); top:anchor(--i top); width:5px; height:5px"),
        ])
    };
    let t = layout("", vec![item(10, 0), item(20, 40), positioned(30, "left:anchor(--i right, 1px); top:0; width:5px; height:5px")]);
    assert_eq!(rect(&t, 12), Rect::new(30.0, 0.0, 5.0, 5.0));
    assert_eq!(rect(&t, 22), Rect::new(30.0, 60.0, 5.0, 5.0));
    assert_eq!(rect(&t, 30).x, 1.0);
}

#[test]
fn an_overflowing_position_area_box_stays_inside_the_containing_block() {
    let t = layout("", vec![
        anchor(),
        positioned(2, "position-anchor:--a; position-area:left; width:150px; height:10px"),
    ]);
    assert_eq!((rect(&t, 2).x, rect(&t, 2).width), (0.0, 150.0));
}

#[test]
fn anchors_in_a_vertical_containing_block_are_physical() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let margin = if mode == "vertical-rl" { "margin-right:400px" } else { "" };
        let t = layout("", vec![node(9, &format!("writing-mode:{mode}; position:relative; width:600px; height:400px"), vec![
            node(1, &format!("anchor-name:--a1; margin-left:100px; margin-top:100px; {margin}; width:100px; height:100px"), vec![]),
            node(2, &format!("anchor-name:--a2; margin-left:300px; margin-top:300px; {}; width:100px; height:100px",
                if mode == "vertical-rl" { "margin-left:0; margin-right:-600px" } else { "" }), vec![]),
            positioned(3, "left:anchor(--a1 right); top:anchor(--a1 bottom); right:anchor(--a2 left); bottom:anchor(--a2 top)"),
        ])]);
        assert_eq!((rect(&t, 1), rect(&t, 2), rect(&t, 3)), (Rect::new(100.0, 100.0, 100.0, 100.0),
            Rect::new(500.0, 300.0, 100.0, 100.0), Rect::new(200.0, 200.0, 300.0, 100.0)), "{mode}");
    }
}

#[test]
fn transformed_anchors_and_scrolled_content_give_the_anchor_rect_and_bounds() {
    let t = layout("", vec![
        node(1, "anchor-name:--t; position:absolute; left:100px; top:100px; width:50px; height:25px; transform:scale(2); transform-origin:0 0", vec![]),
        positioned(2, "position-anchor:--t; left:anchor(right); top:anchor(bottom); width:5px; height:5px"),
        node(9, "position:relative; overflow:hidden; width:300px; height:100px", vec![
            node(3, "anchor-name:--s; width:100px; height:100px", vec![]),
            node(4, "height:100px", vec![]),
            positioned(5, "position-anchor:--s; position-area:bottom right; inset:0; width:100px; height:100px"),
        ]),
    ]);
    // Insets read the box around the transformed anchor.
    assert_eq!((rect(&t, 2).x, rect(&t, 2).y), (200.0, 150.0));
    // Content the container scrolls to is inside its bounds: no shift back.
    assert_eq!(rect(&t, 5).y - rect(&t, 3).y, 100.0);
}

/// WPT `position-anchor-match-parent-rendering`: the box takes its parent's
/// default anchor, through a chain of `match-parent`, and none from a parent
/// the property does not apply to.
#[test]
fn position_anchor_match_parent_takes_the_parents_default_anchor() {
    let probe = |id| node(id,
        "position:fixed; position-anchor:match-parent; left:anchor(right, 20px); top:anchor(bottom, 70px); width:5px; height:5px",
        vec![]);
    let parent = |id, anchor: &str, child| node(id,
        &format!("position:fixed; left:0; top:0; width:400px; height:400px; position-anchor:{anchor}"), vec![child]);
    let t = layout("", vec![
        anchor(),
        parent(2, "--a", probe(3)),
        parent(4, "--a", parent(5, "match-parent", probe(6))),
        parent(7, "none", probe(8)),
        node(9, "position:relative; position-anchor:--a", vec![probe(10)]),
    ]);
    for id in [3, 6] {
        assert_eq!((rect(&t, id).x, rect(&t, id).y), (200.0, 150.0), "{id}");
    }
    for id in [8, 10] {
        assert_eq!((rect(&t, id).x, rect(&t, id).y), (20.0, 70.0), "{id}");
    }
}

/// WPT `auto-margins-position-area`, `position-area-alignment-inset-001`: a
/// position area takes no `auto` margins, and one `auto` inset aligns toward
/// the other.
#[test]
fn position_area_ignores_auto_margins_and_aligns_toward_a_set_inset() {
    let in_top = |id, css: &str| positioned(id, &format!("position-anchor:--a; position-area:top; width:20px; height:20px; {css}"));
    let t = layout("", vec![anchor(), in_top(2, "inset:0; margin:auto 0 0 auto"), in_top(3, "top:0; right:0")]);
    assert_eq!((rect(&t, 2).x, rect(&t, 2).y), (140.0, 80.0));
    assert_eq!((rect(&t, 3).right(), rect(&t, 3).y), (400.0, 0.0));
}
