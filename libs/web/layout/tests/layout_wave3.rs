#![forbid(unsafe_code)]
//! Wave 3 layout conformance tests: flexbox staticpos & intrinsic sizing,
//! intrinsic block/replaced keywords, grid abspos & unknown named lines,
//! CSS2 clearance/tables/block-in-inline/inline-relpos, line-clamp, and
//! cross-boundary text breaking.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Rect, Size};

#[derive(Clone, Copy)]
struct El(&'static str);

impl SelectorElement for El {
    fn local_name(&self) -> &str { self.0 }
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

enum N {
    El(u32, &'static str, &'static str, Vec<N>),
    Text(u32, &'static str),
    Img(u32, &'static str, f32, f32),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "div", css, kids) }
fn span(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "span", css, kids) }
fn text(id: u32, t: &'static str) -> N { N::Text(id, t) }

const VP: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
    match n {
        N::Text(id, t) => LayoutInputNode::text(*id, t),
        N::El(id, tag, css, kids) => {
            let style = engine.compute_style(El(tag), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::element(*id, tag, style, children)
        }
        N::Img(id, css, w, h) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "img".into(),
            style: engine.compute_style(El("img"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(Size::new(*w, *h)),
                content: Some(makepad_web_layout::PaintContent::Image(ImageHandle(1))),
                ..Default::default()
            },
            marker: None,
        },
    }
}

fn layout(root: &N) -> PaintableTree {
    let engine = StyleEngine::new();
    let input = build(&engine, root, None);
    compute_layout(&input, VP, &mut FixedTextMeasurer)
}

fn r(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node present")
}

#[test]
fn flex_abspos_staticpos_and_grid_within_min_height_column_flex() {
    // Flexbox §4.1 abspos static alignment + RTL mirroring.
    let tree = layout(&el(1, "display:flex;position:relative;width:100px;height:80px;justify-content:center;align-items:flex-end", vec![
        el(2, "position:absolute;width:20px;height:10px", vec![]),
    ]));
    assert_eq!(r(&tree, 2), Rect::new(40.0, 70.0, 20.0, 10.0));

    // CSSWG #4852: flexed grid inside a column flex container with min-height gets definite height.
    let tree = layout(&el(1, "display:flex;flex-direction:column;min-height:100px;width:100px", vec![
        el(2, "display:grid;flex:1", vec![
            el(3, "", vec![]),
        ]),
    ]));
    assert_eq!(r(&tree, 2).height, 100.0);
    assert_eq!(r(&tree, 3).height, 100.0);
}

#[test]
fn grid_abspos_unknown_named_lines_swap_before_padding_clamp() {
    let tree = layout(&el(1, "display:grid;position:relative;grid-template-columns:100px 200px;grid-template-rows:50px 150px;width:500px;height:300px;padding:15px", vec![
        el(2, "position:absolute;left:0;right:0;top:0;bottom:0;grid-column:foo / 3;grid-row:bar / 3", vec![]),
        el(3, "position:absolute;left:0;right:0;top:0;bottom:0;grid-column:foo / 1;grid-row:foo / 1", vec![]),
    ]));
    assert_eq!(r(&tree, 2), Rect::new(315.0, 215.0, 215.0, 115.0));
    assert_eq!(r(&tree, 3), Rect::new(15.0, 15.0, 515.0, 315.0));
}

#[test]
fn intrinsic_block_and_replaced_min_max_keywords() {
    // CSSWG #3973: min-height/max-height: max-content on blocks and grids.
    let tree = layout(&el(1, "width:200px", vec![
        el(2, "width:100px;height:0px;min-height:max-content", vec![el(3, "height:100px", vec![])]),
        el(4, "width:100px;height:200px;max-height:max-content", vec![el(5, "height:100px", vec![])]),
        el(6, "display:grid;grid-template-rows:100px;width:100px;height:0px;min-height:max-content", vec![]),
        N::Img(7, "display:block;width:100px;height:1000px;max-height:min-content", 10.0, 10.0),
        N::Img(8, "display:block;width:10px;height:100px;min-width:min-content", 10.0, 10.0),
    ]));
    assert_eq!(r(&tree, 2).height, 100.0);
    assert_eq!(r(&tree, 4).height, 100.0);
    assert_eq!(r(&tree, 6).height, 100.0);
    assert_eq!(r(&tree, 7).height, 100.0);
    assert_eq!(r(&tree, 8).width, 100.0);
}

#[test]
fn css2_clearance_empty_table_abspos_and_inline_relpos() {
    // CSS 2.1 §8.3.1 / §9.5.2: a cleared child's bottom margin does not collapse
    // with its parent's bottom margin.
    let tree = layout(&el(1, "width:200px", vec![
        el(2, "padding-top:1px;margin-bottom:30px", vec![
            el(3, "float:left;width:50px;height:40px", vec![]),
            el(4, "clear:left;margin-top:10px;margin-bottom:50px", vec![]),
        ]),
        el(5, "height:10px", vec![]),
    ]));
    assert_eq!(r(&tree, 2).height, 81.0);
    assert_eq!(r(&tree, 5).y, 111.0);

    // Out-of-flow child inside an otherwise empty display:table stays reachable.
    let tree = layout(&el(1, "display:table;table-layout:fixed", vec![
        el(2, "display:table-row-group;position:absolute;bottom:0;left:0", vec![
            el(3, "display:table-row", vec![
                el(4, "display:table-cell;width:100px;height:100px", vec![]),
            ]),
        ]),
    ]));
    assert_eq!(r(&tree, 2), Rect::new(0.0, 500.0, 100.0, 100.0));

    // Inline relative positioning shifts its text fragments.
    let tree = layout(&el(1, "width:200px;font-size:10px", vec![
        span(2, "position:relative;left:25px;top:15px", vec![text(3, "abc")]),
    ]));
    let text_rect = tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines[0].items.iter().find_map(|i| match i {
        LineItem::Text(t) => Some(t.rect),
        _ => None,
    }).unwrap();
    assert_eq!(text_rect.x, 25.0);
    assert!(text_rect.y >= 15.0);
}

#[test]
fn automatic_line_clamp_reads_the_stretched_grid_item_height() {
    let clamped = |style| layout(&el(1, "display:grid;grid-template-rows:20px;width:200px", vec![
        el(2, style, vec![el(3, "", vec![
            el(4, "height:100%;font-size:10px;line-height:20px;white-space:pre", vec![text(5, "A\nB\nC")]),
        ])]),
    ]));
    let stretched = clamped("line-clamp:auto;min-height:0");
    let fixed = clamped("line-clamp:auto;min-height:0;height:20px");
    assert_eq!(r(&stretched, 2).height, 20.);
    let lines = |tree: &PaintableTree| tree.find(LayoutNodeId(4)).unwrap().lines.len();
    assert_eq!(lines(&fixed), 1);
    assert_eq!(lines(&stretched), lines(&fixed));
}

#[test]
fn line_clamp_auto_zero_independent_bfc_and_scroll_overflow_float() {
    // line-clamp: auto with max-height: 0 clamps to 0 lines and 0 content height.
    let tree = layout(&el(1, "line-clamp:auto;max-height:0;width:100px;font-size:10px;padding:4px", vec![
        text(2, "line one line two line three"),
    ]));
    assert_eq!(r(&tree, 1).height, 8.0);
    assert!(tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines.is_empty());

    // Independent BFC (overflow:auto) child lines are skipped before clamp, and hidden after.
    let tree = layout(&el(1, "line-clamp:2;width:40px;font-size:10px", vec![
        el(2, "", vec![text(3, "aaaa")]),
        el(4, "overflow:auto", vec![text(5, "bbbb cccc")]),
        el(6, "", vec![text(7, "dddd eeee")]),
        el(8, "overflow:auto;height:50px", vec![text(9, "ffff")]),
    ]));
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(4)).unwrap()].lines.len(), 2);
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(6)).unwrap()].lines.len(), 1);
    assert_eq!(r(&tree, 8).height, 0.0);

    // Float bottom margin contributes to scrollHeight.
    let tree = layout(&el(1, "width:100px;height:100px;overflow:scroll", vec![
        el(2, "float:left;width:50px;height:200px;margin:10px", vec![]),
    ]));
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].scroll_size().height, 220.0);
}

#[test]
fn zwsp_breaks_across_inline_boundaries_and_text_indent_below_float() {
    // U+200B after </span> creates a break opportunity.
    let tree = layout(&el(1, "width:6px;font-size:10px", vec![
        span(2, "", vec![text(3, "X")]),
        text(4, "\u{200B}X"),
    ]));
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines.len(), 2);

    // Abspos before inline content ignores text-indent, while float fits on y=0.
    let tree = layout(&el(1, "position:relative;width:100px;height:100px;font-size:50px;line-height:50px;text-indent:50px", vec![
        el(2, "position:absolute;top:50px;width:50px;height:50px", vec![]),
        el(3, "float:left;width:100px;height:50px", vec![]),
        text(4, "x"),
    ]));
    assert_eq!(r(&tree, 2).x, 0.0);
    assert_eq!(r(&tree, 3).y, 0.0);
    assert_eq!(tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].lines[0].rect.y, 50.0);
}
