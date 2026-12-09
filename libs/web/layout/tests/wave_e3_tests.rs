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

fn style(e: &StyleEngine, parent: Option<&ComputedStyle>, css: &str) -> ComputedStyle {
    e.compute_style(Div, parent, &parse_inline_style(css), ViewportCtx::default())
}

fn layout(grid: ComputedStyle, children: Vec<LayoutInputNode>) -> PaintableTree {
    let root = LayoutInputNode::element(0, "div", grid, children);
    compute_layout(&root, Size::new(400., 300.), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn s4_orthogonal_subgrid_row_gap() {
    let e = StyleEngine::new();
    for (gap, expected) in [("0px", 0.), ("normal", 20.)] {
        let grid = style(&e, None, "display:grid; grid-template-columns:40px 40px; column-gap:20px");
        let sub = style(&e, Some(&grid), &format!("display:grid; writing-mode:vertical-lr; grid-column:span 2; grid-template-rows:subgrid; row-gap:{gap}"));
        let children = [1, 2].map(|row| LayoutInputNode::element(row + 1, "div",
            style(&e, Some(&sub), &format!("grid-row:{row}; grid-column:1")), vec![]));
        let tree = layout(grid, vec![LayoutInputNode::element(1, "div", sub, children.into())]);
        assert_eq!(rect(&tree, 3).x - rect(&tree, 2).right(), expected, "row-gap: {gap}");
    }
}

fn implicit_grid_extremes(line: i32) -> [Rect; 3] {
    let e = StyleEngine::new();
    let grid = style(&e, None, "display:grid; width:max-content; grid-auto-rows:1px; grid-auto-columns:1px");
    let end = style(&e, Some(&grid), &format!("grid-row-end:{line}; grid-column-end:{line}"));
    let start = style(&e, Some(&grid), &format!("grid-row-start:-{line}; grid-column-start:-{line}"));
    let tree = layout(grid, vec![LayoutInputNode::element(1, "div", end, vec![]), LayoutInputNode::element(2, "div", start, vec![])]);
    [rect(&tree, 0), rect(&tree, 1), rect(&tree, 2)]
}

#[test]
fn s3_implicit_lines_reach_plus_minus_ten_thousand() {
    let [grid, end, start] = implicit_grid_extremes(10_000);
    assert_eq!((grid.width, grid.height), (19998., 19998.));
    assert_eq!(start, Rect::new(0., 0., 1., 1.));
    assert_eq!(end, Rect::new(19997., 19997., 1., 1.));
}

#[test]
fn s3_out_of_range_lines_clamp_and_explicit_cap_holds() {
    assert_eq!(implicit_grid_extremes(20_000), implicit_grid_extremes(10_000));
    let e = StyleEngine::new();
    for (count, size) in [(9999, 9999.), (i32::MAX, 10000.)] {
        let grid = style(&e, None, &format!("display:grid; width:max-content; --count:{count}; grid-template:repeat(var(--count), 1px) / repeat(var(--count), 1px)"));
        let tree = layout(grid, vec![]);
        assert_eq!((rect(&tree, 0).width, rect(&tree, 0).height), (size, size), "repeat({count})");
    }
}
