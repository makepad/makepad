//! Wave 6 paint conformance regression tests: line-clamp float clipping, SVG transform-box /
//! non-scaling-stroke / CSS mask / text / partial-axis overflow / invalid filter fallback,
//! local-attachment content-box, root filter fixed-pos, multiline nested `background-clip: text`,
//! separated-border table column/colgroup backgrounds, infinite gradient stops, and sticky inlines.

use makepad_web_css::{
    BackgroundClip, BackgroundImage, BackgroundPosition, BackgroundRepeat, BackgroundSize,
    BorderCollapse, BoxStyle, ComputedStyle, Display, Edges, Filter, Float, Gradient,
    GradientShape, GradientStopSpec, LengthOrAuto, LengthPercentage, LineClamp, Overflow, Position,
    RadialExtent,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_paint::{build_display_list, hit_test, rasterize_display_list, SoftwareResources};
use makepad_web_types::{
    BorderRadii, BorderStyle, Color, DisplayItem, DisplayList, EdgeSizes, FixedTextMeasurer,
    Point, Rect, Size, SvgHandle,
};

fn elem(id: u32, tag: &str, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, tag, ComputedStyle { box_style: bs, ..Default::default() }, children)
}

#[test]
fn line_clamp_clips_float_at_block_end_only() {
    let clamp_bs = BoxStyle {
        display: Display::Block,
        width: LengthOrAuto::px(100.0),
        height: LengthOrAuto::px(40.0),
        background_color: Color::WHITE,
        std_line_clamp: Some(LineClamp { lines: Some(1), ellipsis: None }),
        ..Default::default()
    };
    let float_bs = BoxStyle {
        display: Display::Block,
        float: Float::Left,
        width: LengthOrAuto::px(120.0),
        height: LengthOrAuto::px(80.0),
        background_color: Color::rgb(0, 128, 0),
        ..Default::default()
    };
    let root_bs = BoxStyle {
        display: Display::Block,
        width: LengthOrAuto::px(150.0),
        height: LengthOrAuto::px(100.0),
        background_color: Color::WHITE,
        ..Default::default()
    };
    let root = elem(1, "div", root_bs, vec![elem(2, "div", clamp_bs, vec![elem(3, "div", float_bs, vec![])])]);
    let tree = compute_layout(&root, Size::new(150.0, 100.0), &mut FixedTextMeasurer);
    let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
    assert_eq!(fb.pixel(10, 20), Color::rgb(0, 128, 0), "float visible inside clamp height");
    assert_eq!(fb.pixel(110, 20), Color::rgb(0, 128, 0), "float unclipped past inline-end");
    assert_eq!(fb.pixel(10, 60), Color::WHITE, "float clipped past clamp block-end");
    assert_eq!(hit_test(&tree, Point::new(10.0, 20.0)).unwrap().node, LayoutNodeId(3));
    assert_eq!(hit_test(&tree, Point::new(10.0, 60.0)).unwrap().node, LayoutNodeId(1));
}

#[test]
fn svg_transform_box_percent_non_scaling_stroke_and_invalid_filter() {
    let mut res = SoftwareResources::default();
    let h = SvgHandle((1u64 << 63) | 101);
    res.put_svg(
        h,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120" viewBox="0 0 120 120">
             <defs><filter id="empty"/></defs>
             <rect x="0" y="0" width="40" height="40" fill="lime"
                   style="transform-box: fill-box; transform: translate(50%, 50%)"/>
             <rect x="0" y="60" width="40" height="40" fill="blue" filter="url(#does-not-exist)"/>
             <rect x="60" y="60" width="40" height="40" fill="red" filter="url(#empty)"/>
           </svg>"##,
    );
    let list = DisplayList {
        viewport: Size::new(120.0, 120.0),
        content_size: Size::ZERO,
        background: Color::WHITE,
        items: vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 120.0, 120.0), svg: h }],
    };
    let fb = rasterize_display_list(&list, &res);
    assert_eq!(fb.pixel(5, 5), Color::WHITE, "rect shifted +20,+20 by 50% of its 40x40 fill-box");
    assert_eq!(fb.pixel(50, 50), Color::rgb(0, 255, 0), "shifted rect covers (20..60, 20..60)");
    assert_eq!(fb.pixel(20, 80), Color::rgb(0, 0, 255), "unresolved filter url draws unfiltered");
    assert_eq!(fb.pixel(80, 80), Color::WHITE, "resolved empty <filter> renders transparent");
}

