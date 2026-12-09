#![forbid(unsafe_code)]

use makepad_web_css::{BoxStyle, ComputedStyle, Display, LengthOrAuto, LengthPercentage};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_paint::{hit_test, hit_test_indexed, PaintIndex};
use makepad_web_types::{FixedTextMeasurer, Point, Size};

#[test]
fn hit_test_skips_box_outside_rounded_border_corner() {
    let style = BoxStyle {
        display: Display::Block,
        width: LengthOrAuto::px(200.0),
        height: LengthOrAuto::px(200.0),
        border_radius: std::array::from_fn(|_| LengthPercentage::Px(100.0)),
        ..Default::default()
    };
    let child = LayoutInputNode::element(2, "div", ComputedStyle { box_style: style, ..Default::default() }, vec![]);
    let parent = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![child]);
    let tree = compute_layout(&parent, Size::new(220.0, 220.0), &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    for (p, id) in [(Point::new(20.0, 20.0), 1), (Point::new(100.0, 100.0), 2)] {
        assert_eq!(hit_test(&tree, p).map(|h| h.node), Some(LayoutNodeId(id)), "paint-order hit at {p:?}");
        assert_eq!(hit_test_indexed(&tree, &index, p).map(|h| h.node), Some(LayoutNodeId(id)), "indexed hit at {p:?}");
    }
}
