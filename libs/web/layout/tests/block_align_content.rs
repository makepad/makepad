#![forbid(unsafe_code)]

//! CSS Box Alignment 3 §5.2: `align-content` on block containers and table
//! cells aligns all in-flow contents as one subject along the block axis, in
//! horizontal and vertical writing modes. §6.1: `justify-self` on block-level
//! and absolutely positioned boxes, and the fragments of boxes broken across columns,
//! out-of-flow ones included.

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
        ("visible", "center", 0.),
        ("visible", "unsafe center", -10.),
        ("visible", "safe center", 0.),
        ("visible", "end", 0.),
        ("visible", "unsafe end", -20.),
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
        near(x(mode, "center", over()), safe_over, &format!("{mode}: default safe overflow"));
        near(x(mode, "unsafe center", over()), unsafe_over, &format!("{mode}: center on overflow spills both ways"));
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
fn block_alignment_contains_floats_and_isolates_their_exclusions() {
    for (kw, height, y, next_x) in [
        ("center", 100., 10., 0.),
        ("center", 60., 0., 0.),
        ("unsafe center", 60., -10., 0.),
        ("normal", 60., 0., 50.),
    ] {
        let t = layout(&n("width:200px", vec![
            n(format!("height:{height}px;align-content:{kw}"), vec![
                n("float:left;width:50px;height:80px", vec![]),
                n("height:20px", vec![]),
            ]),
            n("", vec![N::Text("next")]),
        ]));
        near(rect(&t, 2).y, y, "the float contributes to the alignment subject");
        near(rect(&t, 3).y, y, "the block moves with the float");
        let sib = t.find(LayoutNodeId(4)).unwrap();
        near(sib.lines[0].rect.y, height, "following sibling starts below the container");
        near(sib.lines[0].rect.x, next_x, "only normal lets a float exclude following lines");
    }
}

#[test]
fn block_justify_self_sizes_fit_content_and_places_along_the_inline_axis() {
    // A 20px-wide child in a 100px block: 80px of free space.
    let place = |container: &str, item: &str| {
        let t = layout(&n(format!("width:100px;{container}"), vec![n(item.to_string(), vec![n("width:20px;height:10px", vec![])])]));
        rect(&t, 1)
    };
    for (kw, x) in [("start", 0.), ("center", 40.), ("end", 80.), ("left", 0.), ("right", 80.), ("self-end", 80.),
        ("flex-end", 80.), ("baseline", 0.)] {
        let r = place("", &format!("justify-self:{kw}"));
        near(r.width, 20., kw);
        near(r.x, x, kw);
    }
    for (kw, x) in [("start", 80.), ("self-start", 0.), ("left", 0.), ("end", 0.)] {
        near(place("direction:rtl", &format!("direction:ltr;justify-self:{kw}")).x, x, kw);
    }
    for kw in ["normal", "stretch", "auto"] {
        near(place("", &format!("justify-self:{kw}")).width, 100., kw);
    }
    near(place("justify-items:center", "").x, 40., "auto takes the parent's justify-items");
    near(place("", "justify-self:start;margin-left:auto").x, 80., "auto margins win");
    near(place("", "width:150px;justify-self:safe end").x, 0., "safe end overflows to start");
    near(place("", "width:150px;justify-self:unsafe end").x, -50., "unsafe end");
    // Vertical flow: the inline axis is y.
    let t = layout(&n("writing-mode:vertical-lr;height:100px", vec![n("justify-self:end", vec![n("width:10px;height:20px", vec![])])]));
    near(rect(&t, 1).height, 20., "vertical fit-content");
    near(rect(&t, 1).y, 80., "vertical end");
}

#[test]
fn block_justify_self_auto_under_an_inline_parent_and_explicit_stretch_of_orthogonal_flows() {
    // `justify-items` neither applies to the inline parent nor reaches past it.
    let t = layout(&n("width:100px;justify-items:end", vec![
        n("display:inline;justify-items:center", vec![n("min-width:10px;height:10px", vec![])]),
        n("", vec![n("width:20px;height:10px", vec![])]),
    ]));
    near(rect(&t, 2).width, 100., "block in inline stretches");
    near(rect(&t, 3).x, 80., "a block child takes justify-items");
    // An orthogonal flow shrinks to its contents unless `stretch` is explicit.
    for (kw, w) in [("normal", 10.), ("stretch", 100.)] {
        let t = layout(&n("width:100px", vec![n(format!("writing-mode:vertical-rl;justify-self:{kw}"), vec![n("width:10px;height:10px", vec![])])]));
        near(rect(&t, 1).width, w, kw);
    }
}

