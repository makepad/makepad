#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, Direction, Display, Float, LengthOrAuto, LengthPercentage, LineClamp, Overflow, TabSize, TextOverflow, TransformOp, WhiteSpace, WordBreak};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

fn block() -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = Display::Block;
    Arc::make_mut(&mut style.inherited).font_size = 10.0;
    style
}

fn layout(style: ComputedStyle, children: Vec<LayoutInputNode>, width: f32) -> PaintableTree {
    let root = LayoutInputNode::element(1, "div", style, children);
    compute_layout(&root, Size::new(width, 120.0), &mut FixedTextMeasurer)
}

fn lines(tree: &PaintableTree) -> Vec<String> {
    tree.nodes[0].lines.iter().map(|line| {
        line.items.iter().filter_map(|item| match item {
            LineItem::Text(t) => Some(t.text.as_str()),
            _ => None,
        }).collect()
    }).collect()
}

#[test]
fn unicode_transforms_apply_before_wrap_and_measurement() {
    let transform = |value: &str, text: &str, width| {
        let mut style = block();
        let inherited = Arc::make_mut(&mut style.inherited);
        let ext = Arc::make_mut(inherited.ext.get_or_insert_with(Default::default));
        ext.text_transform_css = Some(value.to_owned());
        lines(&layout(style, vec![LayoutInputNode::text(2, text)], width))
    };
    assert_eq!(transform("math-auto", "h", 60.0), ["ℎ"]);
    assert_eq!(transform("math-auto", "ϑ", 60.0), ["𝜗"]);
    assert_eq!(transform("math-auto", "ab", 60.0), ["ab"]);
    assert_eq!(transform("math-auto", "e\u{301}", 60.0), ["e\u{301}"]);
    assert_eq!(transform("full-width full-size-kana", "aｧ", 6.0), ["ａ", "ア"]);
    assert_eq!(transform("full-width", "abc", 12.0), ["ａｂ", "ｃ"]);
}

#[test]
fn break_spaces_preserves_wraps_and_measures_each_tab_from_its_line_start() {
    let mut style = block();
    let inherited = Arc::make_mut(&mut style.inherited);
    inherited.white_space = WhiteSpace::BreakSpaces;
    inherited.tab_size = TabSize::Spaces(4.0);
    let render = |style, text, width| layout(style, vec![LayoutInputNode::text(2, text)], width);
    assert_eq!(lines(&render(style.clone(), "ab   ", 18.0)), ["ab ", "  "]);
    assert_eq!(lines(&render(style.clone(), "a\u{2002}\u{2002}b", 12.0)), ["a\u{2002}", "\u{2002}b"]);
    assert_eq!(lines(&render(style.clone(), "a\u{202f}b", 12.0)), ["a\u{202f}b"]);
    assert_eq!(lines(&render(style.clone(), "a\u{1680}", 12.0)), ["a\u{1680}"]);
    assert_eq!(lines(&render(block(), "a\u{1680}", 12.0)), ["a"]);
    style.box_style.width = LengthOrAuto::MinContent;
    let min = render(style, "a  \t", 100.0);
    assert_eq!(min.nodes[0].content_box.width, 24.0, "the tab can start a min-content line");
}

#[test]
fn discretionary_hyphens_include_the_closing_edge_only_at_an_internal_break() {
    let mut root = block();
    root.box_style.width = LengthOrAuto::MinContent;
    let mut span = root.clone();
    span.box_style.display = Display::Inline;
    span.box_style.padding.right = LengthPercentage::Px(4.0);
    let make = |tail: &str| layout(root.clone(), vec![
        LayoutInputNode::element(2, "span", span.clone(), vec![LayoutInputNode::text(3, "ab\u{ad}")]),
        LayoutInputNode::text(4, tail),
    ], 100.0);
    let inside = make("cd");
    assert_eq!(inside.nodes[0].content_box.width, 22.0, "ab, hyphen, then the end padding");
    assert_eq!(lines(&inside), ["ab‐", "cd"]);
    assert_eq!(make("").nodes[0].content_box.width, 16.0, "terminal soft hyphen has no advance");
    let mut rtl_run = block();
    rtl_run.box_style.display = Display::Inline;
    let mut rtl_block = block();
    Arc::make_mut(&mut rtl_block.inherited).direction = Direction::Rtl;
    let bidi = layout(rtl_block, vec![
        LayoutInputNode::text(2, "אב"),
        LayoutInputNode::element(3, "span", rtl_run, vec![LayoutInputNode::text(4, "\u{ad}גד")]),
    ], 18.0);
    assert_eq!(lines(&bidi), ["‐בא", "דג"], "a separated hyphen belongs to the preceding RTL run");
}

