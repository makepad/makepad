#![forbid(unsafe_code)]
//! Slice 1 layout: block and inline formatting contexts, flexbox and
//! positioning, checked against hand-computed geometry. Text is measured
//! with `FixedTextMeasurer`: at 16 px a character is 9.6 px wide and a line
//! 19.2 px high.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintContent, PaintNode, PaintableTree,
};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Rect, Size};

/// An element that matches by tag only: enough for the UA sheet.
#[derive(Clone, Copy)]
struct El(&'static str);

impl SelectorElement for El {
    fn local_name(&self) -> &str {
        self.0
    }
    fn id(&self) -> Option<&str> {
        None
    }
    fn has_class(self, _: &str) -> bool {
        false
    }
    fn attr(&self, _: &str) -> Option<&str> {
        None
    }
    fn parent_element(self) -> Option<Self> {
        None
    }
    fn prev_element_sibling(self) -> Option<Self> {
        None
    }
    fn next_element_sibling(self) -> Option<Self> {
        None
    }
    fn first_element_child(self) -> Option<Self> {
        None
    }
    fn is_empty(self) -> bool {
        false
    }
    fn is_root(self) -> bool {
        false
    }
    fn pseudo_state(self) -> PseudoState {
        PseudoState::default()
    }
}

enum N {
    El(u32, &'static str, &'static str, Vec<N>),
    Text(u32, &'static str),
    /// An image with a natural size.
    Img(u32, &'static str, f32, f32),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N {
    N::El(id, "div", css, kids)
}

fn span(id: u32, css: &'static str, kids: Vec<N>) -> N {
    N::El(id, "span", css, kids)
}

fn text(id: u32, t: &'static str) -> N {
    N::Text(id, t)
}

const VIEWPORT: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VIEWPORT.width, height: VIEWPORT.height, dpi: 1.0, dark_mode: false };
    match n {
        N::Text(id, t) => LayoutInputNode::text(*id, t),
        N::El(id, tag, css, kids) => {
            let style = engine.compute_style(El(tag), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::element(*id, tag, style, children)
        }
        N::Img(id, css, w, h) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "img".to_string(),
            style: engine.compute_style(El("img"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: makepad_web_layout::TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(Size::new(*w, *h)),
                content: Some(makepad_web_layout::PaintContent::Image(ImageHandle(7))),
                ..Default::default()
            },
            marker: None,
        },
    }
}

fn layout(root: N) -> PaintableTree {
    let input = build(&StyleEngine::new(), &root, None);
    compute_layout(&input, VIEWPORT, &mut FixedTextMeasurer)
}

fn node(tree: &PaintableTree, id: u32) -> &PaintNode {
    tree.find(LayoutNodeId(id)).unwrap_or_else(|| panic!("no box for node {id}"))
}

fn bbox(tree: &PaintableTree, id: u32) -> Rect {
    node(tree, id).border_box
}

#[track_caller]
fn near(got: f32, want: f32, what: &str) {
    assert!((got - want).abs() < 0.05, "{what}: got {got}, want {want}");
}

#[track_caller]
fn rect_is(got: Rect, want: [f32; 4], what: &str) {
    let g = [got.x, got.y, got.width, got.height];
    assert!(
        g.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.05),
        "{what}: got {g:?}, want {want:?}"
    );
}

/// The text fragments of a block, line by line: (text, rect).
fn line_texts(n: &PaintNode) -> Vec<Vec<(String, Rect)>> {
    n.lines
        .iter()
        .map(|l| {
            l.items
                .iter()
                .filter_map(|i| match i {
                    LineItem::Text(t) => Some((t.text.clone(), t.rect)),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

#[test]
fn bfc_auto_margin_centering_and_margin_collapse() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(2, "width:200px;height:50px;margin:0 auto 20px", vec![]),
            el(3, "height:40px;margin-top:30px", vec![]),
            el(4, "", vec![el(5, "height:10px;margin:25px 0 15px", vec![])]),
            el(6, "height:5px;margin-top:10px", vec![]),
            el(7, "height:5px;margin-top:-5px", vec![]),
            el(8, "padding-top:1px", vec![el(9, "margin-top:10px;height:10px", vec![])]),
            el(10, "margin:40px 0", vec![]),
            el(11, "height:10px;margin-left:auto;width:100px", vec![]),
        ],
    ));
    rect_is(bbox(&tree, 1), [0.0, 0.0, 800.0, 246.0], "root spans the viewport and its content");
    rect_is(bbox(&tree, 2), [300.0, 0.0, 200.0, 50.0], "auto side margins centre a block");
    near(bbox(&tree, 3).y, 80.0, "sibling margins collapse to the larger (30, not 20 + 30)");
    near(bbox(&tree, 3).width, 800.0, "an auto-width block fills its container");
    rect_is(bbox(&tree, 4), [0.0, 145.0, 800.0, 10.0], "a child's margins collapse through its parent");
    near(bbox(&tree, 5).y, 145.0, "the child sits at its parent's top edge");
    near(bbox(&tree, 6).y, 170.0, "the child's bottom margin (15) beats the next top margin (10)");
    near(bbox(&tree, 7).y, 170.0, "a negative margin pulls the box up");
    rect_is(bbox(&tree, 8), [0.0, 175.0, 800.0, 21.0], "padding stops parent-child collapsing");
    near(bbox(&tree, 9).y, 186.0, "the child keeps its margin inside a padded parent");
    near(bbox(&tree, 11).y, 236.0, "an empty block's own margins collapse together (40, not 80)");
    near(bbox(&tree, 11).x, 700.0, "a single auto margin takes all the free space");
    near(tree.content_size.height, 246.0, "document height");
}

#[test]
fn box_sizing_border_vs_content_box() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(2, "width:100px;height:40px;padding:10px;border:5px solid black", vec![]),
            el(3, "box-sizing:border-box;width:100px;height:40px;padding:10px;border:5px solid black", vec![]),
            el(4, "width:500px;max-width:300px;height:1px", vec![]),
            el(5, "width:50%;height:1px", vec![]),
            el(6, "box-sizing:border-box;height:50px;padding:10px;min-height:80px", vec![]),
            el(7, "width:10px;min-width:60px;max-width:40px;height:1px", vec![]),
            el(8, "padding:0 10%;height:1px", vec![el(9, "height:1px", vec![])]),
        ],
    ));
    let a = node(&tree, 2);
    rect_is(a.border_box, [0.0, 0.0, 130.0, 70.0], "content-box: width excludes padding and border");
    rect_is(a.padding_box, [5.0, 5.0, 120.0, 60.0], "content-box padding box");
    rect_is(a.content_box, [15.0, 15.0, 100.0, 40.0], "content-box content box");
    let b = node(&tree, 3);
    rect_is(b.border_box, [0.0, 70.0, 100.0, 40.0], "border-box: width includes padding and border");
    rect_is(b.content_box, [15.0, 85.0, 70.0, 10.0], "border-box content box");
    near(bbox(&tree, 4).width, 300.0, "max-width caps width");
    near(bbox(&tree, 5).width, 400.0, "a percentage width resolves against the containing block");
    near(bbox(&tree, 6).height, 80.0, "min-height applies to the border box under border-box");
    near(bbox(&tree, 7).width, 60.0, "min-width wins over max-width");
    near(node(&tree, 9).border_box.x, 80.0, "percentage padding resolves against the container's width");
    near(node(&tree, 9).border_box.width, 640.0, "the child fills what the padding leaves");
}