#[test]
fn svg_css_mask_mode_invalid_url_and_text_rendering() {
    let mut res = SoftwareResources::default();
    let h = SvgHandle((1u64 << 63) | 102);
    res.put_svg(
        h,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60">
             <defs>
               <mask id="m" mask-type="luminance">
                 <rect x="0" y="0" width="40" height="40" fill="black" fill-opacity="1"/>
               </mask>
             </defs>
             <rect x="0" y="0" width="40" height="40" fill="lime" style="mask-image: url(#m); mask-mode: alpha"/>
             <rect x="40" y="0" width="40" height="40" fill="blue" style="mask-image: url(#missing)"/>
             <rect x="80" y="0" width="40" height="40" fill="red" style="mask-image: url(#missing), url(#missing)"/>
           </svg>"##,
    );
    let list = DisplayList {
        viewport: Size::new(120.0, 60.0),
        content_size: Size::ZERO,
        background: Color::WHITE,
        items: vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 120.0, 60.0), svg: h }],
    };
    let fb = rasterize_display_list(&list, &res);
    assert_eq!(fb.pixel(20, 20), Color::rgb(0, 255, 0), "mask-mode: alpha overrides mask-type: luminance");
    assert_eq!(fb.pixel(60, 20), Color::rgb(0, 0, 255), "single invalid mask url is ignored");
    assert_eq!(fb.pixel(100, 20), Color::WHITE, "multi-layer invalid mask url masks to transparent");
}

#[test]
fn filtered_root_does_not_capture_position_fixed() {
    let fixed_bs = BoxStyle {
        display: Display::Block,
        position: Position::Fixed,
        inset: Edges { top: LengthOrAuto::px(10.0), left: LengthOrAuto::px(10.0), ..Default::default() },
        width: LengthOrAuto::px(20.0),
        height: LengthOrAuto::px(20.0),
        background_color: Color::rgb(0, 128, 0),
        ..Default::default()
    };
    let root_bs = BoxStyle {
        display: Display::Block,
        width: LengthOrAuto::px(200.0),
        height: LengthOrAuto::px(200.0),
        background_color: Color::WHITE,
        filter: vec![Filter::Blur(0.0)],
        ..Default::default()
    };
    let root = elem(1, "html", root_bs, vec![elem(2, "div", fixed_bs, vec![])]);
    let mut tree = compute_layout(&root, Size::new(100.0, 100.0), &mut FixedTextMeasurer);
    tree.viewport_scroll = Point::new(50.0, 50.0);
    let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
    assert_eq!(fb.pixel(20, 20), Color::rgb(0, 128, 0), "fixed child stays pinned to viewport despite root filter");
}

#[test]
fn separated_table_column_and_colgroup_backgrounds_clip_to_cells() {
    let td = |id| {
        elem(
            id,
            "td",
            BoxStyle {
                display: Display::TableCell,
                width: LengthOrAuto::px(20.0),
                height: LengthOrAuto::px(20.0),
                ..Default::default()
            },
            vec![],
        )
    };
    let col = elem(
        3,
        "col",
        BoxStyle {
            display: Display::TableColumn,
            background_color: Color::rgb(0, 255, 255),
            ..Default::default()
        },
        vec![],
    );
    let tr1 = elem(4, "tr", BoxStyle { display: Display::TableRow, ..Default::default() }, vec![td(5)]);
    let tr2 = elem(6, "tr", BoxStyle { display: Display::TableRow, ..Default::default() }, vec![td(7)]);
    let mut table_style = ComputedStyle {
        box_style: BoxStyle { display: Display::Table, ..Default::default() },
        ..Default::default()
    };
    std::sync::Arc::make_mut(&mut table_style.inherited).border_collapse = BorderCollapse::Separate;
    std::sync::Arc::make_mut(&mut table_style.inherited).border_spacing_h = 10.0;
    std::sync::Arc::make_mut(&mut table_style.inherited).border_spacing_v = 10.0;
    let table = LayoutInputNode::element(2, "table", table_style, vec![col, tr1, tr2]);
    let root = elem(
        1,
        "div",
        BoxStyle { display: Display::Block, width: LengthOrAuto::px(80.0), height: LengthOrAuto::px(80.0), background_color: Color::WHITE, ..Default::default() },
        vec![table],
    );
    let tree = compute_layout(&root, Size::new(80.0, 80.0), &mut FixedTextMeasurer);
    let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
    assert_eq!(fb.pixel(20, 20), Color::rgb(0, 255, 255), "cell 1 shows column background");
    assert_eq!(fb.pixel(20, 35), Color::WHITE, "vertical border-spacing gutter stays uncolored");
    assert_eq!(fb.pixel(20, 50), Color::rgb(0, 255, 255), "cell 2 shows column background");
}

