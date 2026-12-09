#![forbid(unsafe_code)]

//! CSS Box Alignment 3 §5.2: `align-content` on block containers and table
//! cells aligns all in-flow contents as one subject along the block axis, in
//! horizontal and vertical writing modes.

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

/// A `div` with an inline style and children, or a text run. Nodes are
/// numbered in document order from 0, text runs included.
enum N {
    El(String, Vec<N>),
    Text(&'static str),
}

fn n(style: impl Into<String>, children: Vec<N>) -> N {
    N::El(style.into(), children)
}

fn build(engine: &StyleEngine, vp: ViewportCtx, n: &N, parent: Option<&ComputedStyle>, next: &mut u32) -> LayoutInputNode {
    let id = *next;
    *next += 1;
    match n {
        N::Text(text) => LayoutInputNode::text(id, text),
        N::El(decl, children) => {
            let style = engine.compute_style(Div, parent, &parse_inline_style(decl), vp);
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

fn near(got: f32, want: f32, what: &str) {
    assert!((got - want).abs() < 0.01, "{what}: got {got}, want {want}");
}

#[test]
fn block_align_content_keywords_and_fallbacks() {
    // A 20px child in a 100px block: 80px of free space.
    for (kw, y) in [
        ("normal", 0.), ("start", 0.), ("flex-start", 0.), ("stretch", 0.), ("space-between", 0.),
        ("baseline", 0.), ("first baseline", 0.), ("center", 40.), ("space-around", 40.),
        ("space-evenly", 40.), ("end", 80.), ("flex-end", 80.), ("last baseline", 80.),
    ] {
        let t = layout(&n(format!("height:100px;align-content:{kw}"), vec![n("height:20px", vec![])]));
        near(rect(&t, 1).y, y, kw);
    }
}

#[test]
fn block_align_content_safe_vs_unsafe_and_scroll_container_overflow() {
    // A 60px child in a 40px block: -20px of free space.
    for (overflow, kw, y) in [
        ("visible", "center", -10.),
        ("visible", "safe center", 0.),
        ("visible", "end", -20.),
        ("visible", "safe end", 0.),
        ("visible", "space-around", 0.),
        ("visible", "space-evenly", 0.),
        ("visible", "last baseline", 0.),
        ("auto", "center", 0.),
        ("auto", "unsafe center", -10.),
    ] {
        let t = layout(&n("", vec![n(format!("height:40px;overflow:{overflow};align-content:{kw}"),
            vec![n("height:60px", vec![])])]));
        near(rect(&t, 2).y - rect(&t, 1).y, y, &format!("overflow: {overflow}; align-content: {kw}"));
    }
}

#[test]
fn block_align_content_suppresses_parent_child_margin_collapsing() {
    let tree = |kw: &str| layout(&n("", vec![n(format!("height:100px;align-content:{kw}"),
        vec![n("margin:10px 0;height:20px", vec![])])]));
    let center = tree("center");
    near(rect(&center, 1).y, 0., "center: no child margin collapses out of the container");
    near(rect(&center, 1).height, 100., "center: the container keeps its height");
    near(rect(&center, 2).y, 40., "center: the 40px subject (margins inside) sits at 30, the child 10px into it");
    let normal = tree("normal");
    near(rect(&normal, 1).y, 10., "normal: the child's top margin collapses through the container's top");
    near(rect(&normal, 2).y, 10., "normal: the child sits at the container's content top");
}

#[test]
fn block_align_content_updates_baselines_lines_and_abspos_static_pos() {
    // An inline-block's baseline is its last line box's (CSS 2.1 §10.8.1). One
    // 19.2px line centred in 60px sits 20.4px down.
    let t = layout(&n("", vec![
        N::Text("ab"),
        n("display:inline-block;height:60px;align-content:center", vec![N::Text("X")]),
    ]));
    let ib = t.find(LayoutNodeId(2)).unwrap();
    near(ib.lines[0].rect.y - ib.border_box.y, 20.4, "inline-block: its line is centred");
    near(ib.lines[0].baseline, t.find(LayoutNodeId(0)).unwrap().lines[0].baseline,
        "inline-block: the parent line aligns with the shifted last baseline");

    // Flex baseline alignment uses the first baseline.
    let t = layout(&n("display:flex;align-items:baseline", vec![
        n("height:60px;align-content:center", vec![N::Text("X")]),
        n("", vec![N::Text("Y")]),
    ]));
    near(t.find(LayoutNodeId(1)).unwrap().lines[0].baseline, t.find(LayoutNodeId(3)).unwrap().lines[0].baseline,
        "flex: both items share the shifted first baseline");
    near(rect(&t, 1).y, 0., "flex: the centred item has the deeper baseline and stays at the top");
    near(rect(&t, 3).y, 20.4, "flex: the plain item moves down to the shifted baseline");

    // An abspos box with auto insets takes its static position in the shifted subject.
    let abs = |inflow: Vec<N>| {
        let mut kids = inflow;
        kids.push(n("position:absolute;width:20px;height:20px", vec![]));
        let id = kids.len() as u32 + 1;
        let t = layout(&n("", vec![n("position:relative;height:100px;align-content:center", kids)]));
        rect(&t, id).y
    };
    near(abs(vec![]), 50., "abspos alone: the empty subject sits at the centre");
    near(abs(vec![n("height:20px", vec![])]), 60., "abspos after a 20px block: 40 + 20");
}

#[test]
fn block_align_content_vertical_lr_and_vertical_rl() {
    // Block children: a 20px-wide child in a 100px-wide vertical block.
    let x = |mode: &str, kw: &str, kids: Vec<N>| {
        let t = layout(&n(format!("writing-mode:{mode};width:100px;height:50px;align-content:{kw}"), kids));
        rect(&t, 1).x
    };
    let one = || vec![n("width:20px", vec![])];
    // 20px + 100px overflow the 100px block by 20px.
    let over = || vec![n("width:20px", vec![]), n("width:100px", vec![])];
    for (mode, start, center, end, safe_over, unsafe_over) in
        [("vertical-lr", 0., 40., 80., 0., -10.), ("vertical-rl", 380., 340., 300., 380., 390.)]
    {
        near(x(mode, "start", one()), start, &format!("{mode}: start"));
        near(x(mode, "center", one()), center, &format!("{mode}: center"));
        near(x(mode, "end", one()), end, &format!("{mode}: end"));
        near(x(mode, "safe center", over()), safe_over, &format!("{mode}: safe center on overflow keeps block-start"));
        near(x(mode, "center", over()), unsafe_over, &format!("{mode}: center on overflow spills both ways"));
    }

    // A nested vertical block keeps its child's block-start margin inside the subject.
    let nested = |kw: &str| layout(&n("writing-mode:vertical-lr;width:300px;height:50px", vec![
        n(format!("width:100px;align-content:{kw}"), vec![n("width:20px;margin-left:10px", vec![])]),
    ]));
    let center = nested("center");
    near(rect(&center, 1).x, 0., "nested center: no margin collapses out");
    near(rect(&center, 2).x, 45., "nested center: the 30px subject sits at 35, the child 10px into it");
    let normal = nested("normal");
    near(rect(&normal, 1).x, 10., "nested normal: the margin collapses through the block-start edge");
    near(rect(&normal, 2).x, 10., "nested normal: the child sits at the content edge");

    // Inline content: one 19.2px line in a 100px block size leaves 80.8px.
    let line_x = |mode: &str, kw: &str| {
        let t = layout(&n(format!("writing-mode:{mode};width:100px;height:50px;align-content:{kw}"), vec![N::Text("ab")]));
        t.find(LayoutNodeId(0)).unwrap().lines[0].rect.x
    };
    for (mode, sign) in [("vertical-lr", 1.), ("vertical-rl", -1.)] {
        let start = line_x(mode, "start");
        near(line_x(mode, "center") - start, sign * 40.4, &format!("{mode}: inline content centres"));
        near(line_x(mode, "end") - start, sign * 80.8, &format!("{mode}: inline content ends"));
    }
}

#[test]
fn table_cell_align_content_overrides_vertical_align() {
    // A 20px block in a 100px-tall cell, measured from the cell's top.
    let child_y = |cell: &str| {
        let t = layout(&n("", vec![n("display:table;height:100px", vec![n("display:table-row", vec![
            n(format!("display:table-cell;padding:0;{cell}"), vec![n("height:20px", vec![])]),
        ])])]));
        near(rect(&t, 3).height, 100., "the cell fills the row");
        rect(&t, 4).y - rect(&t, 3).y
    };
    near(child_y("vertical-align:top;align-content:center"), 40., "align-content: center wins over vertical-align: top");
    near(child_y("vertical-align:bottom;align-content:normal"), 80., "align-content: normal keeps vertical-align: bottom");
    near(child_y("vertical-align:top"), 0., "vertical-align: top alone");
}

#[test]
fn block_align_content_shifts_protruding_float_exclusions_consistently() {
    // A non-BFC 100px block centers a 20px block + 80px left float (subject height 20px -> align_dy = +40px).
    // The float fragment now spans y=40..120, protruding 20px past the container's bottom (y=100),
    // so a following sibling line at y=100..119.2 must wrap beside the shifted float at x=50!
    let t = layout(&n("width:200px", vec![
        n("height:100px;align-content:center", vec![
            n("float:left;width:50px;height:80px", vec![]),
            n("height:20px", vec![]),
        ]),
        n("", vec![N::Text("next")]),
    ]));
    near(rect(&t, 2).y, 40., "protruding float fragment shifts with align_dy");
    let sib = t.find(LayoutNodeId(4)).unwrap();
    near(sib.lines[0].rect.y, 100., "following sibling starts right below the 100px container");
    near(sib.lines[0].rect.x, 50., "following sibling line wraps around the shifted float exclusion");
}