#[test]
fn ifc_word_wrap_and_text_align() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(2, "width:100px", vec![text(20, "aaaa bbbb cccc dddd")]),
            el(3, "width:100px;text-align:center", vec![text(30, "aaaa bbbb cccc dddd")]),
            el(4, "width:100px;text-align:right", vec![text(40, "aaaa bbbb cccc")]),
            el(5, "width:300px", vec![text(50, "  hello \n  world  ")]),
            el(6, "line-height:30px", vec![text(60, "abc")]),
            el(
                7,
                "",
                vec![text(70, "ab "), el(71, "display:inline-block;width:50px;height:20px", vec![]), text(72, " cd")],
            ),
            el(8, "", vec![N::Img(80, "width:20px", 40.0, 30.0)]),
            el(9, "width:50px;white-space:nowrap", vec![text(90, "aaaa bbbb cccc")]),
            el(10, "", vec![text(100, "a"), N::El(101, "br", "", vec![]), text(102, "b")]),
            el(11, "width:200px", vec![text(110, "x "), span(111, "padding:0 5px", vec![text(112, "yy")]), text(113, " z")]),
            el(12, "width:48px;overflow-wrap:anywhere", vec![text(120, "abcdefghij")]),
        ],
    ));

    // Greedy wrapping: 4 characters are 38.4 px and a space 9.6 px, so two
    // words (86.4 px) fit in 100 px and a third does not.
    let p = node(&tree, 2);
    let lines = line_texts(p);
    assert_eq!(lines.len(), 2, "four words wrap into two lines");
    assert_eq!(lines[0][0].0, "aaaa bbbb", "the space at the end of a line is dropped");
    assert_eq!(lines[1][0].0, "cccc dddd");
    rect_is(lines[0][0].1, [0.0, 1.6, 86.4, 16.0], "first line: the em box sits inside the half-leading");
    rect_is(lines[1][0].1, [0.0, 20.8, 86.4, 16.0], "second line");
    near(p.border_box.height, 38.4, "two lines of 19.2 px");
    near(p.lines[0].baseline, 14.4, "baseline = half-leading + ascent");
    assert_eq!(
        match &p.lines[0].items[0] {
            LineItem::Text(t) => t.node,
            _ => None,
        },
        Some(LayoutNodeId(20)),
        "a fragment names its text node"
    );

    near(line_texts(node(&tree, 3))[0][0].1.x, 6.8, "text-align: center splits the free 13.6 px");
    let right = line_texts(node(&tree, 4));
    near(right[0][0].1.x, 13.6, "text-align: right moves the line to the right edge");
    near(right[1][0].1.x, 61.6, "each line is aligned on its own");

    let ws = line_texts(node(&tree, 5));
    assert_eq!(ws.len(), 1);
    assert_eq!(ws[0][0].0, "hello world", "white space collapses and is trimmed at both ends");
    near(ws[0][0].1.width, 105.6, "11 characters");

    let lh = node(&tree, 6);
    near(lh.border_box.height, 30.0, "line-height sets the line box height");
    near(line_texts(lh)[0][0].1.y - lh.border_box.y, 7.0, "the half-leading is (30 - 16) / 2");

    // An empty inline-block sits with its bottom on the baseline.
    let ib_line = node(&tree, 7);
    let ib = node(&tree, 71);
    near(ib_line.border_box.height, 24.8, "the line grows to the 20 px box plus the strut's descent");
    rect_is(ib.border_box, [28.8, ib_line.border_box.y, 50.0, 20.0], "the inline-block follows the text");
    near(line_texts(ib_line)[0][1].1.x, 78.8, "text continues after the inline-block");

    let img = node(&tree, 80);
    rect_is(img.border_box, [0.0, img.border_box.y, 20.0, 15.0], "a replaced box keeps its aspect ratio");
    assert_eq!(img.content, PaintContent::Image(ImageHandle(7)));

    assert_eq!(line_texts(node(&tree, 9)).len(), 1, "white-space: nowrap keeps one line");
    assert_eq!(line_texts(node(&tree, 10)).len(), 2, "<br> forces a line break");

    // An inline box: its padding moves the text, its fragment wraps it.
    let sp_line = node(&tree, 11);
    let sp = node(&tree, 111);
    assert_eq!(sp.content, PaintContent::Inline);
    rect_is(sp.border_box, [19.2, sp_line.border_box.y + 1.6, 29.2, 16.0], "the span covers its padding and text");
    let texts = &line_texts(sp_line)[0];
    near(texts[1].1.x, 24.2, "text starts after the span's left padding");
    near(texts[2].1.x, 48.4, "text after the span starts after its right padding");

    let split: Vec<String> = line_texts(node(&tree, 12)).into_iter().map(|l| l[0].0.clone()).collect();
    assert_eq!(split, ["abcde", "fghij"], "overflow-wrap: anywhere splits a word that fits no line");
}

