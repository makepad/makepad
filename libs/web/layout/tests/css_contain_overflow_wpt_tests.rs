#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, CounterState, Display, LengthOrAuto, PropId};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Size};

fn block() -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = Display::Block;
    style
}

fn with_extra(mut style: ComputedStyle, prop: PropId, value: &str) -> ComputedStyle {
    style.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value.into()));
    style
}

#[test]
fn containment_skips_internal_table_boxes_and_size_containment_skips_tables() {
    let cases = [
        // display, has layout and paint containment, is sized as empty
        (Display::Block, true, true),
        (Display::TableCaption, true, true),
        (Display::Table, true, false),
        (Display::TableCell, true, false),
        (Display::TableRow, false, false),
    ];
    for (display, contains, sized) in cases {
        let mut style = with_extra(block(), PropId::Contain, "strict");
        style.box_style.display = display;
        let bs = &style.box_style;
        assert_eq!((bs.has_layout_containment(), bs.has_paint_containment()), (contains, contains), "{display:?}");
        assert_eq!(bs.contained_intrinsic_size(true, true).is_some(), sized, "{display:?}");
        assert!(bs.has_style_containment(), "{display:?}");
    }
}

#[test]
fn layout_containment_keeps_child_margins_inside_and_overflow_unscrollable() {
    let scroller_height = |contain: &str| {
        let mut scroller = with_extra(block(), PropId::Contain, "none");
        scroller.box_style.height = LengthOrAuto::px(50.);
        scroller.box_style.overflow_x = makepad_web_css::Overflow::Auto;
        scroller.box_style.overflow_y = makepad_web_css::Overflow::Auto;
        let mut boxed = with_extra(block(), PropId::Contain, contain);
        boxed.box_style.height = LengthOrAuto::px(20.);
        let mut tall = block();
        tall.box_style.height = LengthOrAuto::px(200.);
        let tall = LayoutInputNode::element(3, "div", tall, vec![]);
        let boxed = LayoutInputNode::element(2, "div", boxed, vec![tall]);
        let scroller = LayoutInputNode::element(1, "div", scroller, vec![boxed]);
        let root = LayoutInputNode::element(0, "div", block(), vec![scroller]);
        let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
        tree.find(LayoutNodeId(1)).unwrap().scroll_size().height
    };
    assert_eq!(scroller_height("none"), 200.);
    assert_eq!(scroller_height("layout"), 50.);
    assert_eq!(scroller_height("paint"), 50.);
}

#[test]
fn a_layout_contained_box_has_no_baseline_to_align_on() {
    let second_top = |contain: &str| {
        let mut flex = ComputedStyle::default();
        flex.box_style.display = Display::Flex;
        flex.box_style.align_items = makepad_web_css::AlignItems::Baseline;
        let mut contained = with_extra(block(), PropId::Contain, contain);
        contained.box_style.height = LengthOrAuto::px(100.);
        let item = |id, style| LayoutInputNode::element(id, "div", style, vec![LayoutInputNode::text(id + 10, "X")]);
        let root = LayoutInputNode::element(0, "div", flex, vec![item(1, block()), item(2, contained)]);
        let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
        (tree.border_box(LayoutNodeId(1)).unwrap().y, tree.border_box(LayoutNodeId(2)).unwrap().y)
    };
    assert_eq!(second_top("none"), (0., 0.));
    // Its bottom edge stands in for the baseline, so the text beside it drops.
    let (text, contained) = second_top("layout");
    assert!(text > 50. && contained == 0., "{text} {contained}");
}

#[test]
fn style_containment_scopes_counter_increments_and_quotes() {
    use makepad_web_css::{parse_inline_style, Content, StyleEngine, SelectorElement, PseudoState, ViewportCtx};
    #[derive(Clone, Copy)]
    struct El;
    impl SelectorElement for El {
        fn local_name(&self) -> &str { "div" }
        fn id(&self) -> Option<&str> { None }
        fn has_class(self, _: &str) -> bool { false }
        fn attr(&self, _: &str) -> Option<&str> { None }
        fn parent_element(self) -> Option<Self> { None }
        fn prev_element_sibling(self) -> Option<Self> { None }
        fn next_element_sibling(self) -> Option<Self> { None }
        fn first_element_child(self) -> Option<Self> { None }
        fn is_empty(self) -> bool { true }
        fn is_root(self) -> bool { false }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    }
    let engine = StyleEngine::new();
    let style = |css: &str| engine.compute_style(El, None, &parse_inline_style(css), ViewportCtx::default());
    let scoped = style("contain: style; counter-increment: n");
    let inside = style("counter-increment: n 2; content: counters(n, '.') open-quote");
    let after = style("content: counters(n, '.') open-quote");
    let text = |state: &CounterState, style: &ComputedStyle| match &style.box_style.misc.content {
        Content::Items(items) => state.text(items),
        other => panic!("{other:?}"),
    };
    let mut state = CounterState::default();
    state.enter(1, &scoped, false);
    state.enter(2, &inside, false);
    // The increment inside makes its own counter, nested in the element's.
    assert_eq!(text(&state, &inside), "1.2\u{201C}");
    state.leave(1);
    // Outside, neither that counter nor the open quotation is left.
    assert_eq!(text(&state, &after), "1\u{201C}");
}
