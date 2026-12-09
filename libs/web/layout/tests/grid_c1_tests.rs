#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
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

fn root(css: &str, children: Vec<Node>) -> PaintableTree {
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

// Line baselines in the paintable tree are in document coordinates.
fn baseline(t: &PaintableTree, id: u32) -> f32 {
    t.find(LayoutNodeId(id)).unwrap().lines[0].baseline
}

fn last_baseline(t: &PaintableTree, id: u32) -> f32 {
    t.find(LayoutNodeId(id)).unwrap().lines.last().unwrap().baseline
}

#[test]
fn grid_line_baselines_use_document_coordinates() {
    let t = root("display:grid; padding-top:20px; font:10px/10px monospace", vec![
        block(1, "", vec![Node::Computed(LayoutInputNode::text(2, "X"))]),
        block(3, "", vec![Node::Text(4, "X")]),
    ]);
    assert_eq!(rect(&t, 3).y, 30.0);
    assert_eq!(last_baseline(&t, 3) - baseline(&t, 1), 10.0);
}

fn text_item(id: u32, css: &str, text: &'static str) -> Node {
    block(id, css, vec![Node::Text(id + 100, text)])
}

fn orthogonal_grid(a: &str, text: &'static str) -> PaintableTree {
    root("display:grid; width:100px; grid-auto-rows:50px; justify-items:baseline; justify-content:start; font:10px/10px monospace", vec![
        text_item(1, &format!("writing-mode:vertical-lr; grid-area:1/1; {a}"), text),
        text_item(2, "writing-mode:vertical-lr; grid-area:2/1; font:20px/20px monospace", "X"),
        text_item(3, "writing-mode:vertical-lr; grid-area:1/2", "X"),
    ])
}

#[test]
fn justify_baseline_vertical_items_shim_grows_auto_column() {
    let t = orthogonal_grid("padding-right:20px", "X");
    assert_eq!(rect(&t, 1).x, 5.0);
    assert_eq!(rect(&t, 2).x, 0.0);
    assert_eq!(rect(&t, 3).x, 35.0);
}

#[test]
fn justify_baseline_vertical_items_wrapped_lines_share_centre() {
    let t = orthogonal_grid("", "XX XXXX XX");
    let (a, b) = (rect(&t, 1), rect(&t, 2));
    assert_eq!(a.x + 5.0, b.x + 10.0);
    assert_eq!(rect(&t, 3).x, (a.x + a.width).max(b.x + b.width));
}

#[test]
fn align_baseline_shims_precede_space_evenly() {
    let t = root("display:grid; width:100px; height:100px; grid-auto-columns:50px; align-items:baseline; align-content:space-evenly; font:10px/10px monospace", vec![
        text_item(1, "grid-area:1/1; padding-bottom:20px", "X"),
        text_item(2, "grid-area:1/2; padding-top:8px", "X"),
        text_item(3, "grid-area:2/1", "X"),
    ]);
    for (id, expected) in [(1, 52.0 / 3.0 + 8.0), (2, 52.0 / 3.0), (3, 104.0 / 3.0 + 38.0)] {
        let y = rect(&t, id).y - rect(&t, 0).y;
        assert!((y - expected).abs() < 1e-3, "item {id}: {y} vs {expected}");
    }
}

#[test]
fn lanes_negative_margins_never_regress_running_position() {
    let t = root("display:grid-lanes; grid-template-columns:repeat(3,50px); fit-tolerance:0", vec![
        block(1, "height:50px", vec![]), block(2, "height:50px; margin:-40px 0 -60px", vec![]),
        block(3, "grid-column:2; height:50px", vec![]),
    ]);
    assert_eq!(rect(&t, 3).y, rect(&t, 0).y);
    assert_eq!(rect(&t, 3).x, rect(&t, 0).x + 50.0);
}

#[test]
fn lanes_justify_items_center_centres_fit_content_in_shortest_lane() {
    let t = root("display:grid-lanes; grid-template-columns:repeat(3,100px); width:300px; justify-items:center; fit-tolerance:0; font:10px/10px monospace", vec![
        block(1, "width:50px; height:60px", vec![]), block(2, "width:50px; height:100px", vec![]),
        block(3, "width:50px; height:90px", vec![]),
        text_item(4, "width:fit-content; height:10px", "X"), text_item(5, "width:fit-content; height:10px", "X"),
    ]);
    assert_eq!(rect(&t, 4).y, rect(&t, 0).y + 60.0);
    assert_eq!(rect(&t, 5).y, rect(&t, 4).y + 10.0);
    for id in [4, 5] {
        assert_eq!((rect(&t, id).x - rect(&t, 0).x) * 2.0 + rect(&t, id).width, 100.0);
    }
}

#[test]
fn subgrid_inherited_axis_auto_margin_resolves_to_zero() {
    let t = root("display:grid; width:100px", vec![
        block(1, "display:grid; grid-template-columns:subgrid; margin-left:auto", vec![block(2, "height:20px", vec![])]),
    ]);
    assert_eq!((rect(&t, 1).x, rect(&t, 1).width), (0.0, 100.0));
    assert_eq!(rect(&t, 2).width, 100.0);
}

#[test]
fn subgrid_smaller_gap_override_splits_parent_gutter() {
    for (gap, expected) in [
        ("normal", [(0.0, 40.0), (60.0, 40.0), (120.0, 40.0)]),
        ("10px", [(0.0, 45.0), (55.0, 50.0), (115.0, 45.0)]),
        ("0", [(0.0, 50.0), (50.0, 60.0), (110.0, 50.0)]),
    ] {
        let t = root("display:grid; grid-template-columns:repeat(3,40px); column-gap:20px", vec![
            block(1, &format!("display:grid; grid-column:1/-1; grid-template-columns:subgrid; column-gap:{gap}"),
                (2..5).map(|id| block(id, "height:10px", vec![])).collect()),
        ]);
        assert_eq!([2, 3, 4].map(|id| (rect(&t, id).x, rect(&t, id).width)), expected, "{gap}");
    }
}

#[test]
fn subgrid_zero_column_gap_reduces_intrinsic_parent_track_contributions() {
    for (gap, expected_width) in [("0px", 80.0), ("normal", 100.0)] {
        let t = root("display:grid; width:max-content; grid-template-columns:max-content max-content; column-gap:20px", vec![
            block(1, &format!("display:grid; grid-column:span 2; grid-template-columns:subgrid; column-gap:{gap}"), vec![
                block(2, "width:30px; height:10px", vec![]),
                block(3, "width:50px; height:10px", vec![]),
            ]),
        ]);
        assert_eq!(rect(&t, 0).width, expected_width, "{gap}");
        assert_eq!(rect(&t, 3).x + rect(&t, 3).width, expected_width, "{gap}");
    }
}

#[test]
fn vertical_lanes_export_the_edge_items_line_to_a_horizontal_parent() {
    let t = root("font:10px/10px monospace", vec![
        block(1, "display:inline-block; height:100px; width:10px", vec![]),
        block(2, "display:inline grid-lanes; writing-mode:vertical-rl; grid-template-rows:20px 20px; width:40px", vec![
            text_item(3, "padding-top:30px", "A"),
            text_item(4, "", "B"),
        ]),
    ]);
    assert_eq!(rect(&t, 1).bottom(), baseline(&t, 3));
}

#[test]
fn vertical_column_lanes_export_the_outer_block_baselines() {
    for mode in ["vertical-lr", "vertical-rl"] {
        for (alignment, inset) in [("baseline", 0.0), ("last baseline", 18.0)] {
            let t = root(&format!("display:flex; writing-mode:{mode}; align-items:{alignment}; font:10px/10px monospace"), vec![
                text_item(1, "", "A"),
                block(2, "display:grid-lanes; grid-template-columns:repeat(2,30px)", vec![
                    text_item(3, "padding-block-start:18px", "B"),
                    text_item(4, "", "C"),
                ]),
            ]);
            let a = rect(&t, 1);
            let b = rect(&t, 4);
            let offset = if mode == "vertical-lr" { a.x - b.x } else { b.right() - a.right() };
            assert_eq!(offset, inset, "{mode}, {alignment}");
        }
    }
}

#[test]
fn row_lanes_intrinsic_width_uses_the_orthogonal_items_own_inline_constraint() {
    for (container, item, expected) in [
        ("height:max-content", "", 10.0),
        ("height:max-content", "height:10px", 20.0),
        ("height:10px", "", 20.0),
    ] {
        let t = root(&format!("display:grid-lanes; grid-template-rows:10px; width:max-content; {container}; font:10px/10px monospace"), vec![
            text_item(1, &format!("writing-mode:vertical-rl; {item}"), "X X"),
        ]);
        assert_eq!(rect(&t, 0).width, expected, "{container}, {item}");
    }
    let t = root("display:grid-lanes; grid-template-rows:40px; width:max-content", vec![
        block(1, "height:50%; aspect-ratio:2", vec![]),
    ]);
    assert_eq!(rect(&t, 0).width, 40.0);
    assert_eq!((rect(&t, 1).width, rect(&t, 1).height), (40.0, 20.0));
}

#[test]
fn spanning_item_uses_an_open_track_limit_before_exceeding_a_finite_limit() {
    for keyword in ["min-content", "max-content"] {
        let t = root(&format!("display:grid; grid-template-columns:{keyword} minmax(20px,{keyword}) 1fr; column-gap:10px; width:100px"), vec![
            block(1, "grid-column:1; grid-row:1", vec![]),
            block(2, "grid-column:1 / 3; grid-row:2; width:60px", vec![]),
            block(3, "grid-column:3; grid-row:1", vec![]),
        ]);
        assert_eq!(rect(&t, 1).width, 0.0, "{keyword}");
        assert_eq!((rect(&t, 3).x, rect(&t, 3).width), (70.0, 30.0), "{keyword}");
    }
}

fn first_text_rect(t: &PaintableTree, id: u32) -> Rect {
    let line = &t.find(LayoutNodeId(id)).unwrap().lines[0];
    line.items.iter().find_map(|item| match item {
        makepad_web_layout::LineItem::Text(text) => Some(text.rect),
        _ => None,
    }).unwrap()
}

#[test]
fn stretched_grid_item_positions_content_at_its_final_height() {
    let t = root("display:grid; grid-template:100px / 50px 50px; font:20px/20px monospace", vec![
        text_item(1, "align-content:center", "X"),
        text_item(2, "align-content:end", "X"),
    ]);
    assert_eq!([1, 2].map(|i| rect(&t, i).height), [100.; 2]);
    assert_eq!([1, 2].map(|i| first_text_rect(&t, i).y), [40., 80.]);
}

#[test]
fn lanes_skip_empty_edge_items_when_exporting_natural_baselines() {
    for align in ["first baseline", "last baseline"] {
        let first = align == "first baseline";
        let a = block(2, "grid-column:1; height:30px", vec![]);
        let b = text_item(3, "grid-column:1; height:20px", "X");
        let c = text_item(4, if first { "grid-column:2; padding-top:60px" } else { "grid-column:2" }, "X");
        let children = if first { vec![a, b, c] } else { vec![c, block(5, "grid-column:1; height:30px", vec![]), b, a] };
        let t = root(&format!("display:flex; align-items:{align}; font:10px/10px monospace"), vec![
            text_item(10, "", "X"),
            block(1, "display:grid-lanes; grid-template-columns:repeat(2,40px)", children),
        ]);
        assert_eq!(baseline(&t, 10), baseline(&t, 3), "{align}");
    }
}