#[test]
fn flexbox_row_grow_shrink_justify_align_gap() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(
                2,
                "display:flex;width:600px;gap:10px",
                vec![el(21, "flex:1;height:20px", vec![]), el(22, "flex:2;height:50px", vec![]), el(23, "width:90px", vec![])],
            ),
            el(
                3,
                "display:flex;width:300px",
                vec![el(31, "width:200px;height:10px", vec![]), el(32, "width:200px;height:10px;flex-shrink:3", vec![])],
            ),
            el(
                4,
                "display:flex;width:300px;justify-content:center",
                vec![el(41, "width:50px;height:10px", vec![]), el(42, "width:50px;height:10px", vec![])],
            ),
            el(
                5,
                "display:flex;width:300px;justify-content:space-between",
                vec![el(51, "width:50px;height:10px", vec![]), el(52, "width:50px;height:10px", vec![])],
            ),
            el(
                6,
                "display:flex;width:300px;height:100px;align-items:center",
                vec![
                    el(61, "width:50px;height:20px", vec![]),
                    el(62, "width:50px;height:20px;align-self:flex-end", vec![]),
                    el(63, "width:50px;align-self:stretch", vec![]),
                    el(64, "width:50px;height:20px;margin-left:auto", vec![]),
                ],
            ),
            el(7, "display:flex;width:300px", vec![el(71, "", vec![text(710, "abcd")]), el(72, "flex:1", vec![])]),
            el(
                8,
                "display:flex;width:300px;justify-content:flex-end;column-gap:20px",
                vec![el(81, "width:50px;height:10px", vec![]), el(82, "width:50px;height:10px", vec![])],
            ),
        ],
    ));

    // 600 - 2 gaps of 10 - 90 leaves 490 for the factors 1 and 2.
    rect_is(bbox(&tree, 21), [0.0, 0.0, 163.33, 20.0], "flex: 1 takes a third and keeps its own height");
    rect_is(bbox(&tree, 22), [173.33, 0.0, 326.67, 50.0], "flex: 2 takes two thirds, after the gap");
    rect_is(bbox(&tree, 23), [510.0, 0.0, 90.0, 50.0], "a fixed-width item with no height stretches to the line");
    near(bbox(&tree, 2).height, 50.0, "the container is as tall as its tallest item");

    // 100 px too many: shrink factors 1 and 3 on equal bases give 25 and 75.
    near(bbox(&tree, 31).width, 175.0, "flex-shrink: 1 gives up a quarter");
    near(bbox(&tree, 32).width, 125.0, "flex-shrink: 3 gives up three quarters");
    near(bbox(&tree, 32).x, 175.0, "the second item follows the shrunk first");

    near(bbox(&tree, 41).x, 100.0, "justify-content: center");
    near(bbox(&tree, 42).x, 150.0, "justify-content: center, second item");
    near(bbox(&tree, 51).x, 0.0, "justify-content: space-between, first item");
    near(bbox(&tree, 52).x, 250.0, "justify-content: space-between, last item");
    near(bbox(&tree, 81).x, 180.0, "justify-content: flex-end with a gap");
    near(bbox(&tree, 82).x, 250.0, "justify-content: flex-end, last item");

    let top = bbox(&tree, 6).y;
    near(bbox(&tree, 61).y - top, 40.0, "align-items: center");
    near(bbox(&tree, 62).y - top, 80.0, "align-self: flex-end");
    near(bbox(&tree, 63).y - top, 0.0, "align-self: stretch starts at the top");
    near(bbox(&tree, 63).height, 100.0, "align-self: stretch fills the container's height");
    near(bbox(&tree, 64).x, 250.0, "an auto margin takes the free main-axis space");

    near(bbox(&tree, 71).width, 38.4, "an item without a width takes its content's");
    near(bbox(&tree, 72).width, 261.6, "flex: 1 takes the rest");
}

