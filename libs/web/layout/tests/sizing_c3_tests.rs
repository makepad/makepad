#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, PropId};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Size};

#[test]
fn contain_intrinsic_auto_values_size_like_their_fallback() {
    let mut block = ComputedStyle::default();
    block.box_style.display = Display::Block;
    let cases = [
        (PropId::Contain, "size", "auto 25px", 25.),
        (PropId::Contain, "size", "25px", 25.),
        (PropId::Contain, "size", "auto none", 0.),
        (PropId::Contain, "size", "none", 0.),
        (PropId::ContentVisibility, "hidden", "auto 25px", 25.),
    ];
    let mut children = Vec::new();
    for (i, &(prop, value, intrinsic, _)) in cases.iter().enumerate() {
        let mut style = block.clone();
        let ext = style.box_style.ext.get_or_insert_with(Default::default);
        ext.set_extra(prop, Some(value.into()));
        ext.set_extra(PropId::ContainIntrinsicHeight, Some(intrinsic.into()));
        let mut content = block.clone();
        content.box_style.height = LengthOrAuto::px(80.);
        let child = LayoutInputNode::element(10 + i as u32, "div", content, vec![]);
        children.push(LayoutInputNode::element(1 + i as u32, "div", style, vec![child]));
    }
    let root = LayoutInputNode::element(0, "div", block, children);
    let tree = compute_layout(&root, Size::new(300., 200.), &mut FixedTextMeasurer);
    for (i, &(prop, value, intrinsic, height)) in cases.iter().enumerate() {
        let rect = tree.border_box(LayoutNodeId(1 + i as u32)).unwrap();
        assert_eq!(rect.height, height, "{prop:?}: {value}; contain-intrinsic-height: {intrinsic}");
    }
}
