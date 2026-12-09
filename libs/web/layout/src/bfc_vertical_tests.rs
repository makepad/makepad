#![forbid(unsafe_code)]

use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, PropId};
use makepad_web_types::{FixedTextMeasurer, Size};
use std::sync::Arc;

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
            PropId::MinHeight => { bs.height = LengthOrAuto::px(10.); bs.min_height = stretch; }
            PropId::MaxHeight => { bs.height = LengthOrAuto::px(290.); bs.max_height = stretch; }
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
    style.box_style.min_height = LengthOrAuto::MaxContent;
    let mut input = LayoutInputNode::element(0, "img", style, vec![]);
    if let LayoutInputNode::Element { intrinsic_size, .. } = &mut input {
        *intrinsic_size = Some(Size::new(50., 50.));
    }
    let b = crate::box_tree::build_box_tree(&input).unwrap();
    let mut ctx = Ctx { measurer: &mut FixedTextMeasurer, viewport: Size::new(300., 200.),
        clamp: Default::default(), fonts: Default::default() };
    let c = Constraint { cb_width: 300., cb_height: Some(200.), width: WidthMode::Forced(0.),
        forced_height: None, independent: true };
    assert_eq!(layout_box(&mut ctx, &b, &c).size, Size::new(0., 50.));
}