#[test]
fn abspos_alignment_overflow_stays_in_the_containing_block_unless_unsafe() {
    // CB 0..100, IMCB 20..90: centered, then kept inside the CB grown by the IMCB.
    for (width, kw, x) in [(20., "center", 45.), (80., "center", 15.), (95., "center", 5.), (120., "center", 0.),
        (95., "unsafe center", 7.5), (120., "unsafe center", -5.), (120., "safe end", 0.)] {
        let t = layout(&n("position:relative;width:100px;height:100px", vec![
            n(format!("position:absolute;left:20px;right:10px;justify-self:{kw}"), vec![n(format!("width:{width}px;height:10px"), vec![])]),
        ]));
        near(rect(&t, 1).x, x, &format!("{width} {kw}"));
    }
}

#[test]
fn a_box_broken_by_a_pushed_line_fills_the_rest_of_its_column() {
    // The 100px line does not fit below the 50px one, so it starts the second column.
    let t = layout(&n("width:100px;height:100px;columns:2;column-gap:0;column-fill:auto", vec![
        n("line-height:0", vec![
            n("display:inline-block;width:50px;height:50px", vec![]),
            n("display:inline-block;width:50px;height:100px", vec![]),
        ]),
    ]));
    let frags: Vec<Rect> = t.nodes.iter().filter(|p| p.id == Some(LayoutNodeId(1))).map(|p| p.border_box).collect();
    assert_eq!(frags.len(), 2, "{frags:?}");
    near(frags[0].height, 100., "first fragment reaches the column end");
    near(frags[1].x, 50., "second column");
    near(frags[1].height, 100., "second fragment");
}

#[test]
fn lines_of_an_absolutely_positioned_box_move_past_a_column_boundary() {
    // The second 20px line would straddle the 100px column end, so it and the
    // line after it start the second column.
    let line = || n("line-height:0", vec![n("display:inline-block;width:50px;height:20px", vec![])]);
    let multicol = |children| n("width:100px;height:100px;columns:2;column-gap:0;column-fill:auto",
        vec![n("position:relative", children)]);
    let t = layout(&multicol(vec![
        n("height:70px", vec![]),
        n("position:absolute;top:75px;left:0;width:50px", vec![line(), line(), line()]),
    ]));
    let at = |id| { let r = rect(&t, id); (r.x, r.y) };
    assert_eq!([at(5), at(7), at(9)], [(0., 75.), (50., 0.), (50., 20.)]);
    // The in-flow content ends at 30px, yet the column it ends in spans the full
    // 100px for the absolutely positioned box running on past it.
    let t = layout(&multicol(vec![
        n("height:30px", vec![]),
        n("position:absolute;top:20px;left:0;width:50px;height:150px", vec![]),
    ]));
    let frags: Vec<Rect> = t.nodes.iter().filter(|p| p.id == Some(LayoutNodeId(3))).map(|p| p.border_box).collect();
    assert_eq!(frags, [Rect::new(0., 20., 50., 80.), Rect::new(50., 0., 50., 70.)]);
    // A block whose first line must move has no break before that line, so the whole
    // block starts the next column; its containing block is an inline box here.
    let t = layout(&n("width:400px;height:100px;columns:2;column-gap:0;column-fill:auto;font-size:20px;line-height:30px", vec![
        n("height:60px", vec![]),
        n("", vec![N::Text("XX "), n("display:inline;position:relative", vec![N::Text("XX"),
            n("position:absolute;top:0;left:0;width:100px;line-height:20px", vec![
                n("", vec![N::Text("A")]), n("", vec![N::Text("B")]), n("", vec![N::Text("C")])])])]),
    ]));
    let frags = |id| t.nodes.iter().filter(|p| p.id == Some(LayoutNodeId(id))).map(|p| (p.border_box.x, p.border_box.y)).collect::<Vec<_>>();
    assert_eq!([frags(7), frags(9), frags(11)], [vec![(36., 65.)], vec![(236., 0.)], vec![(236., 20.)]]);
}