#[test]
fn flexbox_wrap_and_column_direction() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(
                2,
                "display:flex;flex-wrap:wrap;width:250px;gap:4px 10px",
                vec![
                    el(21, "width:100px;height:30px", vec![]),
                    el(22, "width:100px;height:40px", vec![]),
                    el(23, "width:100px;height:30px", vec![]),
                ],
            ),
            el(
                3,
                "display:flex;flex-direction:column;width:200px;height:300px",
                vec![el(31, "flex:1", vec![]), el(32, "height:50px", vec![]), el(33, "height:20px;width:40px;align-self:center", vec![])],
            ),
            el(
                4,
                "display:flex;flex-direction:column;width:200px",
                vec![el(41, "height:30px", vec![]), el(42, "", vec![text(420, "hi")])],
            ),
            el(
                5,
                "display:flex;width:300px",
                vec![el(51, "width:50px;height:10px;order:2", vec![]), el(52, "width:70px;height:10px;order:1", vec![])],
            ),
            el(
                6,
                "display:flex;flex-direction:row-reverse;width:300px",
                vec![el(61, "width:50px;height:10px", vec![]), el(62, "width:70px;height:10px", vec![])],
            ),
            el(
                7,
                "display:flex;flex-direction:column-reverse;width:100px;height:100px",
                vec![el(71, "height:10px", vec![]), el(72, "height:20px", vec![])],
            ),
        ],
    ));

    // 100 + 10 + 100 fits in 250; the third item starts a second line.
    rect_is(bbox(&tree, 21), [0.0, 0.0, 100.0, 30.0], "wrap: first item");
    rect_is(bbox(&tree, 22), [110.0, 0.0, 100.0, 40.0], "wrap: second item on the first line");
    rect_is(bbox(&tree, 23), [0.0, 44.0, 100.0, 30.0], "wrap: third item below the tallest of line one");
    near(bbox(&tree, 2).height, 74.0, "wrap: two lines and the row gap");

    let top = bbox(&tree, 3).y;
    rect_is(bbox(&tree, 31), [0.0, top, 200.0, 230.0], "column: flex: 1 takes the free height, full width");
    rect_is(bbox(&tree, 32), [0.0, top + 230.0, 200.0, 50.0], "column: a fixed item follows");
    rect_is(bbox(&tree, 33), [80.0, top + 280.0, 40.0, 20.0], "column: align-self: center");

    let auto = bbox(&tree, 4);
    near(auto.height, 49.2, "an auto-height column is the sum of its items");
    near(bbox(&tree, 42).y - auto.y, 30.0, "column items stack");
    near(bbox(&tree, 42).height, 19.2, "a text item is one line high");

    near(bbox(&tree, 52).x, 0.0, "order: 1 comes first");
    near(bbox(&tree, 51).x, 70.0, "order: 2 comes second");
    near(bbox(&tree, 61).x, 250.0, "row-reverse starts at the right edge");
    near(bbox(&tree, 62).x, 180.0, "row-reverse runs leftwards");
    let rev = bbox(&tree, 7).y;
    near(bbox(&tree, 71).y - rev, 90.0, "column-reverse starts at the bottom");
    near(bbox(&tree, 72).y - rev, 70.0, "column-reverse runs upwards");
}

