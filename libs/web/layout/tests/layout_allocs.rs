//! Heap allocations of laying out text and grids into the paintable tree. The bounds are for
//! cargo runs: under the JIT the counting allocator sees nothing and only the trees are checked.

#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};
use test_alloc::measured;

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

fn style(css: &str, parent: Option<&ComputedStyle>) -> ComputedStyle {
    StyleEngine::new().compute_style(Div, parent, &parse_inline_style(css), ViewportCtx::default())
}

/// The laid out tree and the allocations it took, after a first layout filled the caches.
fn layout(root: &LayoutInputNode) -> (PaintableTree, usize) {
    let run = || compute_layout(root, Size::new(300.0, 600.0), &mut FixedTextMeasurer);
    let mut tree = run();
    let count = measured(|| tree = run());
    (tree, count)
}

#[test]
fn a_line_of_words_is_one_text_allocation() {
    // 50 columns of 6px a line, ten words each.
    let paragraph = |lines: usize| {
        let s = style("font: 10px/12px monospace; width: 300px", None);
        LayoutInputNode::element(1, "div", s, vec![LayoutInputNode::text(2, &"word ".repeat(10 * lines))])
    };
    let [(few, a), (many, b)] = [20, 120].map(|lines| layout(&paragraph(lines)));
    for (tree, lines) in [(&few, 20), (&many, 120)] {
        let boxes = &tree.nodes[0].lines;
        assert_eq!(boxes.len(), lines);
        assert!(boxes.iter().all(|l| matches!(&l.items[..], [LineItem::Text(t)] if t.text.trim_end() == "word ".repeat(10).trim_end())));
    }
    println!("text: {a} allocations for 20 lines, {b} for 120");
    // The text, its fragment list and the painted list of each line.
    assert!(b - a.min(b) <= 4 * 100, "{} allocations for 100 more lines", b - a);
}

#[test]
fn named_grid_lines_resolve_without_an_allocation_each() {
    let grid = |items: u32| {
        let s = style("display: grid; width: 300px; grid-template-columns: [rail] 100px [content] 200px; \
            grid-template-areas: 'side main'; grid-auto-rows: 10px", None);
        let children = (0..items).map(|i| {
            let area = if i % 2 == 0 { "side" } else { "main" };
            LayoutInputNode::element(10 + i, "div", style(&format!("grid-column: {area}; grid-row: {}", i / 2 + 1), Some(&s)), vec![])
        }).collect();
        LayoutInputNode::element(1, "div", s, children)
    };
    let [(_, a), (tree, b)] = [20, 120].map(|items| layout(&grid(items)));
    assert_eq!(tree.border_box(LayoutNodeId(10)), Some(Rect::new(0.0, 0.0, 100.0, 10.0)));
    assert_eq!(tree.border_box(LayoutNodeId(13)), Some(Rect::new(100.0, 10.0, 200.0, 10.0)));
    println!("grid: {a} allocations for 20 items, {b} for 120");
    assert!(b - a.min(b) <= 2 * 100, "{} allocations for 100 more items", b - a);
}
