#![forbid(unsafe_code)]
use makepad_web_css::{AspectRatio, ComputedStyle, Display, FlexDirection, LengthOrAuto};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{FixedTextMeasurer, Size};

#[test]
fn row_ratio_minimum_and_basis_use_the_definite_height() {
    let px = LengthOrAuto::px;
    let layout = |width, height, item: &ComputedStyle| {
        let mut parent = ComputedStyle::default();
        parent.box_style.display = Display::Flex;
        parent.box_style.width = px(width);
        parent.box_style.height = height;
        let item = LayoutInputNode::element(1, "div", item.clone(), vec![]);
        let root = LayoutInputNode::element(0, "div", parent, vec![item]);
        let tree = compute_layout(&root, Size::new(300., 100.), &mut FixedTextMeasurer);
        tree.border_box(LayoutNodeId(1)).unwrap()
    };
    let mut item = ComputedStyle::default();
    item.box_style.display = Display::Block;
    item.box_style.limits_mut().aspect_ratio = AspectRatio { auto: false, ratio: Some((2., 1.)) };
    item.box_style.height = px(50.);
    assert_eq!(layout(60., LengthOrAuto::Auto, &item).width, 100., "ratio supplies the automatic minimum");
    item.box_style.limits_mut().min_width = px(0.);
    assert_eq!(layout(60., LengthOrAuto::Auto, &item).width, 60., "explicit minimum allows shrinkage");

    item.box_style.height = LengthOrAuto::Auto;
    item.box_style.limits_mut().aspect_ratio.ratio = Some((1., 1.));
    let r = layout(300., px(80.), &item);
    assert_eq!((r.width, r.height), (80., 80.), "stretched height supplies the flex basis");
    item.box_style.margin.top = LengthOrAuto::Auto;
    assert_eq!(layout(300., px(80.), &item).width, 0., "an auto cross margin disables stretch");
}

#[test]
fn ratio_minimum_uses_transferred_size_for_replaced_and_caps_nonreplaced_by_content() {
    let px = LengthOrAuto::px;
    for replaced in [false, true] {
        let mut s = ComputedStyle::default();
        s.box_style.display = Display::Block;
        s.box_style.height = px(24.);
        let content = LayoutInputNode::element(2, "div", s.clone(), vec![]);
        s.box_style.limits_mut().aspect_ratio = AspectRatio { auto: true, ratio: Some((2., 1.)) };
        s.box_style.width = if replaced { LengthOrAuto::Auto } else { px(100.) };
        s.box_style.height = if replaced { px(80.) } else { LengthOrAuto::Auto };
        let mut item = LayoutInputNode::element(1, "div", s, vec![content]);
        if replaced {
            if let LayoutInputNode::Element { replaced, .. } = &mut item {
                replaced.intrinsic_size = Some(Size::new(30., 20.));
            }
        }
        let mut parent = ComputedStyle::default();
        let bs = &mut parent.box_style;
        bs.display = Display::Flex;
        bs.flex_direction = if replaced { FlexDirection::Row } else { FlexDirection::Column };
        bs.width = px(10.);
        bs.height = px(10.);
        let root = LayoutInputNode::element(0, "div", parent, vec![item]);
        let tree = compute_layout(&root, Size::new(200., 100.), &mut FixedTextMeasurer);
        let r = tree.border_box(LayoutNodeId(1)).unwrap();
        if replaced {
            // Flexbox 1 §4.5: replaced item with aspect ratio and definite cross size 80px
            // transfers 80 * (30/20) = 120px as its automatic minimum width.
            assert_eq!(r.width, 120., "definite cross size transfers through natural ratio");
        } else {
            // CSSWG #6794: non-replaced flex item with preferred aspect-ratio and definite
            // cross size 100px uses max(transferred 100/(2/1)=50px, intrinsic content 24px) = 50px.
            assert_eq!(r.height, 50., "preferred aspect ratio floors automatic minimum");
        }
    }
}