#[test]
fn absolute_stretch_only_transfers_a_definite_axis_through_the_ratio() {
    for (justify, align, w, h) in [
        ("start", "start", 20., 20.), ("stretch", "start", 40., 40.),
        ("start", "stretch", 50., 50.), ("stretch", "stretch", 40., 50.),
    ] {
        let t = layout(&n("position:relative;width:60px;height:60px", vec![
            n(format!("position:absolute;inset:5px 10px;justify-self:{justify};align-self:{align};\
                aspect-ratio:1;min-width:20px;min-height:20px"), vec![]),
        ]));
        assert_eq!(rect(&t, 1), Rect::new(10., 5., w, h));
    }
}

#[test]
fn vertical_stretch_respects_table_minima_and_parallel_percentages() {
    for h in [20.0f32, 60.] {
        let t = layout(&n("position:relative;width:40px;height:40px", vec![
            n("position:absolute;display:table;writing-mode:vertical-rl;inset:5px;align-self:stretch",
                vec![n(format!("width:10px;height:{h}px"), vec![])]),
        ]));
        near(rect(&t, 1).height, h.max(30.), "table inline size includes its cells");
    }
    for (align, size) in [("start", 20.), ("stretch", 50.)] {
        let t = layout(&n("position:relative;width:60px;height:60px", vec![
            n(format!("position:absolute;inset:5px 10px;justify-self:start;align-self:{align};writing-mode:vertical-rl"),
                vec![n("width:100%;height:100%;min-width:20px;min-height:20px;aspect-ratio:1", vec![])]),
        ]));
        near(rect(&t, 1).width, size, "child transfers only a definite axis");
        near(rect(&t, 1).height, size, "cyclic child percentage contributes its minimum");
    }
}

#[test]
fn anchored_container_exports_only_the_selected_fallback() {
    for (height, selected) in [(20, None), (80, Some("flip-block")), (300, None)] {
        let tree = layout(&n("position:relative;width:200px;height:200px", vec![
            n("anchor-name:--a;width:40px;height:40px;margin-top:0;position:relative;top:40px", vec![]),
            n(format!("position:absolute;position-anchor:--a;position-area:top;position-try-fallbacks:flip-block;                width:20px;height:{height}px;container-type:anchored"), vec![]),
        ]));
        let style = &tree.nodes[tree.index_of(LayoutNodeId(2)).unwrap()].style;
        let entry = makepad_web_css::ContainerEntry::new(style, None, None);
        assert!(entry.anchored);
        assert_eq!(entry.fallback.as_deref(), selected);
    }
}

#[test]
fn motion_transforms_share_geometry_and_leave_layout_coordinates_alone() {
    let point = |css: &str| {
        let t = layout(&n("position:relative;width:300px;height:200px", vec![
            n(format!("position:absolute;left:40px;top:20px;width:40px;height:20px;{css}"), vec![]),
        ]));
        assert_eq!(rect(&t, 1), Rect::new(40., 20., 40., 20.));
        makepad_web_css::map_point(t.node_transform(1).unwrap(), makepad_web_types::Point::new(60., 30.))
    };
    let beveled = layout(&n("position:relative;width:100px;height:100px;border-radius:50px;corner-shape:bevel", vec![
        n("width:10px;height:10px;offset-path:border-box;offset-distance:12.5%;offset-rotate:0deg", vec![]),
    ]));
    let m = beveled.node_transform(1).unwrap();
    near(m[4], 70., "halfway along a bevel");
    near(m[5], 20., "the top-right chord");
    let ray = point("offset-path:ray(90deg sides);offset-distance:50%");
    near(ray.x, 225., "halfway from the center to the right edge");
    near(ray.y, 100., "center line");
    let ellipse = point("offset-path:ellipse(100px 50px);offset-distance:-25%");
    near(ellipse.x, 150., "ellipse center x");
    near(ellipse.y, 50., "negative distance wraps to the top");
    let path = point("offset-path:path('M0 0 H100 V100 Z');offset-distance:60px;transform:translateX(10px)");
    near(path.x, 110., "the transform list follows the offset");
    near(path.y, 20., "path coordinates start at the box");
}
