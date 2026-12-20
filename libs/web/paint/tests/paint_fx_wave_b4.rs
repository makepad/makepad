#![forbid(unsafe_code)]
//! Paint effects from layout to display items: `clip-path` reference boxes, `overflow-clip-margin`,
//! `object-view-box`, multi-layer SVG masks and `perspective` reaching only a box's children.

use makepad_web_css::{
    BackgroundImage, BoxStyle, ComputedStyle, Display, Edges, Filter, LengthOrAuto, LengthPercentage, MaskStyle, Overflow,
    Position, PropId, TransformOp,
};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_paint::{build_display_list, rasterize_display_list};
use makepad_web_types::{BorderRadii, Color, DisplayItem, EdgeSizes, FixedTextMeasurer, ImageHandle, Rect, Size};

const VIEW: Size = Size::new(400.0, 400.0);

fn with_extra(mut bs: BoxStyle, extras: &[(PropId, &str)]) -> BoxStyle {
    let ext = bs.ext.get_or_insert_with(Default::default);
    for (id, v) in extras {
        ext.set_extra(*id, Some((*v).to_owned()));
    }
    bs
}

fn each<T: Clone>(v: T) -> Edges<T> {
    Edges { top: v.clone(), right: v.clone(), bottom: v.clone(), left: v }
}

fn sized(w: f32, h: f32) -> BoxStyle {
    BoxStyle { display: Display::Block, width: LengthOrAuto::px(w), height: LengthOrAuto::px(h), ..Default::default() }
}

fn el(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: bs, ..Default::default() }, children)
}

/// The display items of a page holding `boxes` in a block root at the origin.
fn items(boxes: Vec<LayoutInputNode>) -> Vec<DisplayItem> {
    let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), boxes);
    build_display_list(&compute_layout(&root, VIEW, &mut FixedTextMeasurer), VIEW).items
}

fn clips(items: &[DisplayItem]) -> Vec<(Rect, BorderRadii)> {
    items.iter().filter_map(|i| match i {
        DisplayItem::PushClip { rect, radii } => Some((*rect, *radii)),
        _ => None,
    }).collect()
}

#[test]
fn clip_path_geometry_boxes_pick_the_reference_box_and_its_corners() {
    // A 50×50 box with a 10px border, 5px padding and 20px margin, rounded by 30px.
    let boxed = |clip: &str| {
        let bs = BoxStyle { border_width: EdgeSizes::all(10.0), padding: each(LengthPercentage::Px(5.0)), margin: each(LengthOrAuto::px(20.0)), ..sized(50.0, 50.0) }.with_paint(|g| {
            g.border_radius = [LengthPercentage::Px(30.0), LengthPercentage::ZERO, LengthPercentage::ZERO, LengthPercentage::ZERO];
            g.background_color = Color::BLACK;
        });
        clips(&items(vec![el(2, with_extra(bs, &[(PropId::ClipPath, clip)]), vec![])]))
    };
    // The border box is at (20, 20), 80×80.
    let [(rect, radii)] = boxed("border-box")[..] else { panic!("a box alone clips to it") };
    assert_eq!((rect, radii.tl), (Rect::new(20.0, 20.0, 80.0, 80.0), 30.0), "border box: the border radii");
    let [(rect, radii)] = boxed("padding-box")[..] else { panic!("padding-box clips") };
    assert_eq!((rect, radii.tl), (Rect::new(30.0, 30.0, 60.0, 60.0), 20.0), "padding box: radius less the border");
    let [(rect, radii)] = boxed("content-box")[..] else { panic!("content-box clips") };
    assert_eq!((rect, radii.tl, radii.tr), (Rect::new(35.0, 35.0, 50.0, 50.0), 15.0, 0.0), "content box: less the padding too");
    let [(rect, _)] = boxed("fill-box")[..] else { panic!("fill-box clips") };
    assert_eq!(rect, Rect::new(35.0, 35.0, 50.0, 50.0), "a CSS box's fill box is its content box");
    let [(rect, radii)] = boxed("margin-box")[..] else { panic!("margin-box clips") };
    assert_eq!(rect, Rect::new(0.0, 0.0, 120.0, 120.0), "margin box: the margins outside the border");
    assert_eq!((radii.tl, radii.tr), (50.0, 0.0), "r >= m grows by the margin; a square corner stays square");
    assert!(boxed("url(#nowhere)").is_empty(), "an SVG reference is not a box clip");
}

#[test]
fn overflow_clip_margin_moves_the_clip_edge_of_overflow_clip_only() {
    let clip_box = |overflow: Overflow, margin: &str| {
        let bs = BoxStyle {
            overflow_x: overflow,
            overflow_y: overflow,
            border_width: EdgeSizes::all(10.0),
            padding: each(LengthPercentage::Px(5.0)),
            ..sized(100.0, 100.0)
        };
        let child = el(3, (sized(300.0, 300.0)).with_paint(|g| g.background_color = Color::BLACK), vec![]);
        clips(&items(vec![el(2, with_extra(bs, &[(PropId::OverflowClipMargin, margin)]), vec![child])]))[0].0
    };
    // Border box (0, 0) 130×130; padding box (10, 10) 110×110; content box (15, 15) 100×100.
    assert_eq!(clip_box(Overflow::Clip, "8px"), Rect::new(2.0, 2.0, 126.0, 126.0), "padding box by default");
    assert_eq!(clip_box(Overflow::Clip, "content-box 2px"), Rect::new(13.0, 13.0, 104.0, 104.0));
    assert_eq!(clip_box(Overflow::Clip, "border-box"), Rect::new(0.0, 0.0, 130.0, 130.0));
    assert_eq!(clip_box(Overflow::Hidden, "border-box 20px"), Rect::new(10.0, 10.0, 110.0, 110.0), "hidden ignores it");
}