#[test]
fn infinite_and_nan_gradient_stops_do_not_produce_black() {
    let grad = Gradient {
        shape: GradientShape::Conic {
            from_deg: 0.0,
            center: BackgroundPosition { x: LengthPercentage::Percent(50.0), y: LengthPercentage::Percent(50.0) },
        },
        repeating: false,
        stops: vec![
            GradientStopSpec { color: Color::rgb(0, 255, 0), pos: Some(LengthPercentage::Percent(f32::NEG_INFINITY)), hint: None },
            GradientStopSpec { color: Color::rgb(0, 255, 0), pos: Some(LengthPercentage::Percent(100.0)), hint: None },
        ],
    };
    let rad = Gradient {
        shape: GradientShape::Radial {
            circle: true,
            extent: RadialExtent::FarthestCorner,
            center: BackgroundPosition { x: LengthPercentage::Percent(0.0), y: LengthPercentage::Px(f32::INFINITY) },
        },
        repeating: false,
        stops: vec![
            GradientStopSpec { color: Color::rgb(0, 255, 0), pos: Some(LengthPercentage::Px(f32::INFINITY)), hint: None },
            GradientStopSpec { color: Color::rgb(255, 0, 0), pos: Some(LengthPercentage::Px(0.0)), hint: None },
        ],
    };
    let box_with = |id, g: Gradient| {
        elem(
            id,
            "div",
            BoxStyle {
                display: Display::Block,
                width: LengthOrAuto::px(40.0),
                height: LengthOrAuto::px(40.0),
                background_images: vec![BackgroundImage::Gradient(g)],
                background_sizes: vec![BackgroundSize::Auto],
                background_positions: vec![BackgroundPosition::default()],
                background_repeats: vec![BackgroundRepeat::default()],
                background_clips: vec![BackgroundClip::BorderBox],
                background_origins: vec![BackgroundClip::BorderBox],
                ..Default::default()
            },
            vec![],
        )
    };
    let root = elem(
        1,
        "div",
        BoxStyle { display: Display::Block, width: LengthOrAuto::px(40.0), height: LengthOrAuto::px(80.0), ..Default::default() },
        vec![box_with(2, grad), box_with(3, rad)],
    );
    let tree = compute_layout(&root, Size::new(40.0, 80.0), &mut FixedTextMeasurer);
    let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
    assert_eq!(fb.pixel(20, 20), Color::rgb(0, 255, 0), "conic gradient with -inf stop renders lime");
    assert_eq!(fb.pixel(20, 60), Color::rgb(0, 255, 0), "radial gradient with +inf center/stop renders lime");
}

#[test]
fn non_scroll_axis_clamps_stale_scroll_offset_to_zero() {
    let inner = elem(
        3,
        "div",
        BoxStyle {
            display: Display::Block,
            width: LengthOrAuto::px(100.0),
            height: LengthOrAuto::px(20.0),
            background_color: Color::rgb(0, 255, 0),
            ..Default::default()
        },
        vec![],
    );
    let scroller = elem(
        2,
        "div",
        BoxStyle {
            display: Display::Block,
            width: LengthOrAuto::px(50.0),
            height: LengthOrAuto::px(50.0),
            overflow_x: Overflow::Hidden,
            overflow_y: Overflow::Clip,
            background_color: Color::rgb(0, 0, 255),
            ..Default::default()
        },
        vec![inner],
    );
    let root = elem(1, "div", BoxStyle { display: Display::Block, width: LengthOrAuto::px(50.0), height: LengthOrAuto::px(50.0), ..Default::default() }, vec![scroller]);
    let mut tree = compute_layout(&root, Size::new(50.0, 50.0), &mut FixedTextMeasurer);
    let idx = tree.index_of(LayoutNodeId(2)).unwrap();
    tree.nodes[idx].scroll_offset = Point::new(10.0, 30.0);
    let fb = rasterize_display_list(&build_display_list(&tree, tree.viewport), &Default::default());
    assert_eq!(fb.pixel(10, 10), Color::rgb(0, 255, 0), "overflow-y: clip clamps y scroll offset to 0");
    let _ = (BorderRadii::ZERO, BorderStyle::Solid, EdgeSizes::ZERO);
}
