#![forbid(unsafe_code)]
use makepad_web_css::{ComputedStyle, Direction, Display, LengthOrAuto, LengthPercentage, LineClamp, Overflow, Position, PropId, TextOverflow, WhiteSpace};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Point, Rect, Size};
use std::sync::Arc;

fn block() -> ComputedStyle {
    let mut style = ComputedStyle::default();
    style.box_style.display = Display::Block;
    style
}

fn element(id: u32, style: ComputedStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", style, children)
}

fn layout(children: Vec<LayoutInputNode>) -> PaintableTree {
    compute_layout(&element(0, block(), children), Size::new(300.0, 200.0), &mut FixedTextMeasurer)
}

fn sized(w: f32, h: f32) -> ComputedStyle {
    let mut style = block();
    style.box_style.width = LengthOrAuto::px(w);
    style.box_style.height = LengthOrAuto::px(h);
    style
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

fn extra(style: &mut ComputedStyle, prop: PropId, value: &str) {
    style.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value.to_owned()));
}

#[test]
fn text_overflow_rtl_and_custom_string_ellipsis() {
    let mut style = sized(48.0, 30.0);
    let inherited = Arc::make_mut(&mut style.inherited);
    inherited.direction = Direction::Rtl;
    inherited.white_space = WhiteSpace::NoWrap;
    inherited.font_size = 10.0;
    style.box_style.overflow_x = Overflow::Hidden;
    style.box_style.misc_mut().text_overflow = TextOverflow::Ellipsis;
    style.box_style.ext.get_or_insert_with(Default::default).text_overflow_str = Some("..".into());
    let mut run = style.clone();
    run.box_style = Default::default();
    run.box_style.display = Display::Inline;
    let render = |style| layout(vec![element(1, style,
        vec![element(2, run.clone(), vec![LayoutInputNode::text(3, "abcdefghijk")])])]);
    let tree = render(style.clone());
    style.box_style.misc_mut().text_overflow = TextOverflow::Clip;
    let clipped = render(style);
    let node = &tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()];
    let mark = node.lines[0].items.iter().find_map(|i| match i {
        LineItem::Text(t) if t.text == ".." => Some(t), _ => None,
    }).unwrap();
    assert_eq!(mark.rect.x, node.content_box.x);
    // Ellipsizing clips paint while the originating inline retains the whole run.
    let original = rect(&tree, 2);
    assert!(original.x < node.content_box.x);
    assert_eq!(original.right(), node.content_box.right());
    let control = &clipped.nodes[clipped.index_of(LayoutNodeId(1)).unwrap()];
    assert_eq!(node.scroll_size(), control.scroll_size());
    assert_eq!(original, rect(&clipped, 2));
    let visible = node.lines[0].items.iter().find_map(|i| match i {
        LineItem::Text(t) if t.text != ".." => Some(t), _ => None,
    }).unwrap();
    assert_eq!(visible.rect.x, mark.rect.right());
    assert_eq!(visible.rect.right(), node.content_box.right());
}

#[test]
fn line_clamp_auto_and_block_ellipsis_none() {
    let mut style = block();
    style.box_style.limits_mut().max_height = LengthOrAuto::px(25.0);
    style.box_style.misc_mut().std_line_clamp = Some(LineClamp { lines: None, ellipsis: None });
    Arc::make_mut(&mut style.inherited).font_size = 10.0;
    Arc::make_mut(&mut style.inherited).white_space = WhiteSpace::Pre;
    let tree = layout(vec![element(1, style, vec![LayoutInputNode::text(2, "one\ntwo\nthree")])]);
    let node = &tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()];
    let texts: Vec<_> = node.lines.iter().flat_map(|l| &l.items).filter_map(|i| match i {
        LineItem::Text(t) => Some(t.text.as_str()), _ => None,
    }).collect();
    assert_eq!(texts, ["one", "two"]);
    assert_eq!(node.content_box.height, 24.0);
}

