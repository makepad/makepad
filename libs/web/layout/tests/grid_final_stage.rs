#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, Overflow, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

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

enum Node {
    Div(u32, String, Vec<Node>),
    Text(u32, &'static str),
    Computed(LayoutInputNode),
}

fn block(id: u32, css: &str, children: Vec<Node>) -> Node {
    Node::Div(id, css.into(), children)
}

fn grid(css: &str, children: Vec<Node>) -> PaintableTree {
    fn build(engine: &StyleEngine, node: Node, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        match node {
            Node::Computed(input) => input,
            Node::Text(id, text) => LayoutInputNode::text(id, text),
            Node::Div(id, css, children) => {
                let s = engine.compute_style(Div, parent, &parse_inline_style(&css), ViewportCtx::default());
                let children = children.into_iter().map(|n| build(engine, n, Some(&s))).collect();
                LayoutInputNode::element(id, "div", s, children)
            }
        }
    }
    compute_layout(&build(&StyleEngine::new(), block(0, css, children), None), Size::new(300.0, 200.0), &mut FixedTextMeasurer)
}

fn rect(t: &PaintableTree, id: u32) -> Rect {
    t.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn grid_baseline_alignment_shifts_and_grows_intrinsic_track() {
    let t = grid("display:grid; grid-template-columns:30px 30px; align-items:baseline", vec![
        block(1, "padding-top:10px; font:10px/10px monospace", vec![Node::Text(3, "X")]),
        block(2, "padding-bottom:7px; font:10px/10px monospace", vec![Node::Text(4, "X")]),
    ]);
    assert_eq!(rect(&t, 0).height, 27.0);
    assert_eq!(rect(&t, 2).y - rect(&t, 1).y, 10.0);
    let baseline = |id| t.find(LayoutNodeId(id)).unwrap().lines[0].baseline;
    assert_eq!(baseline(1), baseline(2));
}

#[test]
fn grid_column_axis_baseline_orthogonal_items() {
    let css = "writing-mode:vertical-rl; font:10px/10px monospace; width:30px";
    let t = grid("display:grid; grid-template:30px 30px / 100px; justify-items:baseline", vec![
        block(1, &format!("{css}; padding-right:10px"), vec![Node::Text(3, "X")]),
        block(2, css, vec![Node::Text(4, "X")]),
    ]);
    let (a, b) = (rect(&t, 1), rect(&t, 2));
    assert_eq!(a.x + a.width, 100.0);
    assert_eq!(b.x + b.width, a.x + a.width - 10.0);
}

#[test]
fn grid_subgrid_gap_override_adjusts_item_positions() {
    let t = grid("display:grid; grid-template-columns:repeat(3,40px); column-gap:10px", vec![
        block(1, "display:grid; grid-column:1/-1; grid-template-columns:subgrid; column-gap:20px",
            (2..5).map(|id| block(id, "height:10px", vec![])).collect()),
    ]);
    assert_eq!(rect(&t, 2), Rect::new(0.0, 0.0, 35.0, 10.0));
    assert_eq!(rect(&t, 3), Rect::new(55.0, 0.0, 30.0, 10.0));
    assert_eq!(rect(&t, 4), Rect::new(105.0, 0.0, 35.0, 10.0));
}

#[test]
fn grid_lanes_fill_reverse_and_track_reverse_packing() {
    let t = grid("display:grid-lanes; grid-template-columns:50px 50px; width:100px; height:100px; \
        grid-lanes-direction:column fill-reverse track-reverse; fit-tolerance:calc(10% + 10px)", vec![
        block(1, "height:35px", vec![]), block(2, "height:15px", vec![]), block(3, "height:20px", vec![]),
    ]);
    assert_eq!(rect(&t, 1), Rect::new(50.0, 65.0, 50.0, 35.0));
    assert_eq!(rect(&t, 2), Rect::new(0.0, 85.0, 50.0, 15.0));
    assert_eq!(rect(&t, 3), Rect::new(50.0, 45.0, 50.0, 20.0), "20px tolerance includes the taller track");
}

#[test]
fn grid_lanes_abspos_oof_fill_reverse_rect() {
    let t = grid("display:grid-lanes; position:relative; grid-template-columns:20px [a] 30px 40px [b]; \
        width:90px; height:60px; grid-lanes-direction:column fill-reverse", vec![
        block(1, "height:15px", vec![]),
        block(2, "position:absolute; grid-column:a/b; left:0; right:0; height:10px", vec![]),
    ]);
    assert_eq!(rect(&t, 2), Rect::new(20.0, 50.0, 70.0, 10.0));
}

#[test]
fn grid_auto_min_size_clamped_to_fixed_max_track_and_single_axis_scroll() {
    let item = |id, x, y| {
        let mut item = ComputedStyle::default();
        item.box_style.overflow_x = x;
        item.box_style.overflow_y = y;
        let content = StyleEngine::new().compute_style(Div, Some(&item), &parse_inline_style("width:80px; height:80px"), ViewportCtx::default());
        Node::Computed(LayoutInputNode::element(id, "div", item, vec![LayoutInputNode::element(id + 10, "div", content, vec![])]))
    };
    let t = grid("display:grid; width:0; height:0; grid-template: auto auto / minmax(auto, 45px)", vec![
        item(1, Overflow::Hidden, Overflow::Clip), item(2, Overflow::Clip, Overflow::Hidden),
    ]);
    assert_eq!(rect(&t, 1), Rect::new(0.0, 0.0, 45.0, 80.0));
    assert_eq!(rect(&t, 2), Rect::new(0.0, 80.0, 45.0, 0.0));
}