#[test]
fn absolute_and_relative_positioning() {
    let tree = layout(el(
        1,
        "",
        vec![
            el(2, "position:relative;top:10px;left:20px;height:30px", vec![]),
            el(3, "height:10px", vec![]),
            el(
                4,
                "position:relative;width:400px;height:200px;border:2px solid black",
                vec![
                    el(41, "position:absolute;top:10px;right:20px;width:50px;height:20px", vec![]),
                    el(42, "position:absolute;left:10px;right:30px;top:0;bottom:0", vec![]),
                    el(43, "height:25px", vec![]),
                    el(44, "position:absolute;width:10px;height:10px", vec![]),
                    el(45, "position:absolute;bottom:5px;left:50%", vec![text(450, "abcd")]),
                    el(46, "position:absolute;inset:0;margin:auto;width:100px;height:50px", vec![]),
                    el(47, "", vec![el(48, "position:absolute;top:0;left:0;width:5px;height:5px", vec![])]),
                ],
            ),
            el(5, "position:fixed;bottom:0;left:0;width:100px;height:40px", vec![]),
            el(6, "position:absolute;top:5px;right:0;width:30px;height:30px", vec![]),
        ],
    ));

    rect_is(bbox(&tree, 2), [20.0, 10.0, 800.0, 30.0], "relative: offset from the normal position");
    near(bbox(&tree, 3).y, 30.0, "relative: the following box does not move");

    // The containing block is the padding box of #4: (2, 42) 400 x 200.
    rect_is(bbox(&tree, 4), [0.0, 40.0, 404.0, 204.0], "the positioned ancestor");
    rect_is(bbox(&tree, 41), [332.0, 52.0, 50.0, 20.0], "absolute: top and right");
    rect_is(bbox(&tree, 42), [12.0, 42.0, 360.0, 200.0], "absolute: opposite insets stretch the box");
    rect_is(bbox(&tree, 44), [2.0, 67.0, 10.0, 10.0], "absolute: no insets keeps the static position");
    rect_is(bbox(&tree, 45), [202.0, 217.8, 38.4, 19.2], "absolute: shrink-to-fit, bottom and a percentage left");
    rect_is(bbox(&tree, 46), [152.0, 117.0, 100.0, 50.0], "absolute: auto margins centre on both axes");
    rect_is(bbox(&tree, 48), [2.0, 42.0, 5.0, 5.0], "absolute: skips a static parent for the positioned ancestor");
    near(bbox(&tree, 4).height, 204.0, "absolute children do not grow their container");

    let cb = tree.index_of(LayoutNodeId(4));
    assert_eq!(node(&tree, 41).parent, cb, "an absolute box hangs under its containing block");
    assert_eq!(node(&tree, 48).parent, cb, "also when its DOM parent is static");

    rect_is(bbox(&tree, 5), [0.0, 560.0, 100.0, 40.0], "fixed: against the viewport");
    assert_eq!(node(&tree, 5).parent, Some(0), "a fixed box hangs under the root");
    rect_is(bbox(&tree, 6), [770.0, 5.0, 30.0, 30.0], "absolute without a positioned ancestor: the viewport");
    near(bbox(&tree, 1).height, 244.0, "out-of-flow boxes take no space in the flow");
}