#[test]
fn text_overflow_protects_the_first_visual_cluster_and_its_inline_box() {
    for direction in [Direction::Ltr, Direction::Rtl] {
        let mut root = block();
        let inherited = Arc::make_mut(&mut root.inherited);
        inherited.direction = direction;
        inherited.white_space = WhiteSpace::NoWrap;
        root.box_style.overflow_x = Overflow::Hidden;
        root.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
        let mut span = root.clone();
        span.box_style.display = Display::Inline;
        let tree = layout(root.clone(), vec![LayoutInputNode::element(2, "span", span,
            vec![LayoutInputNode::text(3, "e\u{301}e\u{301}")])], 9.0);
        let items = &tree.nodes[0].lines[0].items;
        let [LineItem::InlineBox { rect, .. }, LineItem::Text(first), LineItem::Text(marker)] =
            items.as_slice() else { panic!("expected a decorated cluster and ellipsis: {items:?}") };
        assert_eq!(first.text, "e\u{301}");
        assert_eq!(marker.text, "…");
        assert_eq!(rect.width, first.rect.width);
        if direction == Direction::Ltr {
            assert_eq!(first.rect.right(), marker.rect.x);
        } else {
            assert_eq!(first.rect.x, marker.rect.right());
        }
        let mut atom = block();
        atom.box_style.display = Display::InlineBlock;
        atom.box_style.width = LengthOrAuto::px(15.0);
        let tree = layout(root, vec![LayoutInputNode::element(2, "span", atom, vec![])], 9.0);
        let [LineItem::Atomic { .. }, LineItem::Text(marker)] = tree.nodes[0].lines[0].items.as_slice()
            else { panic!("expected the oversized atomic inline to stay on the line") };
        let rect = tree.border_box(LayoutNodeId(2)).unwrap();
        assert_eq!(rect.width, 15.0);
        if direction == Direction::Ltr {
            assert_eq!(rect.right(), marker.rect.x);
        } else {
            assert_eq!(rect.x, marker.rect.right());
        }
    }
}

#[test]
fn bidi_assigns_asymmetric_edges_once_in_visual_order() {
    let mut root = block();
    Arc::make_mut(&mut root.inherited).direction = Direction::Rtl;
    let mut span = root.clone();
    span.box_style.display = Display::Inline;
    Arc::make_mut(&mut span.inherited).direction = Direction::Ltr;
    span.box_style.padding.left = LengthPercentage::Px(2.0);
    span.box_style.padding.right = LengthPercentage::Px(7.0);
    let tree = layout(root, vec![
        LayoutInputNode::element(2, "span", span, vec![LayoutInputNode::text(3, "אa")]),
        LayoutInputNode::text(4, "b"),
    ], 100.0);
    let edges: Vec<_> = tree.nodes[0].lines[0].items.iter().filter_map(|item| {
        if let LineItem::InlineBox { node, rect } = item {
            let paint = &tree.nodes[*node].style.box_style.padding;
            Some((paint.left.clone(), paint.right.clone(), rect.width))
        } else {
            None
        }
    }).collect();
    assert_eq!(edges, [
        (LengthPercentage::Px(2.0), LengthPercentage::ZERO, 8.0),
        (LengthPercentage::ZERO, LengthPercentage::Px(7.0), 13.0),
    ]);
}

#[test]
fn clamped_transformed_float_keeps_its_transform_reference_box() {
    let mut root = block();
    root.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let mut float = block();
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(10.0);
    float.box_style.height = LengthOrAuto::px(50.0);
    float.box_style.fx_mut().transform.push(TransformOp::Rotate(0.5));
    let tree = layout(root, vec![
        LayoutInputNode::element(2, "div", float, vec![]),
        LayoutInputNode::text(3, "one two three"),
    ], 36.0);
    assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().height, 50.0);
    assert_eq!(tree.nodes[0].lines.len(), 1);
    assert!(tree.nodes[0].border_box.height < 50.0);
}

#[test]
fn nested_flow_root_lines_do_not_consume_the_outer_clamp() {
    let mut root = block();
    root.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let mut nested = block();
    nested.box_style.display = Display::ListItem;
    nested.box_style.ext.get_or_insert_with(Default::default).display_css = Some("flow-root list-item");
    let tree = layout(root, vec![
        LayoutInputNode::element(2, "li", nested, vec![LayoutInputNode::text(3, "aa bb cc")]),
        LayoutInputNode::element(4, "div", block(), vec![]),
        LayoutInputNode::element(5, "div", block(), vec![LayoutInputNode::text(6, "a")]),
        LayoutInputNode::element(7, "div", block(), vec![LayoutInputNode::text(8, "b")]),
    ], 18.0);
    assert_eq!(tree.find(LayoutNodeId(2)).unwrap().lines.len(), 3);
    assert_eq!(tree.find(LayoutNodeId(5)).unwrap().lines.len(), 1);
    assert_eq!(tree.border_box(LayoutNodeId(7)).unwrap().height, 0.0);
}

#[test]
fn block_ellipsis_uses_whole_typographic_units_in_each_direction() {
    for (text, kept) in [("ae\u{301}cd", "a"), ("אב\u{5bc}גד", "א")] {
        let mut root = block();
        Arc::make_mut(&mut root.inherited).word_break = WordBreak::BreakAll;
        root.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
        let tree = layout(root, vec![LayoutInputNode::text(2, text)], 18.0);
        assert_eq!(lines(&tree), [format!("{kept}…")], "a partial grapheme cannot fit before the ellipsis");
    }
    let mut root = block();
    Arc::make_mut(&mut root.inherited).white_space = WhiteSpace::BreakSpaces;
    root.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let tree = layout(root, vec![LayoutInputNode::text(2, "ab   cd")], 30.0);
    assert_eq!(lines(&tree), ["ab  …"], "each fitting preserved space stays before the block ellipsis");
}
