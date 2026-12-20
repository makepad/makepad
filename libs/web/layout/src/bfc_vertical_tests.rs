#![forbid(unsafe_code)]

use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, PropId};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

#[test]
fn vertical_projection_uses_block_margins_for_floats_and_line_baselines_for_atoms() {
    let mut vertical = ComputedStyle::default().anonymous_block();
    let inh = Arc::make_mut(&mut vertical.inherited);
    inh.font_size = 20.;
    inh.line_height = makepad_web_css::LineHeight::Px(20.);
    Arc::make_mut(inh.ext.get_or_insert_with(Default::default))
        .set_extra(PropId::WritingMode, Some("vertical-lr".into()));
    vertical.box_style.width = LengthOrAuto::px(100.);
    vertical.box_style.height = LengthOrAuto::px(200.);
    let mut float = vertical.clone();
    float.box_style.width = LengthOrAuto::px(10.);
    float.box_style.height = LengthOrAuto::px(10.);
    let mut atom = float.clone();
    float.box_style.float = makepad_web_css::Float::Left;
    float.box_style.margin.left = LengthOrAuto::px(3.);
    float.box_style.margin.right = LengthOrAuto::px(8.);
    atom.box_style.display = Display::InlineBlock;
    let ext = atom.box_style.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::AlignmentBaseline, Some("text-bottom".into()));
    ext.set_extra(PropId::BaselineShift, Some("2px".into()));
    let container = LayoutInputNode::element(1, "div", vertical, vec![
        LayoutInputNode::element(2, "div", float, vec![]),
        LayoutInputNode::text(3, "x"),
        LayoutInputNode::element(4, "span", atom, vec![]),
    ]);
    let root = LayoutInputNode::element(0, "body", ComputedStyle::default().anonymous_block(), vec![container]);
    let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
    assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().x, 3.);
    assert_eq!(tree.border_box(LayoutNodeId(4)).unwrap().x, 2., "raised from the line-under edge");
}

#[test]
fn vertical_child_lines_use_sibling_floats_until_their_block_end() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let mut vertical = ComputedStyle::default().anonymous_block();
        let inh = Arc::make_mut(&mut vertical.inherited);
        inh.font_size = 20.;
        inh.line_height = makepad_web_css::LineHeight::Px(20.);
        inh.white_space = makepad_web_css::WhiteSpace::Pre;
        Arc::make_mut(inh.ext.get_or_insert_with(Default::default))
            .set_extra(PropId::WritingMode, Some(mode.into()));
        let mut float = vertical.clone();
        float.box_style.float = makepad_web_css::Float::Left;
        float.box_style.width = LengthOrAuto::px(30.);
        float.box_style.height = LengthOrAuto::px(40.);
        let mut paragraph = vertical.clone();
        paragraph.box_style.padding.left = makepad_web_css::LengthPercentage::Px(10.);
        paragraph.box_style.padding.right = makepad_web_css::LengthPercentage::Px(10.);
        vertical.box_style.height = LengthOrAuto::px(200.);
        let container = LayoutInputNode::element(1, "div", vertical, vec![
            LayoutInputNode::element(2, "div", float, vec![]),
            LayoutInputNode::element(3, "div", paragraph, vec![LayoutInputNode::text(4, "a\nb")]),
        ]);
        let root = LayoutInputNode::element(0, "body", ComputedStyle::default().anonymous_block(), vec![container]);
        let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
        let lines = &tree.nodes.iter().find(|n| n.lines.len() == 2).unwrap().lines;
        assert_eq!([lines[0].rect.y, lines[1].rect.y], [40., 0.], "{mode}");
    }
}

#[test]
fn vertical_siblings_collapse_margins_in_the_parent_block_direction() {
    let vertical = |mode: &str, width: f32, left: f32, right: f32| {
        let mut s = ComputedStyle::default().anonymous_block();
        let ext = Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
        Arc::make_mut(ext).set_extra(PropId::WritingMode, Some(mode.into()));
        s.box_style.width = LengthOrAuto::px(width);
        s.box_style.height = LengthOrAuto::px(80.);
        s.box_style.margin.left = LengthOrAuto::px(left);
        s.box_style.margin.right = LengthOrAuto::px(right);
        s
    };
    for (parent, child, x1, x2) in [("vertical-lr", "vertical-rl", 12., 62.), ("vertical-rl", "vertical-lr", 150., 108.)] {
        let children = vec![
            LayoutInputNode::element(2, "div", vertical(child, 20., 12., 30.), vec![]),
            LayoutInputNode::element(3, "div", vertical(child, 30., 5., 8.), vec![]),
        ];
        let container = LayoutInputNode::element(1, "div", vertical(parent, 200., 0., 0.), children);
        let root = LayoutInputNode::element(0, "body", ComputedStyle::default().anonymous_block(), vec![container]);
        let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().x, x1, "{parent}");
        assert_eq!(tree.border_box(LayoutNodeId(3)).unwrap().x, x2, "{parent}");
    }
}