#[test]
fn css_grid_tracks_fr_repeat_minmax_and_auto_placement() {
    let tree = layout(el(1, "display:grid;width:500px;gap:10px;grid-template-columns:100px repeat(2,1fr) minmax(80px,auto);grid-auto-rows:20px;grid-auto-flow:dense", vec![
        el(2,"grid-column:1/-1",vec![]), el(3,"grid-column:span 2",vec![]),
        el(4,"grid-column:span 3",vec![]), el(5,"",vec![]), el(6,"",vec![]),
    ]));
    rect_is(bbox(&tree, 2), [0.,0.,500.,20.], "full explicit header");
    rect_is(bbox(&tree, 3), [0.,30.,255.,20.], "fixed and flexible span");
    rect_is(bbox(&tree, 4), [0.,60.,410.,20.], "span on following row");
    rect_is(bbox(&tree, 5), [265.,30.,145.,20.], "dense backfill");
    rect_is(bbox(&tree, 6), [420.,30.,80.,20.], "minmax column");
}

#[test]
fn css_grid_auto_fit_and_alignment() {
    let tree = layout(el(1, "display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:10px;grid-template-rows:100px;place-items:center", vec![
        el(2,"width:35px;height:20px",vec![]), el(3,"place-self:stretch",vec![]),
    ]));
    rect_is(bbox(&tree, 2), [180.,40.,35.,20.], "centered in 395px column");
    rect_is(bbox(&tree, 3), [405.,0.,395.,100.], "empty auto-fit columns collapse their gaps");
}