#[test]
fn object_view_box_takes_the_place_of_the_natural_size() {
    // A 100×50 picture whose view box is its right half, in a 100×100 box: `contain` fits the
    // 50×50 view box to 100×100, so the whole picture is drawn 200×100, shifted left by 100.
    let mut img = LayoutInputNode::element(
        2,
        "img",
        ComputedStyle {
            box_style: with_extra(
                (sized(100.0, 100.0)).with_misc(|g| g.object_fit = makepad_web_css::ObjectFit::Contain),
                &[(PropId::ObjectViewBox, "inset(0px 0px 0px 50%)")],
            ),
            ..Default::default()
        },
        vec![],
    );
    if let LayoutInputNode::Element { replaced, .. } = &mut img {
        replaced.intrinsic_size = Some(Size::new(100.0, 50.0));
        replaced.content = Some(makepad_web_layout::PaintContent::Image(ImageHandle(7)));
    }
    let list = items(vec![img]);
    let draw = list.iter().find_map(|i| match i {
        DisplayItem::DrawImage { rect, .. } => Some(*rect),
        _ => None,
    });
    assert_eq!(draw, Some(Rect::new(-100.0, 0.0, 200.0, 100.0)));
    assert_eq!(clips(&list), vec![(Rect::new(0.0, 0.0, 100.0, 100.0), BorderRadii::ZERO)], "the content edge clips");
}

#[test]
fn each_svg_mask_layer_is_its_own_reference() {
    let mask = MaskStyle {
        images: vec![BackgroundImage::Url("#a".into()), BackgroundImage::Url("#b".into())],
        ..Default::default()
    };
    let bs = (sized(40.0, 40.0)).with_paint(|g| g.background_color = Color::BLACK).with_fx(|g| g.mask = Some(std::sync::Arc::new(mask)));
    let ids: Vec<String> = items(vec![el(2, bs, vec![])]).into_iter().filter_map(|i| match i {
        DisplayItem::PushSvgMask(m) => Some(m.mask_id),
        _ => None,
    }).collect();
    assert_eq!(ids, ["b", "a"], "both layers read their `<mask>`, bottom first");
}

#[test]
fn perspective_reaches_children_not_their_descendants() {
    let turned = |id: u32, position: Position| {
        let bs = BoxStyle { position, ..sized(40.0, 40.0) }.with_paint(|g| g.background_color = Color::BLACK).with_fx(|g| g.transform = vec![TransformOp::TranslateZ(-50.0)]);
        el(id, bs, vec![])
    };
    let stage = |children: Vec<LayoutInputNode>| {
        let bs = BoxStyle { position: Position::Relative, ..sized(100.0, 100.0) };
        el(2, with_extra(bs, &[(PropId::Perspective, "100px")]), children)
    };
    let planes = |items: &[DisplayItem]| items.iter().filter(|i| matches!(i, DisplayItem::BeginPlane3D(_))).count();
    assert_eq!(planes(&items(vec![stage(vec![turned(3, Position::Static)])])), 1, "a child is projected");
    let siblings = items(vec![stage(vec![el(3, sized(10.0, 10.0), vec![]), turned(4, Position::Absolute)])]);
    assert_eq!(planes(&siblings), 1, "an abspos child remains a child after a static sibling");
    let plane = siblings.iter().find_map(|i| match i {
        DisplayItem::BeginPlane3D(p) => Some(p),
        _ => None,
    }).unwrap();
    assert_eq!(plane.matrix[15], 1.5, "a child at z = -50px has w = 1 - z / 100px");
    assert_eq!(planes(&items(vec![stage(vec![el(3, sized(10.0, 10.0), vec![turned(4, Position::Absolute)])])])), 0,
        "a grandchild painted under its containing block is not projected");
    let positioned = el(3, BoxStyle { position: Position::Absolute, ..sized(10.0, 10.0) }, vec![]);
    assert_eq!(planes(&items(vec![stage(vec![positioned, turned(4, Position::Absolute)])])), 1,
        "after a positioned sibling, which would contain it, an abspos box is a child");
}

#[test]
fn a_backdrop_filter_on_a_projected_plane_reads_what_lies_behind_it() {
    let yellow = Color::rgb(255, 255, 0);
    let card = (sized(100.0, 100.0)).with_fx(|g| {
        g.backdrop_filter = vec![Filter::Invert(1.0)];
        g.transform = vec![TransformOp::RotateAxis { axis: [0.0, 1.0, 0.0], angle: 45f32.to_radians() }];
    });
    let stage = with_extra((sized(100.0, 100.0)).with_paint(|g| g.background_color = yellow), &[(PropId::Perspective, "600px")]);
    let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![el(2, stage, vec![el(3, card, vec![])])]);
    let list = build_display_list(&compute_layout(&root, VIEW, &mut FixedTextMeasurer), VIEW);
    assert!(list.items.iter().any(|i| matches!(i, DisplayItem::BeginPlane3D(_))), "the card is a projected plane");
    let fb = rasterize_display_list(&list, &Default::default());
    assert_eq!(fb.pixel(50, 50), Color::rgb(0, 0, 255), "the yellow behind the card, inverted");
    assert_eq!(fb.pixel(2, 50), yellow, "the turned card leaves the stage's edge uncovered");
}
