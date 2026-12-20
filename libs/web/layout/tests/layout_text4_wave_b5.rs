#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, LineClamp, PropId, WhiteSpace};
use makepad_web_layout::{compute_layout, LayoutInputNode, LineItem, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

fn block() -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = Display::Block;
    Arc::make_mut(&mut style.inherited).font_size = 10.;
    style
}

fn property(style: &mut ComputedStyle, id: PropId, css: &str) {
    let inherited = Arc::make_mut(&mut style.inherited);
    Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
        .set_extra(id, Some(css.into()));
}

fn render(style: ComputedStyle, text: &str, width: f32) -> PaintableTree {
    let root = LayoutInputNode::element(1, "div", style, vec![LayoutInputNode::text(2, text)]);
    compute_layout(&root, Size::new(width, 120.), &mut FixedTextMeasurer)
}

fn contents(tree: &PaintableTree) -> Vec<String> {
    tree.nodes[0].lines.iter().map(|line| line.items.iter().filter_map(|item| match item {
        LineItem::Text(run) => Some(run.text.as_str()),
        _ => None,
    }).collect()).collect()
}

#[test]
fn anywhere_wraps_whole_graphemes_and_preserves_break_spaces() {
    let mut style = block();
    property(&mut style, PropId::LineBreak, "anywhere");
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::BreakSpaces;
    let tree = render(style, "e\u{301}  z", 6.);
    assert_eq!(contents(&tree), ["e\u{301}", " ", " ", "z"]);
}

#[test]
fn last_alignment_applies_at_forced_break_and_paragraph_end() {
    let mut style = block();
    property(&mut style, PropId::TextAlignLast, "center");
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::PreLine;
    let tree = render(style, "abc de\nf", 24.);
    assert_eq!(contents(&tree), ["abc", "de", "f"]);
    let starts: Vec<_> = tree.nodes[0].lines.iter().map(|line| match &line.items[0] {
        LineItem::Text(run) => run.rect.x,
        _ => panic!("expected a text run"),
    }).collect();
    assert_eq!(starts, [0., 6., 9.]);
}

#[test]
fn opening_punctuation_hangs_without_losing_its_glyph_advance() {
    let mut style = block();
    property(&mut style, PropId::HangingPunctuation, "first");
    let tree = render(style, "(a b", 18.);
    assert_eq!(contents(&tree), ["(a b"]);
    let LineItem::Text(first) = &tree.nodes[0].lines[0].items[0] else { panic!("missing text") };
    assert_eq!(first.rect.x, -6.);
}

#[test]
fn custom_discretionary_hyphen_only_appears_at_a_chosen_break() {
    let mut style = block();
    property(&mut style, PropId::HyphenateCharacter, "\"::\"");
    assert_eq!(contents(&render(style.clone(), "ab\u{ad}cde", 24.)), ["ab::", "cde"]);
    assert_eq!(contents(&render(style.clone(), "ab\u{ad}cde", 30.)), ["abcde"]);
    property(&mut style, PropId::HyphenateCharacter, "\"\"");
    assert_eq!(contents(&render(style, "ab\u{ad}cde", 18.)), ["ab", "cde"]);
}

#[test]
fn word_separator_transform_ignores_paragraph_edges_and_preserves_literal_spaces() {
    let mut style = block();
    property(&mut style, PropId::WordSpaceTransform, "ideographic-space");
    let tree = render(style, "\u{200b}a b\u{200b}c\u{200b}", 100.);
    assert_eq!(contents(&tree), ["a b　c"]);
}

#[test]
fn number_and_height_clamps_choose_their_own_cut_points() {
    let mut style = block();
    style.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(3), ellipsis: Some("…".into()) });
    style.box_style.limits_mut().max_height = LengthOrAuto::px(24.);
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::Pre;
    assert_eq!(contents(&render(style.clone(), "a\nb\nc\nd", 100.)), ["a", "b", "c…"]);
    style.box_style.misc_mut().std_line_clamp.as_mut().unwrap().lines = None;
    assert_eq!(contents(&render(style, "a\nb\nc\nd", 100.)), ["a", "b…"]);
}

#[test]
fn both_hanging_edges_are_excluded_from_intrinsic_width() {
    let mut style = block();
    style.box_style.width = LengthOrAuto::MaxContent;
    property(&mut style, PropId::HangingPunctuation, "first last");
    let tree = render(style, "(ab)", 100.);
    assert_eq!(tree.nodes[0].content_box.width, 12.);
    assert_eq!(contents(&tree), ["(ab)"]);
}

#[test]
fn float_padding_is_clipped_before_its_content_at_the_block_clamp_edge() {
    use makepad_web_css::{Float, LengthPercentage};
    use makepad_web_layout::LayoutNodeId;
    let mut style = block();
    style.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let mut float = block();
    float.box_style.float = Float::Left;
    float.box_style.width = LengthOrAuto::px(10.);
    float.box_style.height = LengthOrAuto::px(10.);
    float.box_style.padding.bottom = LengthPercentage::Px(8.);
    let root = LayoutInputNode::element(1, "div", style, vec![
        LayoutInputNode::element(2, "div", float, vec![]),
        LayoutInputNode::text(3, "one two three"),
    ]);
    let tree = compute_layout(&root, Size::new(36., 120.), &mut FixedTextMeasurer);
    let node = &tree.nodes[tree.index_of(LayoutNodeId(2)).unwrap()];
    assert_eq!(node.border_box.height, 12.);
    assert_eq!(node.content_box.height, 10.);
    assert_eq!(node.style.box_style.padding.bottom, LengthPercentage::Px(8.));
}
