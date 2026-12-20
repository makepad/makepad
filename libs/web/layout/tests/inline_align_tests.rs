#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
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

/// The box of a `<span>` styled `span` after "ab" in a block styled `block`,
/// and its top's distance below the first line's baseline.
fn span_box(block: &str, span: &str) -> (Rect, f32) {
    let engine = StyleEngine::new();
    let style = |decl: &str, parent: Option<&ComputedStyle>| {
        engine.compute_style(Div, parent, &parse_inline_style(decl), ViewportCtx::default())
    };
    let parent = style(&format!("display:block;font-size:20px;line-height:60px;{block}"), None);
    let span = LayoutInputNode::element(2, "span", style(&format!("display:inline;{span}"), Some(&parent)), vec![LayoutInputNode::text(3, "c")]);
    let root = LayoutInputNode::element(0, "div", parent, vec![LayoutInputNode::text(1, "ab"), span]);
    let tree = compute_layout(&root, Size::new(200.0, 200.0), &mut FixedTextMeasurer);
    let rect = tree.border_box(LayoutNodeId(2)).unwrap();
    let baseline = tree.nodes.iter().find_map(|n| n.lines.first()).expect("a line").baseline;
    (rect, rect.y - baseline)
}

#[test]
fn selected_face_changes_line_metrics_but_not_glyph_origin() {
    let mut engine = StyleEngine::new();
    engine.add_author_stylesheet(makepad_web_css::parse_stylesheet("
        @font-face { font-family: Example; src: local(Face); ascent-override: 100%; descent-override: 50%;
            line-gap-override: calc(20% + 10%); ascent-override: -1% }
        @font-face { font-family: Example; src: local(Digits); unicode-range: U+30-39 }
    "));
    let style = engine.compute_style(Div, None, &parse_inline_style("display:block; font:20px Example"), Default::default());
    let root = LayoutInputNode::element(0, "div", style, vec![LayoutInputNode::text(1, "abc")]);
    let tree = compute_layout(&root, Size::new(200.0, 200.0), &mut FixedTextMeasurer);
    let line = tree.nodes.iter().find_map(|n| n.lines.first()).unwrap();
    assert_eq!(line.rect.height, 36.0);
    assert_eq!(line.baseline - line.rect.y, 23.0);
    let makepad_web_layout::LineItem::Text(run) = &line.items[0] else { panic!() };
    assert_eq!(line.baseline - run.rect.y, 16.0);
}

#[test]
fn baseline_shift_and_alignment_baseline_move_inline_boxes() {
    let y = |span: &str| span_box("", span).1;
    assert_eq!(y("baseline-shift:10px"), y("") - 10.0, "a positive shift raises the box");
    assert_eq!(y("baseline-shift:-50%"), y("") + 30.0, "percentages are of the line height");
    assert!(y("font-size:10px;alignment-baseline:text-top") < y("font-size:10px"), "the smaller box rises to the text-over edge");
}

#[test]
fn inline_box_edges_in_a_vertical_line_are_line_relative() {
    let at = |span: &str| span_box("writing-mode:vertical-rl;height:200px", span).0;
    let plain = at("");
    assert_eq!(at("margin-top:7px").y, plain.y + 7.0, "the top margin is the inline-start margin");
    let sides = at("border-left:9px solid;border-right:9px solid");
    assert_eq!((sides.y, sides.height), (plain.y, plain.height), "left and right borders do not lengthen the line");
}

#[test]
fn baseline_source_picks_the_line_an_inline_block_sits_on() {
    let top = |source: &str| {
        let engine = StyleEngine::new();
        let style = |decl: &str, parent: Option<&ComputedStyle>| {
            engine.compute_style(Div, parent, &parse_inline_style(decl), ViewportCtx::default())
        };
        let parent = style("display:block;font-size:20px;line-height:20px", None);
        let block = style(&format!("display:inline-block;overflow:{};baseline-source:{source}",
            if source == "auto" { "visible" } else { "hidden" }), Some(&parent));
        let line = |id| LayoutInputNode::element(id, "div", style("display:block", Some(&block)),
            vec![LayoutInputNode::text(id + 1, "x")]);
        let lines = vec![line(3), line(5)];
        let root = LayoutInputNode::element(0, "div", parent,
            vec![LayoutInputNode::text(1, "ab"), LayoutInputNode::element(2, "span", block, lines)]);
        let tree = compute_layout(&root, Size::new(200.0, 200.0), &mut FixedTextMeasurer);
        let baseline = tree.nodes.iter().find_map(|n| n.lines.first()).expect("a line").baseline;
        tree.border_box(LayoutNodeId(2)).unwrap().y - baseline
    };
    // `auto` hangs the box from its second line, `first` from its first, also in
    // a scroll container.
    assert_eq!(top("first") - top("auto"), 20.0);
    assert_eq!(top("last"), top("auto"));
}