#[test]
fn table_empty_tracks_only_contribute_spacing_when_sized_or_fixed() {
    for (table, empty, expected) in [
        ("", "", 24.), ("", "width:0", 24.), ("", "width:12px", 38.),
        ("table-layout:fixed;width:1px", "", 26.),
    ] {
        let t = layout(N::El(1, "table", table, vec![
            N::El(2, "colgroup", "", vec![N::El(3, "col", "", vec![]), N::El(4, "col", empty, vec![])]),
            N::El(5, "tr", "", vec![N::El(6, "td", "padding:0;width:20px", vec![])]),
        ]));
        near(bbox(&t, 1).width, expected, "empty column and its spacing");
        if expected == 24. {
            near(bbox(&t, 4).x, bbox(&t, 6).right(), "merged column at the preceding cell edge");
            near(bbox(&t, 4).width, 0., "no phantom track");
        }
    }
}

#[test]
fn table_colspan_rowspan_thead_tfoot_and_border_collapse() {
    use makepad_web_layout::TableSpan;
    for (spacing, gap_x, gap_y) in [
        ("width:210px;border-spacing:6px 4px;table-layout:fixed",6.,4.),
        ("width:210px;border-spacing:6px 4px;table-layout:fixed;border-collapse:collapse",0.,0.),
    ] {
        let cell = |id| N::El(id,"td","padding:0;height:20px;vertical-align:middle",vec![]);
        let row = |id,kids| N::El(id,"tr","",kids);
        let fixture = N::El(1,"table",spacing,vec![
            N::El(2,"tfoot","",vec![row(3,vec![cell(4),cell(5)])]),
            N::El(6,"tbody","",vec![row(7,vec![cell(8),cell(9)]),row(10,vec![cell(11)])]),
            N::El(12,"thead","",vec![row(13,vec![cell(14)])]),
            N::El(15,"caption","height:10px",vec![]),
        ]);
        fn spans(n: &mut LayoutInputNode) {
            if let LayoutInputNode::Element { id, children, table_span, .. } = n {
                if id.0 == 8 { *table_span = TableSpan { cols: 1, rows: 0 } }
                if id.0 == 14 { table_span.cols = 2 }
                for child in children { spans(child) }
            }
        }
        let mut input = build(&StyleEngine::new(), &fixture, None);
        spans(&mut input);
        let t = compute_layout(&input, VIEWPORT, &mut FixedTextMeasurer);
        let (a,b,c,h,f) = (bbox(&t,8),bbox(&t,9),bbox(&t,11),bbox(&t,14),bbox(&t,4));
        near(h.y,10.+gap_y,"caption above header");
        near(h.width,210.-2.*gap_x,"header spans both columns");
        near(a.x,gap_x,"outer spacing"); near(a.y,h.bottom()+gap_y,"header before body");
        near(b.x,a.right()+gap_x,"cell spacing"); near(c.x,b.x,"row span reserves column");
        near(a.bottom(),c.bottom(),"rowspan zero ends at group boundary");
        near(f.y,c.bottom()+gap_y,"footer after body");
    }
}

