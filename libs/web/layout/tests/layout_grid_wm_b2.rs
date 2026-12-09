#![forbid(unsafe_code)]

//! CSS Grid in vertical writing modes: columns run along y, rows along x.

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

fn scene(container: &str, items: &[(&str, &str)]) -> PaintableTree {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width: 400.0, height: 300.0, ..Default::default() };
    let style = |decl: &str, parent: Option<&ComputedStyle>| {
        engine.compute_style(Div, parent, &parse_inline_style(decl), vp)
    };
    let parent = style(container, None);
    let children = items.iter().enumerate().map(|(i, (decl, text))| {
        let id = i as u32 + 1;
        let content = if text.is_empty() { vec![] } else { vec![LayoutInputNode::text(100 + id, *text)] };
        LayoutInputNode::element(id, "div", style(decl, Some(&parent)), content)
    }).collect();
    compute_layout(&LayoutInputNode::element(0, "div", parent, children), Size::new(vp.width, vp.height), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn columns_run_along_y_and_rows_along_x_in_flow_order() {
    let grid = "display:grid;grid-template-columns:30px 40px;grid-template-rows:50px 60px;width:200px;height:150px";
    let items = [("", ""); 3];
    for (mode, dir, first, second, third) in [
        ("vertical-lr", "ltr", (0., 0.), (0., 30.), (50., 0.)),
        ("vertical-rl", "ltr", (350., 0.), (350., 30.), (290., 0.)),
        ("vertical-lr", "rtl", (0., 120.), (0., 80.), (50., 120.)),
        ("sideways-lr", "ltr", (0., 120.), (0., 80.), (50., 120.)),
    ] {
        let tree = scene(&format!("{grid};writing-mode:{mode};direction:{dir}"), &items);
        let at = |(x, y), w, h| Rect::new(x, y, w, h);
        assert_eq!(rect(&tree, 1), at(first, 50., 30.), "{mode} {dir}: column 1 row 1");
        assert_eq!(rect(&tree, 2), at(second, 50., 40.), "{mode} {dir}: auto-placement fills the column axis first");
        assert_eq!(rect(&tree, 3), at(third, 60., 30.), "{mode} {dir}: the second row follows in the block direction");
    }
    // The flow-relative sizes of the grid itself resolve vertically.
    let tree = scene("display:grid;writing-mode:vertical-rl;inline-size:80px;block-size:50px", &[]);
    assert_eq!((rect(&tree, 0).width, rect(&tree, 0).height), (50., 80.), "inline-size is the height");
}

#[test]
fn self_and_content_alignment_follow_the_logical_axes() {
    let grid = "display:grid;grid-template-columns:100px;grid-template-rows:80px;width:200px;height:150px;writing-mode:vertical-rl";
    // justify-* aligns along the inline (y) axis, align-* along the block (x) axis from the right.
    let tree = scene(grid, &[("width:10px;height:20px;justify-self:end;align-self:start", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(390., 80., 10., 20.), "end is the bottom, block-start the right");
    let tree = scene(grid, &[("width:10px;height:20px;justify-self:center;align-self:end", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(320., 40., 10., 20.), "block-end of the row is its left edge");
    let tree = scene(grid, &[("width:10px;height:20px;margin-top:auto;margin-left:auto", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(390., 80., 10., 20.), "auto margins absorb the free space physically");
    let tree = scene(&format!("{grid};justify-content:center;align-content:end"), &[("", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(200., 25., 80., 100.), "content alignment moves the tracks");
    let tree = scene(&format!("{grid};direction:rtl;justify-content:start"), &[("", "")]);
    assert_eq!(rect(&tree, 1).y, 50., "rtl: inline-start is the bottom");
}

#[test]
fn items_of_vertical_lines_transpose_their_horizontal_size() {
    // The same item, laid out in auto tracks, swaps its width and height
    // between a horizontal and a vertical grid: its lines run along y.
    let item = [("", "XXXX")];
    let grid = "display:grid;place-items:start";
    let h = rect(&scene(grid, &item), 1);
    let tree = scene(&format!("{grid};writing-mode:vertical-lr"), &item);
    let v = rect(&tree, 1);
    assert!(h.width > h.height, "the horizontal item is a wide line");
    assert_eq!((v.width, v.height), (h.height, h.width), "the vertical item is a tall line");
    assert_eq!(rect(&tree, 0).height, h.width, "the grid's inline size is the column of lines");
    // An orthogonal (vertical) item in a horizontal grid is a tall line too.
    let tree = scene(grid, &[("writing-mode:vertical-rl", "XXXX")]);
    assert_eq!((rect(&tree, 1).width, rect(&tree, 1).height), (h.height, h.width), "orthogonal item");
}

#[test]
fn absolutely_positioned_items_use_vertical_grid_areas() {
    let grid = "display:grid;position:relative;grid-template-columns:30px 40px;grid-template-rows:50px 60px;\
                width:200px;height:150px;writing-mode:vertical-rl";
    let tree = scene(grid, &[("position:absolute;grid-column:2 / 3;grid-row:2 / 3;inset:0", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(290., 30., 60., 40.), "column 2 is y 30..70, row 2 is x 290..350");
    let tree = scene(grid, &[("position:absolute;grid-column:2 / 3;grid-row:auto;width:10px;height:10px", "")]);
    assert_eq!(rect(&tree, 1), Rect::new(390., 30., 10., 10.), "an auto row line is the padding edge; start is the right");
}
