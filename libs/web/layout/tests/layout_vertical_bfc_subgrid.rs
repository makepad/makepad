#![forbid(unsafe_code)]

//! Block layout in vertical writing modes, orthogonal flow roots, and
//! vertical subgrids.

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

/// A `div` with an inline style and children, or a text run. Elements are
/// numbered in document order from 0; text runs take ids from 1000.
enum N {
    El(&'static str, Vec<N>),
    Text(&'static str),
}

fn build(engine: &StyleEngine, vp: ViewportCtx, n: &N, parent: Option<&ComputedStyle>, next: &mut u32) -> LayoutInputNode {
    match n {
        N::Text(text) => LayoutInputNode::text(1000 + *next, *text),
        N::El(decl, children) => {
            let style = engine.compute_style(Div, parent, &parse_inline_style(decl), vp);
            let id = *next;
            *next += 1;
            let children = children.iter().map(|c| build(engine, vp, c, Some(&style), next)).collect();
            LayoutInputNode::element(id, "div", style, children)
        }
    }
}

fn layout(root: &N) -> PaintableTree {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width: 400.0, height: 300.0, ..Default::default() };
    let input = build(&engine, vp, root, None, &mut 0);
    compute_layout(&input, Size::new(vp.width, vp.height), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

fn n(style: &'static str, children: Vec<N>) -> N {
    N::El(style, children)
}

#[test]
fn vertical_blocks_stack_along_x_and_collapse_block_margins() {
    // vertical-rl: block-start is the right edge. The first child's
    // block-end (left) margin collapses with the second's block-start
    // (right) margin; auto heights fill the inline size.
    let rl = layout(&n("writing-mode:vertical-rl;width:200px;height:100px", vec![
        n("width:30px;margin-left:10px", vec![]),
        n("width:40px;margin-right:20px", vec![]),
    ]));
    assert_eq!(rect(&rl, 1), Rect::new(370., 0., 30., 100.), "vertical-rl: the first block sits at the right and fills the height");
    assert_eq!(rect(&rl, 2), Rect::new(310., 0., 40., 100.), "vertical-rl: 10px and 20px block margins collapse to 20px");
    let lr = layout(&n("writing-mode:vertical-lr;width:200px;height:100px", vec![
        n("width:30px;margin-right:10px", vec![]),
        n("width:40px;margin-left:20px;height:40px;margin-top:auto;margin-bottom:auto", vec![]),
    ]));
    assert_eq!(rect(&lr, 1), Rect::new(0., 0., 30., 100.), "vertical-lr: the first block sits at the left");
    assert_eq!(rect(&lr, 2), Rect::new(50., 30., 40., 40.), "vertical-lr: collapsed 20px gap; auto inline margins center along y");
    let auto_width = layout(&n("writing-mode:vertical-lr;height:100px;padding-left:5px", vec![
        n("width:30px", vec![]),
        n("width:15px;margin-left:8px", vec![]),
    ]));
    assert_eq!(rect(&auto_width, 0).width, 58., "an auto block size wraps the stacked children");
}

#[test]
fn orthogonal_roots_shrink_to_fit_and_resolve_percentages_against_the_inline_size() {
    // CSS Sizing 3 / Writing Modes 4 §7.3: an orthogonal box contributes its
    // block size after layout at its fit-content inline size.
    let t = layout(&n("width:min-content", vec![
        n("writing-mode:vertical-rl", vec![n("margin-right:50%;width:50px;height:100px", vec![])]),
    ]));
    assert_eq!((rect(&t, 1).width, rect(&t, 1).height), (100., 100.), "inline size = max-content 100px; the 50% margin is half of it");
    assert_eq!(rect(&t, 0).width, 100., "the horizontal parent's min-content width is the orthogonal block size");
    assert_eq!(rect(&t, 2).x, 0., "vertical-rl: the margin sits on the right (block-start) edge");
    // stretch(): the block-axis argument resolves against the width, margins
    // against the containing block's inline size (its height).
    let s = layout(&n("writing-mode:vertical-lr;width:200px;height:100px", vec![
        n("width:stretch(75%);margin-right:50%", vec![]),
    ]));
    assert_eq!(rect(&s, 1).width, 100., "75% of 200px less a 50px margin");
}

#[test]
fn vertical_subgrids_inherit_tracks_and_orthogonal_items_size_against_standalone_rows() {
    // A vertical subgrid in a vertical grid: rows run from the right.
    let t = layout(&n("display:grid;writing-mode:vertical-rl;height:75px;width:90px", vec![
        n("display:grid;grid-template-columns:subgrid;width:75px", vec![n("width:50px;height:50px", vec![])]),
    ]));
    assert_eq!(rect(&t, 1), Rect::new(325., 0., 75., 75.), "the subgrid fills its column and sits at the right");
    assert_eq!(rect(&t, 2), Rect::new(350., 0., 50., 50.), "its item starts at the block-start (right) edge");
    // An orthogonal item measures its lines at the subgrid's own 1fr rows.
    let s = layout(&n("display:grid;width:min-content;font-size:25px;line-height:25px", vec![
        n("display:grid;grid-template-columns:subgrid;height:100px;grid-template-rows:repeat(4,1fr)", vec![
            n("writing-mode:vertical-lr", vec![N::Text("X X X X")]),
        ]),
    ]));
    assert_eq!(rect(&s, 2).width, 100., "four 25px lines at a 25px row");
    assert_eq!(rect(&s, 0).width, 100., "the grid's min-content width includes the orthogonal item");
}