#[test]
fn abspos_static_position_vertical_writing_modes() {
    for mode in ["vertical-lr", "vertical-rl", "sideways-lr", "sideways-rl"] {
        for dir in [Direction::Ltr, Direction::Rtl] {
            let mut parent = sized(150.0, 130.0);
            let inherited = Arc::make_mut(&mut parent.inherited);
            inherited.direction = dir;
            Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::WritingMode, Some(mode.into()));
            parent.box_style.position = Position::Relative;
            let mut child = sized(13.0, 17.0);
            child.inherited = parent.inherited.clone();
            child.box_style.position = Position::Absolute;
            let mut prev = sized(20.0, 30.0);
            prev.inherited = parent.inherited.clone();
            let tree = layout(vec![element(1, parent, vec![element(2, prev, vec![]), element(3, child, vec![])])]);
            let x = if mode.ends_with("-rl") { 150.0 - 20.0 - 13.0 } else { 20.0 };
            let y = if (dir == Direction::Rtl) ^ (mode == "sideways-lr") { 130.0 - 17.0 } else { 0.0 };
            assert_eq!(rect(&tree, 3), Rect::new(x, y, 13.0, 17.0), "{mode} {dir:?}");
        }
    }
}

#[test]
fn top_layer_static_rectangle_uses_the_viewport() {
    let mut parent = sized(80.0, 70.0);
    parent.box_style.position = Position::Relative;
    parent.box_style.margin.left = LengthOrAuto::px(30.0);
    let mut child = sized(20.0, 10.0);
    child.box_style.position = Position::Absolute;
    extra(&mut child, PropId::Overlay, "auto");
    let tree = layout(vec![element(1, parent, vec![element(2, sized(30.0, 30.0), vec![]), element(3, child, vec![])])]);
    assert_eq!(rect(&tree, 3), Rect::new(0.0, 0.0, 20.0, 10.0));
}

#[test]
fn sticky_nested_scroll_container_and_bottom_constraint() {
    let mut port = sized(160.0, 50.0);
    port.box_style.overflow_y = Overflow::Hidden;
    port.box_style.padding.top = LengthPercentage::Px(10.0);
    let mut sticky = sized(10.0, 15.0);
    sticky.box_style.position = Position::Sticky;
    sticky.box_style.pos_mut().inset.bottom = LengthOrAuto::px(5.0);
    let contents = element(3, sized(100.0, 100.0), vec![element(4, sized(10.0, 80.0), vec![]), element(5, sticky, vec![])]);
    let inner = element(2, port.clone(), vec![contents]);
    let mut tree = layout(vec![element(1, port, vec![inner, element(6, sized(10.0, 140.0), vec![])])]);
    let index = tree.index_of(LayoutNodeId(5)).unwrap();
    assert_eq!(tree.sticky_offset(index).y, -50.0);
    tree.set_scroll_offset(LayoutNodeId(1), Point::new(0.0, 20.0));
    assert_eq!(tree.sticky_offset(index).y, -50.0, "outer scrolling carries the inner port");
    tree.set_scroll_offset(LayoutNodeId(2), Point::new(0.0, 25.0));
    assert_eq!(tree.sticky_offset(index).y, -25.0);
}

#[test]
fn margin_trim_block_end_propagates_through_auto_wrapper() {
    let mut outer = block();
    outer.box_style.display = Display::FlowRoot;
    extra(&mut outer, PropId::MarginTrim, "block-end");
    let mut child = sized(10.0, 25.0);
    child.box_style.margin.bottom = LengthOrAuto::px(30.0);
    for (padding, expected) in [(0.0, 25.0), (1.0, 56.0)] {
        let mut wrapper = block();
        wrapper.box_style.padding.bottom = LengthPercentage::Px(padding);
        wrapper.box_style.margin.bottom = LengthOrAuto::px(40.0);
        let tree = layout(vec![element(1, outer.clone(), vec![element(2, wrapper, vec![element(3, child.clone(), vec![])])])]);
        assert_eq!(rect(&tree, 1).height, expected);
    }
}