#[test]
fn bfc_vertical_grid_and_fieldset_do_not_stretch_to_horizontal_cb() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let root = ComputedStyle::default().anonymous_block();
        let mut vertical = root.clone();
        let ext = Arc::make_mut(&mut vertical.inherited).ext.get_or_insert_with(Default::default);
        Arc::make_mut(ext).set_extra(PropId::WritingMode, Some(mode.into()));
        let mut item = vertical.clone();
        item.box_style.width = LengthOrAuto::px(75.);
        item.box_style.height = LengthOrAuto::px(30.);
        for (tag, display) in [("div", Display::Grid), ("fieldset", Display::Block)] {
            let mut container = vertical.clone();
            container.box_style.display = display;
            container.box_style.height = LengthOrAuto::MinContent;
            let child = LayoutInputNode::element(2, "div", item.clone(), vec![]);
            let parent = LayoutInputNode::element(1, tag, container, vec![child]);
            let input = LayoutInputNode::element(0, "body", root.clone(), vec![parent]);
            let tree = compute_layout(&input, Size::new(800., 600.), &mut FixedTextMeasurer);
            let rect = tree.border_box(LayoutNodeId(1)).unwrap();
            assert_eq!(rect.width, 75., "{mode} {tag} takes its content block size");
            assert_eq!(rect.height, 30., "{mode} {tag} takes its intrinsic inline size");
        }
    }
}

#[test]
fn calc_size_stretch_height_evaluates_formula_not_raw_stretch() {
    for prop in [PropId::Height, PropId::MinHeight, PropId::MaxHeight] {
        let mut style = ComputedStyle::default().anonymous_block();
        let bs = &mut style.box_style;
        bs.ext.get_or_insert_with(Default::default).set_extra(prop, Some("calc-size(stretch, size * 0.75)".into()));
        let stretch = LengthOrAuto::Stretch(None);
        match prop {
            PropId::Height => bs.height = stretch,
            PropId::MinHeight => { bs.height = LengthOrAuto::px(10.); bs.limits_mut().min_height = stretch; }
            PropId::MaxHeight => { bs.height = LengthOrAuto::px(290.); bs.limits_mut().max_height = stretch; }
            _ => unreachable!(),
        }
        let mut child = ComputedStyle::default().anonymous_block();
        child.box_style.height = LengthOrAuto::Length(makepad_web_css::LengthPercentage::Percent(50.));
        let input = LayoutInputNode::element(0, "div", style, vec![LayoutInputNode::element(1, "div", child, vec![])]);
        let tree = compute_layout(&input, Size::new(300., 300.), &mut FixedTextMeasurer);
        assert_eq!(tree.root().unwrap().border_box.height, 225., "{prop:?}");
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().height, 112.5, "{prop:?} percentage basis");
    }
}

#[test]
fn replaced_forced_width_does_not_squash_definite_height_with_intrinsic_min_height() {
    use crate::bfc::{layout_box, Constraint, Ctx, WidthMode};
    let mut style = ComputedStyle::default().anonymous_block();
    style.box_style.height = LengthOrAuto::px(0.);
    style.box_style.limits_mut().min_height = LengthOrAuto::MaxContent;
    let mut input = LayoutInputNode::element(0, "img", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut input {
        replaced.intrinsic_size = Some(Size::new(50., 50.));
    }
    let b = crate::box_tree::build_box_tree(&input).unwrap();
    let mut ctx = Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(300., 200.),
        clamp: Default::default(), orthogonal_limit: None, frame: None, counter: Default::default(), fonts: Default::default(), named_scopes: Default::default() };
    let c = Constraint { cb_width: 300., cb_height: Some(200.), width: WidthMode::Forced(0.),
        forced_height: None, independent: true };
    assert_eq!(layout_box(&mut ctx, &b, &c).size, Size::new(0., 50.));
}

#[test]
fn a_flow_root_in_vertical_flow_stays_clear_of_the_floats_beside_it() {
    let root = ComputedStyle::default().anonymous_block();
    let mut vertical = root.clone();
    let ext = Arc::make_mut(&mut vertical.inherited).ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(PropId::WritingMode, Some("vertical-lr".into()));
    let mut container = vertical.clone();
    container.box_style.width = LengthOrAuto::px(200.);
    container.box_style.height = LengthOrAuto::px(300.);
    let mut float = vertical.clone();
    float.box_style.float = makepad_web_css::Float::Left;
    float.box_style.width = LengthOrAuto::px(50.);
    float.box_style.height = LengthOrAuto::px(100.);
    let mut block = vertical.clone();
    block.box_style.display = Display::FlowRoot;
    block.box_style.width = LengthOrAuto::px(40.);
    let children = vec![LayoutInputNode::element(2, "div", float, vec![]), LayoutInputNode::element(3, "div", block, vec![])];
    let container = LayoutInputNode::element(1, "div", container, children);
    let input = LayoutInputNode::element(0, "body", root, vec![container]);
    let tree = compute_layout(&input, Size::new(800., 600.), &mut FixedTextMeasurer);
    let rect = tree.border_box(LayoutNodeId(3)).unwrap();
    assert_eq!((rect.x, rect.y, rect.height), (0., 100., 200.));
}
