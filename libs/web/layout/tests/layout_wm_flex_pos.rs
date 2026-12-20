#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Point, Rect, Size};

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
    let vp = ViewportCtx { width: 180.0, height: 120.0, ..Default::default() };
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
fn vertical_row_wraps_percent_gaps_on_distinct_axes() {
    // The column gap is 10% of height, the row gap is 10% of width.
    let items = [("width:10px;height:20px;flex:none", ""); 3];
    for (flow, direction, x, y, next_x, next_y) in [
        ("row wrap", "ltr", 170., 0., 150., 25.),
        ("row-reverse wrap", "ltr", 170., 30., 150., 5.),
        ("row-reverse wrap-reverse", "rtl", 80., 0., 100., 25.),
    ] {
        let tree = scene(&format!("display:flex;writing-mode:vertical-rl;direction:{direction};flex-flow:{flow};width:100px;height:50px;gap:10%;align-content:flex-start"), &items);
        assert_eq!(rect(&tree, 1), Rect::new(x, y, 10., 20.), "{flow} first item");
        assert_eq!(rect(&tree, 2), Rect::new(x, next_y, 10., 20.), "{flow} main-axis gap");
        assert_eq!(rect(&tree, 3), Rect::new(next_x, y, 10., 20.), "{flow} cross-axis gap");
    }
    let tree = scene("display:flex;writing-mode:vertical-lr;width:80px;height:60px;column-gap:7px;align-items:start", &[
        ("flex:none;width:10px;height:20px", ""),
        ("flex:none;width:10px;height:20px;margin-left:9px", ""),
    ]);
    assert_eq!(rect(&tree, 2), Rect::new(9., 27., 10., 20.), "physical left margin and inline gap act on different axes");
}

#[test]
fn flex_static_position_uses_both_writing_spaces_and_safe_start() {
    let tree = scene("display:flex;position:relative;writing-mode:vertical-rl;direction:rtl;width:80px;height:60px;padding:3px 0;justify-content:flex-end", &[
        ("position:absolute;width:20px;height:12px;writing-mode:horizontal-tb;direction:ltr;align-self:self-start", ""),
        ("position:absolute;width:90px;height:12px;align-self:safe center", ""),
    ]);
    assert_eq!(rect(&tree, 1), Rect::new(100., 3., 20., 12.), "item self-start is physical left");
    assert_eq!(rect(&tree, 2), Rect::new(90., 3., 90., 12.), "safe overflow uses the container's right edge");
    let tree = scene("display:flex;position:relative;writing-mode:vertical-rl;width:80px;height:60px;justify-content:center", &[
        ("visibility:collapse;width:10px;height:10px", ""),
        ("position:absolute;width:20px;height:12px", ""),
    ]);
    assert_eq!(rect(&tree, 2), Rect::new(160., 24., 20., 12.), "a collapsed sibling preserves the static-position rectangle");
}

#[test]
fn positioned_insets_and_sticky_constraints_follow_the_containing_block() {
    let tree = scene("position:relative;display:flex;flex-direction:column;writing-mode:vertical-rl;direction:rtl;width:300px;height:240px", &[
        ("position:absolute;inset:10px;width:40px;height:20px;align-self:end;justify-self:start;writing-mode:horizontal-tb", ""),
        ("position:sticky;inset:30px;width:140px;height:100px;align-self:center", ""),
    ]);
    let cb = rect(&tree, 0);
    assert_eq!(cb, Rect::new(-120., -120., 300., 240.), "both start edges meet the viewport in vertical-rl RTL");
    let abs = rect(&tree, 1);
    assert_eq!(Rect::new(abs.x - cb.x, abs.y - cb.y, abs.width, abs.height), Rect::new(10., 210., 40., 20.),
        "justify-self acts on Y and align-self on X");
    let idx = tree.index_of(LayoutNodeId(2)).unwrap();
    let r = rect(&tree, 2);
    let shift = tree.sticky_offset(idx);
    assert_eq!(Point::new(r.x + shift.x, r.y + shift.y), Point::new(10., -10.), "the right and bottom constraints win inside the viewport");
}

#[test]
fn vertical_baselines_share_line_centers_with_synthesized_orthogonal_items() {
    let tree = scene("display:flex;position:relative;width:90px;height:100px;writing-mode:vertical-rl;align-items:first baseline", &[
        ("font:10px/10px monospace;white-space:pre", "foo\nbar"),
        ("width:30px;height:10px;writing-mode:horizontal-tb", ""),
    ]);
    let text = rect(&tree, 1);
    let orthogonal = rect(&tree, 2);
    assert_eq!(text.width, 20., "two vertical lines contribute their thickness to width");
    assert_eq!(text.right() - 5., orthogonal.x + 15., "first line meets the synthesized central baseline");

    let tree = scene("display:flex;position:relative;width:90px;height:100px;writing-mode:vertical-lr;align-items:last baseline", &[
        ("font:10px/10px monospace;white-space:pre", "foo\nbar"),
        ("width:30px;height:10px;writing-mode:horizontal-tb", ""),
    ]);
    assert_eq!(rect(&tree, 1).right() - 5., rect(&tree, 2).x + 15., "last line meets the synthesized central baseline");
}

#[test]
fn absolute_block_static_position_follows_the_previous_block_width() {
    let tree = scene("display:block;position:relative;writing-mode:vertical-rl;direction:rtl;width:100px;height:80px", &[
        ("display:block;width:24px;height:11px;margin-left:3px", ""),
        ("display:block;position:absolute;width:8px;height:7px", ""),
    ]);
    assert_eq!(rect(&tree, 2), Rect::new(145., 73., 8., 7.), "static block-start follows 24px of width and a 3px margin; inline-start is bottom");
}

#[test]
fn intrinsic_flex_width_follows_the_physical_axis() {
    let children = [("width:20px;height:7px;flex:none", ""), ("width:30px;height:7px;flex:none", "")];
    for (direction, expected) in [("column", 53.), ("row", 30.)] {
        let tree = scene(&format!("display:flex;writing-mode:vertical-rl;flex-direction:{direction};width:max-content;gap:3px 13px"), &children);
        assert_eq!(rect(&tree, 0).width, expected, "max-content width in a vertical {direction}");
    }
}

#[test]
fn vertical_atomic_inline_uses_its_height_as_the_advance() {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width: 150., height: 100., ..Default::default() };
    let style = |decl: &str, parent: Option<&ComputedStyle>| engine.compute_style(Div, parent, &parse_inline_style(decl), vp);
    let root = style("display:flex;writing-mode:vertical-rl;align-items:start;width:100px;height:80px;font:10px/0 monospace", None);
    let wrapper = style("display:block;flex:none", Some(&root));
    let atomic = style("display:inline-block;width:21px;height:8px", Some(&wrapper));
    let children = vec![LayoutInputNode::element(2, "span", atomic, vec![])];
    let input = LayoutInputNode::element(0, "div", root, vec![LayoutInputNode::element(1, "div", wrapper, children)]);
    let tree = compute_layout(&input, Size::new(vp.width, vp.height), &mut FixedTextMeasurer);
    assert_eq!(rect(&tree, 1), Rect::new(129., 0., 21., 8.), "the atomic advances by 8px and contributes 21px of line thickness");
}