#[test]
fn bfc_floats_line_shortening_clear_and_enclosure() {
    let words = "aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa";
    let tree = layout(el(1,"display:flow-root;width:320px;line-height:20px",vec![
        el(2,"float:left;width:120px;height:80px",vec![]), el(3,"float:right;width:100px;height:60px",vec![]),
        el(4,"",vec![text(6,words)]), el(5,"clear:left;height:1px",vec![]),
    ]));
    near(bbox(&tree,3).x,220.,"right float edge");
    let lines = &node(&tree,4).lines;
    assert!(lines.len() > 4);
    for line in lines {
        let r = line.rect;
        near(r.x, if r.y < 80. {120.} else {0.}, "left exclusion");
        let right = if r.y < 60. {220.} else {320.};
        near(r.right(), right, "right edge of the available float band");
    }
    let tree = layout(el(1,"display:flow-root",vec![el(2,"float:left;height:80px;width:20px",vec![]),
                                                    el(3,"clear:left;height:1px",vec![])]));
    near(bbox(&tree,3).y,80.,"clearance");
    near(bbox(&tree,1).height,81.,"BFC enclosure");

    let tree = layout(el(1, "display:flow-root;width:320px", vec![
        el(2,"float:left;width:120px;height:40px",vec![]),
        el(3,"",vec![el(4,"margin-top:60px",vec![text(5,"Below the float")])]),
    ]));
    near(bbox(&tree,4).y,60.,"nested collapsed margin");
    near(node(&tree,4).lines[0].rect.x,0.,"line below the float uses the final collapsed top");

    let tree = layout(el(1,"display:flow-root;width:320px",vec![
        el(2,"float:left;width:110px;height:80px",vec![]),
        el(3,"overflow:hidden;width:75%;height:25px",vec![]),
    ]));
    near(bbox(&tree,3).y,80.,"percentage-width BFC drops below the float");
    near(bbox(&tree,3).width,240.,"percentage uses full containing block");

}

#[test]
fn sticky_offset_and_transform_containing_block() {
    use makepad_web_types::Point;
    let mut t = layout(el(1,"height:1800px",vec![
        el(2,"height:500px",vec![el(3,"position:sticky;top:10px;margin-top:20px;height:30px",vec![])]),
        el(4,"transform:translate(40px,20px);height:60px",vec![
            el(5,"position:fixed;left:2px;top:3px;width:10px;height:8px",vec![])]),
    ]));
    let i = t.index_of(LayoutNodeId(3)).unwrap();
    assert_eq!(t.sticky_offset(i),Point::ZERO);
    let initial = t.bounding_client_rect(LayoutNodeId(5)).unwrap();
    near(initial.y,bbox(&t,4).y + 23.,"transformed fixed containing block");
    t.set_viewport_scroll(Point::new(0.,200.));
    near(t.bounding_client_rect(LayoutNodeId(3)).unwrap().y,10.,"sticky inset");
    near(t.bounding_client_rect(LayoutNodeId(5)).unwrap().y,initial.y-200.,"captured fixed follows document");
    t.set_viewport_scroll(Point::new(0.,700.));
    near(t.bounding_client_rect(LayoutNodeId(3)).unwrap().bottom(),bbox(&t,2).bottom()-700.,"sticky parent edge");
    let mut t = layout(el(1,"height:1800px",vec![
        el(2,"position:sticky;top:0;height:100px",vec![el(3,"position:sticky;top:10px;height:20px",vec![])]),
    ]));
    t.set_viewport_scroll(Point::new(0.,200.));
    near(t.bounding_client_rect(LayoutNodeId(3)).unwrap().y,10.,"nested sticky inset accounts for its parent's shift");
}
