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
