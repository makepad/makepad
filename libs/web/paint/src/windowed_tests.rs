//! Differential pixel-exact and hit-test equivalence tests for `PaintIndex`
//! and `build_display_list_windowed`.
#![forbid(unsafe_code)]

use crate::{
    build_display_list, build_display_list_windowed, hit_test, hit_test_indexed,
    rasterize_display_list, PaintIndex,
};
use makepad_web_css::{
    BoxStyle, ComputedStyle, Display, Edges, Filter, LengthOrAuto, LengthPercentage, Overflow,
    Position, TransformOp,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{BorderStyle, Color, FixedTextMeasurer, Point, Size};

#[test]
fn url_filter_keeps_source_ink_outside_the_paint_window() {
    let viewport = Size::new(32., 24.);
    let mut group = ComputedStyle::default().anonymous_block();
    group.box_style.ext.get_or_insert_with(Default::default).filter_css = Some("url(#shift)".into());
    let mut gap = ComputedStyle::default().anonymous_block();
    gap.box_style.height = LengthOrAuto::px(120.);
    let mut ink = ComputedStyle::default().anonymous_block();
    ink.box_style.height = LengthOrAuto::px(8.);
    ink.box_style.paint_mut().background_color = Color::rgb(255, 0, 0);
    let filtered = LayoutInputNode::element(2, "div", group, vec![
        LayoutInputNode::element(3, "div", gap, vec![]), LayoutInputNode::element(4, "div", ink, vec![]),
    ]);
    let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![filtered]);
    let tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let window = build_display_list_windowed(&tree, &PaintIndex::build(&tree), viewport, Size::ZERO);
    let mut res = crate::SoftwareResources::default();
    res.put_svg(makepad_web_types::SvgHandle::DOC_DEFS, "<svg><filter id='shift'><feOffset dy='-120'/></filter></svg>");
    let reference = rasterize_display_list(&build_display_list(&tree, viewport), &res);
    assert_eq!(reference.pixel(4, 4), Color::rgb(255, 0, 0));
    assert_eq!(rasterize_display_list(&window.list, &res), reference);
}

#[test]
fn styled_scrollbars_follow_scroll_offsets_in_both_lists() {
    use makepad_web_css::PropId;
    let viewport = Size::new(60., 40.);
    let mut scroller = ComputedStyle::default().anonymous_block();
    scroller.box_style.overflow_y = Overflow::Auto;
    scroller.box_style.height = LengthOrAuto::px(40.);
    scroller.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, Some("thin".into()));
    let inherited = std::sync::Arc::make_mut(&mut scroller.inherited);
    std::sync::Arc::make_mut(inherited.ext.get_or_insert_with(Default::default))
        .set_extra(PropId::ScrollbarColor, Some("red blue".into()));
    let mut content = ComputedStyle::default().anonymous_block();
    content.box_style.height = LengthOrAuto::px(80.);
    let child = LayoutInputNode::element(3, "div", content, vec![]);
    let div = LayoutInputNode::element(2, "div", scroller, vec![child]);
    let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), vec![div]);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    for (offset, y) in [(0., 0), (40., 20)] {
        tree.set_scroll_offset(LayoutNodeId(2), Point::new(0., offset));
        let full = build_display_list(&tree, viewport);
        let window = build_display_list_windowed(&tree, &PaintIndex::build(&tree), viewport, Size::ZERO);
        for list in [&full, &window.list] {
            let fb = rasterize_display_list(list, &Default::default());
            assert_eq!(fb.pixel(58, y + 5), Color::rgb(255, 0, 0));
            assert_eq!(fb.pixel(58, 25 - y), Color::rgb(0, 0, 255));
            assert_eq!(fb.pixel(53, y + 5), Color::WHITE);
        }
    }
}

#[test]
fn root_scrollbars_leave_the_ink_and_keep_compositor_scrolling() {
    use makepad_web_css::{Direction, PropId};
    use makepad_web_types::{DisplayItem, ScrollTrack};
    let viewport = Size::new(60., 40.);
    let page = |width: Option<&str>, color: Option<&str>, overflow, rtl| {
        let mut html = ComputedStyle::default().anonymous_block();
        html.box_style.overflow_y = overflow;
        html.box_style.ext.get_or_insert_with(Default::default).set_extra(PropId::ScrollbarWidth, width.map(Into::into));
        let inherited = std::sync::Arc::make_mut(&mut html.inherited);
        if rtl { inherited.direction = Direction::Rtl; }
        std::sync::Arc::make_mut(inherited.ext.get_or_insert_with(Default::default)).set_extra(PropId::ScrollbarColor, color.map(Into::into));
        let mut content = ComputedStyle::default().anonymous_block();
        content.box_style.height = LengthOrAuto::px(160.);
        let root = LayoutInputNode::element(1, "html", html, vec![LayoutInputNode::element(2, "div", content, vec![])]);
        compute_layout(&root, viewport, &mut FixedTextMeasurer)
    };
    for (width, color, overflow, rtl, thickness, track) in [
        (None, None, Overflow::Visible, false, 0., ScrollTrack::Auto),
        (Some("thin"), Some("red blue"), Overflow::Visible, false, 6., ScrollTrack::Auto),
        (None, Some("red blue"), Overflow::Scroll, true, 12., ScrollTrack::Always),
        (Some("none"), Some("red blue"), Overflow::Auto, false, 0., ScrollTrack::Never),
        (Some("thin"), None, Overflow::Hidden, false, 6., ScrollTrack::Never),
    ] {
        let mut tree = page(width, color, overflow, rtl);
        for y in [0., 30.] {
            tree.viewport_scroll.y = y;
            let full = build_display_list(&tree, viewport);
            let window = build_display_list_windowed(&tree, &PaintIndex::build(&tree), viewport, Size::new(0., 100.));
            assert!(window.can_compositor_shift() && window.can_shift_scroll(viewport, Point::new(0., y + 10.)), "{width:?} {color:?}");
            for list in [&full, &window.list] {
                assert!(!list.items.iter().any(|i| matches!(i, DisplayItem::FillRect { .. })), "no bar among the page's ink");
                let bars = list.scrollbars;
                assert_eq!((bars.thickness, bars.tracks[1], bars.left, bars.colors.is_some()), (thickness, track, rtl, color.is_some()));
                assert_eq!(bars.port(viewport), tree.viewport);
                // A picture of the page still shows them, at the scroll of the list.
                let x = if rtl { 2 } else { 58 };
                let painted = thickness > 0. && track != ScrollTrack::Never;
                let fb = rasterize_display_list(list, &Default::default());
                let at = |y| fb.pixel(x, y);
                if !painted { assert_eq!((at(1), at(38)), (Color::WHITE, Color::WHITE)); continue; }
                let (red, blue) = (Color::rgb(255, 0, 0), Color::rgb(0, 0, 255));
                assert_eq!((at(1), at(39)), (if y == 0. { red } else { blue }, blue));
                assert_eq!(at(y as u32 / 4 + 5), red);
            }
        }
    }
}

#[test]
fn windowed_paint_and_indexed_hit_test_match_full_walk_pixel_for_pixel() {
    let mut children = Vec::new();
    let fixed_bs = BoxStyle { display: Display::Block, position: Position::Fixed, width: LengthOrAuto::px(200.0), height: LengthOrAuto::px(24.0), ..Default::default() }.with_pos(|g| g.z_index = Some(10)).with_paint(|g| g.background_color = Color::rgb(20, 40, 80));
    children.push(LayoutInputNode::element(
        2,
        "div",
        ComputedStyle { box_style: fixed_bs, ..Default::default() },
        vec![],
    ));
    for i in 0..120u32 {
        let mut card_bs = BoxStyle { display: Display::Block, width: LengthOrAuto::px(200.0), height: LengthOrAuto::px(40.0), border_width: makepad_web_types::EdgeSizes::all(1.0), ..Default::default() }.with_paint(|g| {
            g.background_color = if i % 2 == 0 {
                Color::rgb(240, 240, 240)
            } else {
                Color::rgb(220, 230, 245)
            };
            g.border_style = [BorderStyle::Solid; 4];
            g.border_color = [Color::rgb(120, 120, 120); 4];
        });
        if i % 10 == 0 {
            card_bs.fx_mut().opacity = 0.75;
        }
        if i == 15 {
            card_bs.fx_mut().transform = vec![TransformOp::Translate(
                LengthPercentage::Px(12.0),
                LengthPercentage::Px(-4.0),
            )];
        }
        if i == 25 {
            card_bs.fx_mut().filter = vec![Filter::Blur(4.0)];
        }
        if i == 45 {
            card_bs.paint_mut().outline_width = 4.0;
            card_bs.paint_mut().outline_offset = 6.0;
            card_bs.paint_mut().outline_style = BorderStyle::Solid;
            card_bs.paint_mut().outline_color = Color::rgb(190, 40, 160);
        }
        let inner = if i == 30 {
            let mut sticky_bs = BoxStyle { display: Display::Block, position: Position::Sticky, height: LengthOrAuto::px(16.0), ..Default::default() }.with_paint(|g| g.background_color = Color::rgb(200, 50, 50));
            sticky_bs.pos_mut().inset.top = LengthOrAuto::px(24.0);
            vec![LayoutInputNode::element(
                500 + i,
                "div",
                ComputedStyle { box_style: sticky_bs, ..Default::default() },
                vec![],
            )]
        } else {
            vec![LayoutInputNode::text(1000 + i, &format!("Row {i}"))]
        };
        children.push(LayoutInputNode::element(
            10 + i,
            "div",
            ComputedStyle { box_style: card_bs, ..Default::default() },
            inner,
        ));
    }
    // Inner scrollable box with overflowing relative child.
    let sc_child = LayoutInputNode::element(
        901,
        "div",
        ComputedStyle {
            box_style: BoxStyle { display: Display::Block, position: Position::Relative, width: LengthOrAuto::px(180.0), height: LengthOrAuto::px(400.0), ..Default::default() }.with_paint(|g| g.background_color = Color::rgb(50, 180, 90)),
            ..Default::default()
        },
        vec![],
    );
    let sc_box = LayoutInputNode::element(
        900,
        "div",
        ComputedStyle {
            box_style: BoxStyle {
                display: Display::Block,
                width: LengthOrAuto::px(180.0),
                height: LengthOrAuto::px(80.0),
                overflow_y: Overflow::Auto,
                padding: Edges::default(),
                ..Default::default()
            },
            ..Default::default()
        },
        vec![sc_child],
    );
    children.push(sc_box);

    let root_bs = BoxStyle { display: Display::Block, ..Default::default() }.with_paint(|g| g.background_color = Color::WHITE);
    let root = LayoutInputNode::element(1, "div", ComputedStyle { box_style: root_bs, ..Default::default() }, children);
    let viewport = Size::new(200.0, 160.0);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);

    for scroll_y in [0.0f32, 420.0, 580.0, 980.0, 1180.0, 1780.0, 2400.0, 4720.0] {
        tree.set_viewport_scroll(Point::new(0.0, scroll_y));
        let full = build_display_list(&tree, viewport);
        let win = build_display_list_windowed(&tree, &index, viewport, Size::new(0.0, 80.0));
        assert!(
            win.list.items.len() * 4 < full.items.len(),
            "windowed ({}) should be dramatically smaller than full ({}) at scroll {scroll_y}",
            win.list.items.len(),
            full.items.len()
        );
        let fb_full = rasterize_display_list(&full, &Default::default());
        let fb_win = rasterize_display_list(&win.list, &Default::default());
        assert_eq!(fb_full.rgba, fb_win.rgba, "pixel mismatch at scroll_y={scroll_y}");

        for y in [10.0, 30.0, 75.0, 125.0, 150.0] {
            let pt = Point::new(50.0, y);
            assert_eq!(
                hit_test(&tree, pt),
                hit_test_indexed(&tree, &index, pt),
                "hit_test mismatch at scroll_y={scroll_y} pt={pt:?}"
            );
        }
    }

    // Also verify after scrolling the inner overflow: auto box (PaintIndex must remain valid!).
    assert_eq!(tree.set_scroll_offset(LayoutNodeId(900), Point::new(0., 120.)), Some(Point::new(0., 120.)));
    tree.set_viewport_scroll(Point::new(0.0, 4720.0));
    let full = build_display_list(&tree, viewport);
    let win = build_display_list_windowed(&tree, &index, viewport, Size::new(0.0, 80.0));
    assert_eq!(
        rasterize_display_list(&full, &Default::default()).rgba,
        rasterize_display_list(&win.list, &Default::default()).rgba,
        "pixel mismatch after inner scroll"
    );
    assert_eq!(
        hit_test(&tree, Point::new(50.0, 120.0)),
        hit_test_indexed(&tree, &index, Point::new(50.0, 120.0)),
        "hit_test mismatch after inner scroll"
    );

    // Verify O(1) shift_scroll produces identical pixels when staying inside overscan.
    tree.set_viewport_scroll(Point::new(0.0, 200.0));
    let mut cached = build_display_list_windowed(&tree, &index, viewport, Size::new(0.0, 200.0));
    assert!(cached.can_shift_scroll(viewport, Point::new(0.0, 320.0)));
    tree.set_viewport_scroll(Point::new(0.0, 320.0));
    assert!(cached.shift_scroll(Point::new(0.0, 320.0)));
    let fb_full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
    let fb_shifted = rasterize_display_list(&cached.list, &Default::default());
    assert_eq!(fb_full.rgba, fb_shifted.rgba, "scroll-shifted overscan window must match full pixels");
}

fn block(id: u32, bs: BoxStyle, children: Vec<LayoutInputNode>) -> LayoutInputNode {
    LayoutInputNode::element(id, "div", ComputedStyle { box_style: BoxStyle { display: Display::Block, ..bs }, ..Default::default() }, children)
}

fn sized(w: Option<f32>, h: f32, color: Color) -> BoxStyle {
    BoxStyle { width: w.map_or(LengthOrAuto::Auto, LengthOrAuto::px), height: LengthOrAuto::px(h), ..Default::default() }.with_paint(|g| g.background_color = color)
}

#[test]
fn windowed_scroll_keeps_only_intersecting_3d_scenes() {
    use makepad_web_css::PropId;
    use makepad_web_types::DisplayItem;
    let green = Color::rgb(0, 128, 0);
    let rows = (0..256).map(|row| {
        let mut style = sized(None, 20., Color::BLACK);
        let mut children = Vec::new();
        if row == 100 {
            let ext = style.ext.get_or_insert_with(Default::default);
            ext.set_extra(PropId::TransformStyle, Some("preserve-3d".into()));
            ext.set_extra(PropId::Perspective, Some("400px".into()));
            let mut plane = sized(None, 20., green);
            plane.fx_mut().transform = vec![
                TransformOp::Translate(LengthPercentage::Px(0.), LengthPercentage::Px(-90.)),
                TransformOp::TranslateZ(100.),
            ];
            children.push(block(900, plane, vec![]));
        }
        block(10 + row, style, children)
    }).collect();
    let viewport = Size::new(100., 60.);
    let mut tree = compute_layout(&block(1, BoxStyle::default(), rows), viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    for (y, planes) in [(0., 0), (1860., 2), (1990., 2), (4000., 0)] {
        tree.set_viewport_scroll(Point::new(0., y));
        let mut win = build_display_list_windowed(&tree, &index, viewport, Size::new(0., 20.));
        let count = win.list.items.iter().filter(|i| matches!(i, DisplayItem::BeginPlane3D(_))).count();
        assert_eq!(count, planes, "at {y}");
        assert!(win.can_compositor_shift() && win.list.items.len() < 20);
        assert!(index.paints_nothing_in(&tree, tree.index_of(LayoutNodeId(260)).unwrap(), win.window_rect));
        let scroll = tree.set_viewport_scroll(Point::new(0., y + 10.));
        assert!(win.can_shift_scroll(viewport, scroll) && win.shift_scroll(scroll));
        let expected = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
        let actual = rasterize_display_list(&win.list, &Default::default());
        assert!(actual.rgba == expected.rgba, "shifted pixels at {scroll:?}");
        let p = Point::new(50., 20.);
        assert_eq!(hit_test_indexed(&tree, &index, p), hit_test(&tree, p));
        if y == 1860. {
            // The child projects into view while its parent is outside the window.
            assert_eq!(actual.pixel(50, 20), green);
            assert_eq!(hit_test_indexed(&tree, &index, p).unwrap().node, LayoutNodeId(900));
        }
    }
}

#[test]
fn shaped_corners_clip_hits_on_the_border_and_descendants() {
    use makepad_web_css::PropId;
    let mut bs = sized(Some(100.), 100., Color::BLACK);
    bs.paint_mut().border_radius = std::array::from_fn(|_| LengthPercentage::Px(40.));
    let ext = bs.ext.get_or_insert_with(Default::default);
    ext.set_extra(PropId::CornerTopLeftShape, Some("superellipse(0)".into()));
    ext.set_extra(PropId::CornerTopRightShape, Some("superellipse(-1)".into()));
    ext.set_extra(PropId::CornerBottomLeftShape, Some("superellipse(infinity)".into()));
    ext.border_radius_v = Some([40., 40., 10., 40.].map(LengthPercentage::Px));
    bs.overflow_x = Overflow::Hidden;
    bs.overflow_y = Overflow::Hidden;
    let child = block(3, sized(None, 100., Color::BLACK), vec![]);
    let parent = block(2, bs, vec![child]);
    let root = block(1, sized(None, 100., Color::WHITE), vec![parent]);
    let tree = compute_layout(&root, Size::new(100., 100.), &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    for (x, y, expected) in [(16., 16., 1), (76., 24., 1), (1., 99., 3), (96., 91., 3), (50., 50., 3)] {
        let p = Point::new(x, y);
        assert_eq!(hit_test(&tree, p).unwrap().node, LayoutNodeId(expected), "{p:?}");
        assert_eq!(hit_test_indexed(&tree, &index, p).unwrap().node, LayoutNodeId(expected), "{p:?}");
    }
}

/// A sticky box `w`×`h`, `margin-left: ml`, with insets `[top, right, bottom, left]`.
fn sticky(id: u32, (w, h, ml): (f32, f32, f32), insets: [Option<f32>; 4], color: Color) -> LayoutInputNode {
    let mut bs = BoxStyle { position: Position::Sticky, ..sized(Some(w), h, color) };
    bs.margin.left = LengthOrAuto::px(ml);
    let [t, r, b, l] = insets.map(|v| v.map_or(LengthOrAuto::Auto, LengthOrAuto::px));
    (bs.pos_mut().inset.top, bs.pos_mut().inset.right, bs.pos_mut().inset.bottom, bs.pos_mut().inset.left) = (t, r, b, l);
    block(id, bs, vec![])
}

#[test]
fn sticky_shift_scroll_matches_full_windowed_paint_at_every_offset() {
    let px = |v: f32| Some(v);
    let mut transformed = sticky(41, (60.0, 20.0, 20.0), [px(12.0), None, None, None], Color::rgb(230, 140, 20));
    if let LayoutInputNode::Element { style, .. } = &mut transformed {
        let style = std::sync::Arc::make_mut(style);
        style.box_style.fx_mut().transform = vec![TransformOp::Translate(LengthPercentage::Px(15.0), LengthPercentage::Px(3.0))];
    }
    let sections = vec![
        // Top inset, clamped at its containing block's bottom once scrolled past it.
        block(10, sized(Some(400.0), 360.0, Color::rgb(245, 245, 245)), vec![
            sticky(11, (80.0, 20.0, 10.0), [px(10.0), None, None, None], Color::rgb(200, 40, 40)),
        ]),
        // Bottom inset: pulled up into view, never above its containing block's top.
        block(20, sized(Some(400.0), 360.0, Color::rgb(235, 240, 250)), vec![
            block(21, sized(None, 300.0, Color::TRANSPARENT), vec![]),
            sticky(22, (80.0, 20.0, 30.0), [None, None, px(8.0), None], Color::rgb(40, 60, 200)),
        ]),
        // Left and right insets along a wide containing block.
        block(30, sized(Some(1100.0), 120.0, Color::rgb(240, 250, 235)), vec![
            sticky(31, (40.0, 30.0, 300.0), [None, None, None, px(6.0)], Color::rgb(30, 160, 60)),
            sticky(32, (40.0, 30.0, 900.0), [None, px(6.0), None, None], Color::rgb(140, 40, 160)),
        ]),
        // A sticky box with its own `transform`.
        block(40, sized(Some(400.0), 360.0, Color::rgb(250, 240, 240)), vec![transformed]),
    ];
    let root = block(1, sized(Some(1200.0), 1300.0, Color::WHITE), sections);
    let viewport = Size::new(200.0, 160.0);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    let overscan = Size::new(64.0, 128.0);

    let (mut shifted, mut rebuilt, mut clamped_at_cb_bottom) = (0, 0, false);
    for sx in [0.0f32, 250.0, 600.0, 950.0] {
        tree.set_viewport_scroll(Point::new(sx, 0.0));
        let mut cached = build_display_list_windowed(&tree, &index, viewport, overscan);
        for step in 0..=48 {
            let s = tree.set_viewport_scroll(Point::new(sx, step as f32 * 25.0));
            if cached.can_shift_scroll(viewport, s) {
                assert!(cached.shift_scroll(s));
                shifted += 1;
            } else {
                cached = build_display_list_windowed(&tree, &index, viewport, overscan);
                rebuilt += 1;
            }
            assert!(!cached.has_nonroot_sticky_in_window, "every sticky box here is moved by the root viewport only");
            for slot in &cached.sticky_transform_slots {
                assert!(matches!(cached.list.items[slot.item_index], makepad_web_types::DisplayItem::PushTransform(_)));
                let d = slot.compute_offset(s);
                clamped_at_cb_bottom |= slot.natural_pos.y + slot.box_size.height + d.y == slot.cb_rect.bottom() && d.y > 0.0;
            }
            let full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
            let win = rasterize_display_list(&cached.list, &Default::default());
            assert_eq!(full.rgba, win.rgba, "pixel mismatch at scroll {s:?}");
        }
    }
    assert!(shifted > 2 * rebuilt, "sticky boxes keep the in-place shift: {shifted} shifted, {rebuilt} rebuilt");
    assert!(clamped_at_cb_bottom, "the sweep reaches a sticky box held at its containing block's bottom");
}

#[test]
fn nested_scroller_sticky_falls_back_to_full_window_rebuild() {
    let viewport = Size::new(200.0, 160.0);
    let overscan = Size::new(0.0, 128.0);
    let tall = |id| block(id, sized(None, 900.0, Color::rgb(240, 240, 240)), vec![]);
    let top = |id| sticky(id, (80.0, 20.0, 0.0), [Some(4.0), None, None, None], Color::rgb(200, 40, 40));
    let scroller = BoxStyle { overflow_y: Overflow::Auto, ..sized(Some(180.0), 100.0, Color::WHITE) };
    let outer = BoxStyle { position: Position::Sticky, ..sized(Some(180.0), 60.0, Color::rgb(220, 230, 245)) };
    let mut outer_sticky = block(30, outer, vec![top(31)]);
    if let LayoutInputNode::Element { style, .. } = &mut outer_sticky {
        let style = std::sync::Arc::make_mut(style);
        style.box_style.pos_mut().inset.top = LengthOrAuto::px(0.0);
    }
    for (case, child) in [("in a nested scroller", block(20, scroller, vec![top(21), tall(22)])), ("in a sticky ancestor", outer_sticky)] {
        let root = block(1, sized(Some(200.0), 2000.0, Color::WHITE), vec![tall(10), child, tall(40)]);
        let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
        let index = PaintIndex::build(&tree);
        let s = tree.set_viewport_scroll(Point::new(0.0, 880.0));
        let mut win = build_display_list_windowed(&tree, &index, viewport, overscan);
        let dest = tree.set_viewport_scroll(Point::new(0.0, s.y + 20.0));
        if case == "in a nested scroller" {
            assert_shift_pixels(&tree, &index, &mut win, overscan);
            assert_eq!(tree.set_scroll_offset(LayoutNodeId(20), Point::new(0., 36.)), Some(Point::new(0., 36.)));
            win = build_display_list_windowed(&tree, &index, viewport, overscan);
            assert_shift_pixels(&tree, &index, &mut win, overscan);
            tree.set_viewport_scroll(Point::new(0.0, dest.y + 10.0));
            assert_shift_pixels(&tree, &index, &mut win, overscan);
        } else {
            assert!(win.has_nonroot_sticky_in_window && !win.can_shift_scroll(viewport, dest), "{case}");
            let rebuilt = build_display_list_windowed(&tree, &index, viewport, overscan);
            let full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
            assert!(full.rgba == rasterize_display_list(&rebuilt.list, &Default::default()).rgba, "{case}");
        }
    }
}

fn assert_shift_pixels(tree: &PaintableTree, index: &PaintIndex, win: &mut crate::WindowedDisplayList, overscan: Size) -> Vec<u8> {
    let s = tree.viewport_scroll;
    assert!(!win.has_nonroot_sticky_in_window && win.can_shift_scroll(tree.viewport, s), "shift eligibility at {s:?}");
    assert!(win.shift_scroll(s));
    let fresh = build_display_list_windowed(tree, index, tree.viewport, overscan);
    let full = build_display_list(tree, tree.viewport);
    let pixels = rasterize_display_list(&full, &Default::default()).rgba;
    assert!(pixels == rasterize_display_list(&win.list, &Default::default()).rgba, "shifted pixels at {s:?}");
    assert!(pixels == rasterize_display_list(&fresh.list, &Default::default()).rgba, "fresh window at {s:?}");
    pixels
}

#[test]
fn windowed_shift_scroll_matches_full_paint_with_overflow_sticky() {
    let element = |id, tag, display, bs, children| LayoutInputNode::element(id, tag,
        ComputedStyle { box_style: BoxStyle { display, ..bs }, ..Default::default() }, children);
    let sticky_style = |top, width, height, color| BoxStyle { position: Position::Sticky, ..sized(Some(width), height, color) }.with_pos(|g| g.inset = Edges { top: LengthOrAuto::px(top), ..Default::default() });
    let port = |x, y, w, h| BoxStyle { overflow_x: x, overflow_y: y, ..sized(Some(w), h, Color::WHITE) };
    let toc = block(3, sticky_style(62.0, 40.0, 12.0, Color::rgb(20, 120, 10)), vec![]);
    let th = element(7, "th", Display::TableCell, sticky_style(50.0, 160.0, 18.0, Color::rgb(195, 40, 0)),
        vec![LayoutInputNode::text(8, "Table heading")]);
    let row = element(6, "tr", Display::TableRow, BoxStyle::default(), vec![th]);
    let head = element(5, "thead", Display::TableHeaderGroup, BoxStyle::default(), vec![row]);
    let table = element(4, "table", Display::Table, sized(Some(220.0), 24.0, Color::WHITE), vec![head]);
    let wrap = block(9, port(Overflow::Auto, Overflow::Auto, 96.0, 36.0), vec![table]);
    let inline = element(11, "span", Display::Inline, sticky_style(8.0, 24.0, 12.0, Color::rgb(20, 60, 120)),
        vec![LayoutInputNode::text(12, "Inline")]);
    let anon_port = block(10, port(Overflow::Auto, Overflow::Auto, 96.0, 32.0), vec![
        inline, block(13, sized(None, 80.0, Color::TRANSPARENT), vec![]),
    ]);
    let page = block(2, port(Overflow::Hidden, Overflow::Auto, 128.0, 120.0), vec![toc, wrap, anon_port]);
    // At build time this child's outline and fill are entirely above the port's clip.
    // Scrolling into the section carries them into view along the root-dependent Y axis.
    let marker = Color::rgb(215, 15, 197);
    let overflow = block(23, (sized(Some(15.0), 6.0, marker)).with_paint(|g| {
        g.outline_style = BorderStyle::Solid;
        g.outline_width = 1.0;
        g.outline_color = marker;
    }).with_fx(|g| g.transform = vec![TransformOp::Translate(LengthPercentage::Px(0.0), LengthPercentage::Px(-16.0))]), vec![]);
    let mut both = sticky_style(20.0, 48.0, 20.0, Color::rgb(74, 91, 150));
    both.pos_mut().inset.left = LengthOrAuto::px(10.0);
    let mixed = block(21, port(Overflow::Hidden, Overflow::Clip, 100.0, 200.0), vec![block(22, both, vec![overflow])]);
    let viewport = Size::new(128.0, 112.0);
    let overscan = Size::new(0.0, 72.0);
    let root = block(1, sized(None, 480.0, Color::WHITE), vec![page, mixed]);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    let inline = tree.index_of(LayoutNodeId(11)).unwrap();
    assert!(tree.nodes[tree.nodes[inline].parent.unwrap()].id.is_none(), "sticky inline has an anonymous parent");
    let mixed = tree.index_of(LayoutNodeId(21)).unwrap();
    tree.nodes[mixed].overflow_rect.width = tree.nodes[mixed].padding_box.width + 7.;
    assert_eq!(tree.set_scroll_offset(LayoutNodeId(21), Point::new(7., 0.)), Some(Point::new(7., 0.)));
    let mut previous = Vec::new();
    for inner_x in [0.0, 24.0] {
        assert_eq!(tree.set_scroll_offset(LayoutNodeId(9), Point::new(inner_x, 0.)), Some(Point::new(inner_x, 0.)));
        tree.set_viewport_scroll(Point::ZERO);
        let mut win = build_display_list_windowed(&tree, &index, viewport, overscan);
        for y in [0.0, 16.0, 52.0] {
            tree.set_viewport_scroll(Point::new(0.0, y));
            let pixels = assert_shift_pixels(&tree, &index, &mut win, overscan);
            if y == 0.0 {
                if inner_x != 0.0 { assert!(pixels != previous, "inner horizontal scroll moves visible ink"); }
                previous = pixels;
            }
        }
    }
    let top = tree.nodes[mixed].border_box.y;
    tree.set_viewport_scroll(Point::new(0.0, top - 24.0));
    let mut win = build_display_list_windowed(&tree, &index, viewport, overscan);
    assert!(win.sticky_transform_slots.iter().any(|slot| slot.base_transform[4] == 17.0));
    for dy in [-24.0, 8.0, 40.0] {
        tree.set_viewport_scroll(Point::new(0.0, top + dy));
        let pixels = assert_shift_pixels(&tree, &index, &mut win, overscan);
        let visible = pixels.chunks_exact(4).any(|p| p == [215, 15, 197, 255]);
        assert_eq!(visible, dy > 0.0, "overflowing child visibility after scroll {dy}");
    }
}

/// A long page with a sticky header per section, scrolled by 120 px wheel ticks with the runtime's
/// overscan: most ticks take the in-place shift. Prints per-tick costs; asserts only the path taken.
#[test]
fn sticky_header_page_scrolls_by_in_place_shift() {
    let sections: Vec<_> = (0..200u32).map(|i| block(100 + 3 * i, sized(None, 220.0, Color::rgb(246, 248, 250)), vec![
        sticky(101 + 3 * i, (600.0, 28.0, 0.0), [Some(44.0), None, None, None], Color::rgb(234, 238, 242)),
        block(102 + 3 * i, sized(None, 150.0, Color::rgb(255, 255, 255)), vec![]),
    ])).collect();
    let root = block(1, sized(Some(1000.0), 200.0 * 220.0, Color::WHITE), sections);
    let viewport = Size::new(1280.0, 800.0);
    let overscan = Size::new(256.0, 400.0);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    let mut cached = build_display_list_windowed(&tree, &index, viewport, overscan);
    let (mut shifted, mut shift_time, mut rebuild_time) = (0, 0.0f64, 0.0f64);
    for tick in 1..=40 {
        let s = tree.set_viewport_scroll(Point::new(0.0, tick as f32 * 120.0));
        let t = std::time::Instant::now();
        if cached.can_shift_scroll(viewport, s) && cached.shift_scroll(s) {
            shifted += 1;
            shift_time += t.elapsed().as_secs_f64();
        } else {
            cached = build_display_list_windowed(&tree, &index, viewport, overscan);
            rebuild_time += t.elapsed().as_secs_f64();
        }
        assert!(!cached.sticky_transform_slots.is_empty(), "a sticky header is in every window");
    }
    let full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
    assert_eq!(full.rgba, rasterize_display_list(&cached.list, &Default::default()).rgba, "the last shifted frame paints the full walk");
    eprintln!("STICKY_SCROLL shifted={shifted}/40 shift_us_per_tick={:.2} rebuild_us_per_tick={:.2}",
        shift_time * 1e6 / shifted.max(1) as f64, rebuild_time * 1e6 / (40 - shifted).max(1) as f64);
    assert!(shifted >= 30, "three of four 120 px ticks stay inside a 400 px overscan: {shifted}/40");
}

/// A compositor's copy of the list, plain or zoomed the way the browser draws it (one scale
/// transform at index 1), shifts exactly like the page's own cached list; the inner scroll
/// containers, one of them in a fixed box, are found where they are painted.
#[test]
fn compositor_shift_of_a_zoomed_copy_matches_the_cached_shift() {
    use crate::{collect_nested_scroll_rects, shift_display_list_root_scroll};
    use makepad_web_types::{DisplayItem as D, DisplayList};
    let bar = BoxStyle { position: Position::Fixed, ..sized(Some(120.0), 24.0, Color::rgb(20, 40, 80)) };
    let scroller = BoxStyle { overflow_y: Overflow::Auto, ..sized(Some(180.0), 100.0, Color::WHITE) };
    let fixed_scroller = BoxStyle { position: Position::Fixed, overflow_y: Overflow::Auto, ..sized(Some(60.0), 50.0, Color::WHITE) };
    let root = block(1, sized(Some(200.0), 2000.0, Color::WHITE), vec![
        block(2, bar, vec![]),
        block(10, sized(None, 300.0, Color::rgb(240, 240, 240)), vec![]),
        sticky(11, (80.0, 20.0, 0.0), [Some(4.0), None, None, None], Color::rgb(200, 40, 40)),
        block(20, scroller, vec![block(21, sized(None, 400.0, Color::rgb(230, 230, 250)), vec![])]),
        block(30, fixed_scroller, vec![block(31, sized(None, 90.0, Color::rgb(250, 230, 230)), vec![])]),
        block(40, sized(None, 900.0, Color::rgb(240, 240, 240)), vec![]),
    ]);
    let viewport = Size::new(200.0, 160.0);
    let overscan = Size::new(0.0, 256.0);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    let index = PaintIndex::build(&tree);
    tree.set_viewport_scroll(Point::new(0.0, 300.0));
    let mut win = build_display_list_windowed(&tree, &index, viewport, overscan);
    assert!(win.can_compositor_shift(), "a root-sticky, fixed-box page shifts in the compositor");
    let plan = win.shift_plan();
    assert!(!plan.fixed_indices.is_empty() && !plan.sticky_slots.is_empty(), "{plan:?}");
    let z = 1.5;
    let zoomed = |list: &DisplayList| {
        let D::PushScroll { id, offset } = list.items[0] else { panic!("no root scroll") };
        let mut items = vec![D::PushScroll { id, offset: Point::new(offset.x * z, offset.y * z) }, D::PushTransform([z, 0.0, 0.0, z, 0.0, 0.0])];
        items.extend_from_slice(&list.items[1..list.items.len() - 1]);
        items.extend([D::PopTransform, D::PopScroll]);
        DisplayList { items, ..list.clone() }
    };
    let (mut copy, mut zoomed_copy) = (win.list.clone(), zoomed(&win.list));
    for y in [310.0, 360.0, 420.0] {
        let s = tree.set_viewport_scroll(Point::new(0.0, y));
        assert!(win.can_shift_scroll(viewport, s) && win.shift_scroll(s), "inside the window at {s:?}");
        assert!(shift_display_list_root_scroll(&mut copy, &plan, 0, s, 1.0));
        assert!(copy == win.list, "the plain copy follows the cache at {s:?}");
        assert!(shift_display_list_root_scroll(&mut zoomed_copy, &plan, 1, s, z));
        assert!(zoomed_copy == zoomed(&win.list), "the zoomed copy follows the cache at {s:?}");
    }
    let full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
    assert_eq!(full.rgba, rasterize_display_list(&copy, &Default::default()).rgba, "the shifted copy paints the full walk");
    let mut other = copy.clone();
    other.items.remove(0);
    let before = other.clone();
    assert!(!shift_display_list_root_scroll(&mut other, &plan, 0, Point::ZERO, 1.0) && other == before, "another shape is left alone");

    let nested = collect_nested_scroll_rects(&tree);
    assert_eq!(nested.len(), 2, "{nested:?}");
    let (inner, fixed) = (nested.iter().find(|r| !r.is_fixed).unwrap(), nested.iter().find(|r| r.is_fixed).unwrap());
    let inner_box = tree.nodes[tree.index_of(LayoutNodeId(20)).unwrap()].border_box;
    assert_eq!((inner.rect, inner.scroll_offset, inner.max_scroll), (inner_box, Point::ZERO, Point::new(0.0, 300.0)));
    let s = tree.viewport_scroll;
    let over = Point::new(inner_box.x + 5.0 - s.x, inner_box.y + 5.0 - s.y);
    assert!(inner.contains_for_wheel(over, s, 0.0, 10.0), "a wheel down over the scroller is its own");
    assert!(!inner.contains_for_wheel(over, s, 0.0, -10.0), "a wheel up: the scroller is at its top already");
    assert!(!inner.contains_for_wheel(Point::new(over.x, over.y - 30.0), s, 0.0, 10.0), "above the scroller");
    let at = Point::new(fixed.rect.x + 1.0, fixed.rect.y + 1.0);
    assert!(fixed.contains_for_wheel(at, Point::new(0.0, 900.0), 0.0, 5.0), "a fixed scroller stays put as the root scrolls");
}

/// A wheel moves only the axes the user may scroll: a clipping `overflow: hidden` box is no
/// wheel target, and a carousel scrolling across with `overflow-y: hidden` passes every
/// vertical wheel on to the page, also while a wheel the page has not taken in is out.
#[test]
fn nested_scroll_rects_take_wheels_only_along_user_scrollable_axes() {
    use crate::collect_nested_scroll_rects;
    let content = |id| block(id, sized(Some(600.0), 300.0, Color::rgb(230, 230, 250)), vec![]);
    let clip = BoxStyle { overflow_x: Overflow::Hidden, overflow_y: Overflow::Hidden, ..sized(Some(180.0), 100.0, Color::WHITE) };
    let carousel = BoxStyle { overflow_x: Overflow::Auto, overflow_y: Overflow::Hidden, ..sized(Some(180.0), 100.0, Color::WHITE) };
    let root = block(1, sized(Some(200.0), 1000.0, Color::WHITE), vec![block(10, clip, vec![content(11)]), block(20, carousel, vec![content(21)])]);
    let tree = compute_layout(&root, Size::new(200.0, 160.0), &mut FixedTextMeasurer);
    let nested = collect_nested_scroll_rects(&tree);
    assert_eq!(nested.len(), 1, "only the carousel takes wheels: {nested:?}");
    let car = nested[0];
    assert_eq!(car.rect, tree.nodes[tree.index_of(LayoutNodeId(20)).unwrap()].border_box);
    assert!(car.max_scroll.x > 400.0 && car.min_scroll.y == car.max_scroll.y, "the hidden axis is pinned at its offset: {car:?}");
    let over = Point::new(car.rect.x + 5.0, car.rect.y + 5.0);
    for (dx, dy, takes, may_take, why) in [
        (10.0, 0.0, true, true, "across"),
        (-10.0, 0.0, false, true, "back across from its start"),
        (0.0, 10.0, false, false, "down"),
        (0.0, -10.0, false, false, "up"),
    ] {
        assert_eq!(car.contains_for_wheel(over, Point::ZERO, dx, dy), takes, "{why}");
        assert_eq!(car.may_take_wheel(over, Point::ZERO, dx, dy), may_take, "{why}, with a wheel out");
    }
}

/// Wheel routing sees inner scrollers where they are painted and as far as they go: a sticky
/// scroller rides the live root scroll, an iframe holding scrollers takes every wheel over it
/// (also at its own viewport's end), and reversed axes scroll over negative offsets. A shift
/// plan that names anything but the painter's plain translations, or overflows, patches nothing.
#[test]
fn nested_scroll_rects_follow_sticky_iframes_and_signed_ranges() {
    use crate::{collect_nested_scroll_rects, root_scroll_bounds, scroll_bounds, shift_display_list_root_scroll, ScrollShiftPlan};
    use makepad_web_css::{Direction, FlexDirection, FlexWrap};
    use makepad_web_types::{DisplayItem as D, DisplayList};
    let mut pinned = BoxStyle { position: Position::Sticky, overflow_y: Overflow::Auto, ..sized(Some(180.0), 100.0, Color::WHITE) };
    pinned.pos_mut().inset.top = LengthOrAuto::px(0.0);
    let reversed = BoxStyle { display: Display::Flex, flex_direction: FlexDirection::ColumnReverse, overflow_y: Overflow::Auto,
        ..sized(Some(180.0), 100.0, Color::WHITE) };
    let root = block(1, sized(Some(200.0), 3000.0, Color::WHITE), vec![
        block(10, sized(None, 2000.0, Color::rgb(245, 245, 245)), vec![
            block(11, pinned, vec![block(12, sized(None, 400.0, Color::rgb(230, 230, 250)), vec![])]),
        ]),
        LayoutInputNode::element(20, "div", ComputedStyle { box_style: reversed, ..Default::default() },
            vec![block(21, (sized(None, 400.0, Color::rgb(250, 230, 230))).with_limits(|g| g.flex_shrink = 0.0), vec![])]),
        block(30, sized(Some(180.0), 100.0, Color::WHITE), vec![]),
    ]);
    let viewport = Size::new(200.0, 160.0);
    let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
    // The iframe's document scrolls and holds a scroller; it is scrolled to its bottom.
    let frame_doc = block(1, sized(Some(180.0), 500.0, Color::WHITE), vec![
        block(2, BoxStyle { overflow_y: Overflow::Auto, ..sized(Some(100.0), 50.0, Color::WHITE) }, vec![block(3, sized(None, 90.0, Color::WHITE), vec![])]),
    ]);
    let mut sub = compute_layout(&frame_doc, Size::new(180.0, 100.0), &mut FixedTextMeasurer);
    sub.set_viewport_scroll(Point::new(0.0, 400.0));
    tree.subframes.insert(LayoutNodeId(30), std::sync::Arc::new(sub));
    let nested = collect_nested_scroll_rects(&tree);
    let of = |id: u32| *nested.iter().find(|r| r.rect == tree.nodes[tree.index_of(LayoutNodeId(id)).unwrap()].border_box)
        .unwrap_or_else(|| panic!("no rect for {id}: {nested:?}"));

    let stuck = of(11);
    assert!(stuck.sticky.is_some(), "a root-sticky scroller carries its clamp: {stuck:?}");
    assert!(stuck.hit(Point::new(5.0, 5.0), Point::new(0.0, 1000.0)), "pinned at the viewport top at root 1000: {:?}",
        stuck.viewport_rect(Point::new(0.0, 1000.0)));
    assert!(stuck.contains_for_wheel(Point::new(5.0, 95.0), Point::new(0.0, 1000.0), 0.0, 10.0));

    let rev = of(20);
    assert_eq!((rev.min_scroll, rev.max_scroll, rev.scroll_offset), (Point::new(0.0, -300.0), Point::ZERO, Point::ZERO),
        "column-reverse starts at its end, 0, and scrolls into negative offsets");
    let over = Point::new(rev.rect.x + 5.0, rev.rect.y + 5.0);
    assert!(!rev.contains_for_wheel(over, Point::ZERO, 0.0, 10.0) && rev.contains_for_wheel(over, Point::ZERO, 0.0, -10.0));

    let frame = of(30);
    let over = Point::new(frame.rect.x + 5.0, frame.rect.y + 5.0);
    assert!(frame.contains_for_wheel(over, Point::ZERO, 0.0, 10.0), "the iframe at its bottom still takes a wheel down: {frame:?}");

    let style = |direction, display, flex_direction, flex_wrap| {
        let mut s = ComputedStyle { box_style: BoxStyle { display, flex_direction, flex_wrap, ..Default::default() }, ..Default::default() };
        std::sync::Arc::make_mut(&mut s.inherited).direction = direction;
        s
    };
    let e = Point::new(10.0, 20.0);
    for (s, want, why) in [
        (style(Direction::Ltr, Display::Block, FlexDirection::Row, FlexWrap::NoWrap), ((0.0, 0.0), (10.0, 20.0)), "left-to-right"),
        (style(Direction::Rtl, Display::Block, FlexDirection::Row, FlexWrap::NoWrap), ((-10.0, 0.0), (0.0, 20.0)), "right-to-left"),
        (style(Direction::Ltr, Display::Flex, FlexDirection::ColumnReverse, FlexWrap::NoWrap), ((0.0, -20.0), (10.0, 0.0)), "column-reverse"),
        (style(Direction::Ltr, Display::Flex, FlexDirection::RowReverse, FlexWrap::WrapReverse), ((-10.0, -20.0), (0.0, 0.0)), "both reversed"),
    ] {
        let (min, max) = scroll_bounds(&s, e);
        assert_eq!(((min.x, min.y), (max.x, max.y)), want, "{why}");
    }
    let extent = Point::new((tree.content_size.width - 200.0).max(0.0), (tree.content_size.height - 160.0).max(0.0));
    assert_eq!(root_scroll_bounds(&tree), (Point::ZERO, extent), "a left-to-right root scrolls from 0");

    let list = |m: [f32; 6]| DisplayList { items: vec![D::PushScroll { id: makepad_web_types::ScrollId(0), offset: Point::ZERO },
        D::PushTransform(m), D::PopTransform, D::PopScroll], ..Default::default() };
    let plan = |i| ScrollShiftPlan { fixed_indices: vec![i], sticky_slots: Vec::new() };
    let mut plain = list([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    assert!(shift_display_list_root_scroll(&mut plain, &plan(1), 0, Point::new(0.0, 50.0), 1.0));
    let mut scaled = list([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
    assert!(!shift_display_list_root_scroll(&mut scaled, &plan(1), 0, Point::new(0.0, 50.0), 1.0), "a CSS transform is not the plan's");
    assert!(!shift_display_list_root_scroll(&mut plain, &plan(usize::MAX), 1, Point::ZERO, 1.0), "an index past usize patches nothing");
    assert!(matches!(plain.items[1], D::PushTransform(m) if m[5] == 50.0), "and leaves the list as it was");
}

/// Scrolls through `ys` as a caller does, shifting in place where the list allows and building
/// again where not, and checks every frame's pixels and hits against the full walk. Returns how
/// many frames were shifted and built.
fn sweep(tree: &mut PaintableTree, index: &PaintIndex, overscan: Size, ys: impl Iterator<Item = f32>) -> (u32, u32) {
    let viewport = tree.viewport;
    let mut cached = build_display_list_windowed(tree, index, viewport, overscan);
    let (mut shifted, mut built) = (0, 0);
    for y in ys {
        let s = tree.set_viewport_scroll(Point::new(0.0, y));
        if cached.can_shift_scroll(viewport, s) && cached.shift_scroll(s) {
            shifted += 1;
        } else {
            cached = build_display_list_windowed(tree, index, viewport, overscan);
            built += 1;
        }
        let full = rasterize_display_list(&build_display_list(tree, viewport), &Default::default());
        assert!(full.rgba == rasterize_display_list(&cached.list, &Default::default()).rgba, "pixels at {s:?}");
        for at in [Point::new(5.0, 5.0), Point::new(40.0, 60.0), Point::new(20.0, 150.0)] {
            assert_eq!(hit_test(tree, at), hit_test_indexed(tree, index, at), "hit at {s:?} {at:?}");
        }
    }
    (shifted, built)
}

#[test]
fn fixed_boxes_below_a_clipped_positioned_box_shift_with_the_full_walk_pixels() {
    use makepad_web_types::DisplayItem as D;
    let relative = |z: Option<i32>, bs: BoxStyle| {
        let mut bs = BoxStyle { position: Position::Relative, ..bs };
        bs.pos_mut().z_index = z;
        bs
    };
    // A positioned box around a stacked layer around the fixed box: the clips above the
    // positioned box open around it, while the fixed box itself escapes them.
    let app = || {
        let mut bar = BoxStyle { position: Position::Fixed, ..sized(Some(120.0), 30.0, Color::rgb(20, 40, 80)) };
        bar.pos_mut().inset.top = LengthOrAuto::px(0.0);
        let fixed = block(4, bar, vec![]);
        block(8, relative(None, sized(Some(150.0), 40.0, Color::rgb(250, 230, 200))), vec![
            block(3, relative(Some(1), sized(None, 40.0, Color::WHITE)), vec![fixed]),
        ])
    };
    let filler = |id| block(id, sized(None, 700.0, Color::rgb(240, 240, 240)), vec![]);
    let clipping = |w, h| BoxStyle { overflow_x: Overflow::Hidden, overflow_y: Overflow::Hidden, ..sized(w, h, Color::rgb(200, 220, 240)) };
    // A page-long `body`, a clip that scrolls out of view, and one that comes into it.
    let body = block(2, clipping(None, 1500.0), vec![app(), filler(5)]);
    let near = block(2, clipping(None, 50.0), vec![app()]);
    let far = block(2, clipping(Some(90.0), 50.0), vec![app()]);
    for (name, children) in [("body", vec![body]), ("near", vec![near, filler(6), filler(7)]), ("far", vec![filler(6), far, filler(7)])] {
        let root = block(1, sized(Some(200.0), 1500.0, Color::WHITE), children);
        let viewport = Size::new(200.0, 160.0);
        let overscan = Size::new(0.0, 128.0);
        let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
        let index = PaintIndex::build(&tree);
        let win = build_display_list_windowed(&tree, &index, viewport, overscan);
        assert!(!win.fixed_transform_indices.is_empty(), "{name}");
        assert!(name == "far" || win.list.items.iter().any(|item| matches!(item, D::PushClip { .. })), "{name}");
        assert!(!win.has_clipped_fixed && win.can_compositor_shift(), "{name}");
        let ys = (0..=56).chain((0..56).rev()).map(|i| i as f32 * 25.0);
        let (shifted, built) = sweep(&mut tree, &index, overscan, ys);
        assert!(shifted > 2 * built, "{name}: {shifted} shifted, {built} built");
    }
}

#[test]
fn offscreen_nested_sticky_boxes_leave_the_window_shiftable() {
    let element = |id, display, bs, children| LayoutInputNode::element(id, "div",
        ComputedStyle { box_style: BoxStyle { display, ..bs }, ..Default::default() }, children);
    let stuck = |top: Option<f32>, left: Option<f32>, mut bs: BoxStyle| {
        bs.position = Position::Sticky;
        bs.pos_mut().inset.top = top.map_or(LengthOrAuto::Auto, LengthOrAuto::px);
        bs.pos_mut().inset.left = left.map_or(LengthOrAuto::Auto, LengthOrAuto::px);
        bs
    };
    let filler = |id, h| block(id, sized(None, h, Color::rgb(240, 240, 240)), vec![]);
    // A sticky box inside a sticky box, in blocks and in a table's sticky head.
    let blocks = block(10, sized(None, 500.0, Color::rgb(220, 230, 245)), vec![
        block(11, stuck(Some(0.0), None, sized(None, 120.0, Color::rgb(30, 160, 60))), vec![
            block(12, stuck(Some(20.0), None, sized(Some(60.0), 20.0, Color::rgb(200, 40, 40))), vec![]),
        ]),
    ]);
    let th = element(23, Display::TableCell, stuck(None, Some(0.0), sized(Some(60.0), 24.0, Color::rgb(140, 40, 160))), vec![]);
    let row = element(22, Display::TableRow, BoxStyle::default(), vec![th]);
    let head = element(21, Display::TableHeaderGroup, stuck(Some(8.0), None, BoxStyle::default()), vec![row]);
    let body_cell = element(26, Display::TableCell, sized(Some(150.0), 400.0, Color::rgb(250, 240, 210)), vec![]);
    let body = element(24, Display::TableRowGroup, BoxStyle::default(), vec![element(25, Display::TableRow, BoxStyle::default(), vec![body_cell])]);
    let table = element(20, Display::Table, sized(Some(150.0), 424.0, Color::WHITE), vec![head, body]);
    for (name, section, inner) in [("blocks", blocks, 12), ("table", table, 23)] {
        let root = block(1, sized(Some(200.0), 2600.0, Color::WHITE), vec![filler(2, 900.0), section, filler(3, 1200.0)]);
        let viewport = Size::new(200.0, 160.0);
        let overscan = Size::new(0.0, 128.0);
        let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
        let index = PaintIndex::build(&tree);
        let win = build_display_list_windowed(&tree, &index, viewport, overscan);
        assert!(win.can_shift_scroll(viewport, Point::new(0.0, 40.0)), "{name}: nothing sticky is near the top");
        let near = tree.set_viewport_scroll(Point::new(0.0, tree.nodes[tree.index_of(LayoutNodeId(inner)).unwrap()].border_box.y));
        assert!(build_display_list_windowed(&tree, &index, viewport, overscan).has_nonroot_sticky_in_window, "{name}: {near:?}");
        sweep(&mut tree, &index, overscan, (0..=96).chain((0..96).rev()).map(|i| i as f32 * 25.0));
    }
}

#[test]
fn reused_paint_scratch_builds_the_same_lists() {
    use crate::{build_display_list_windowed_with_scratch, WindowPaintScratch};
    // Positioned boxes hoisted out of clipping ancestors walk the ancestor-chain buffers.
    let positioned = |id, children| {
        let mut bs = BoxStyle { position: Position::Relative, ..sized(Some(80.0), 40.0, Color::rgb(200, 40, 40)) };
        bs.pos_mut().z_index = Some(2);
        block(id, bs, children)
    };
    let clip = |id, children| block(id, BoxStyle { overflow_x: Overflow::Hidden, overflow_y: Overflow::Hidden, ..sized(Some(120.0), 60.0, Color::WHITE) }, children);
    let deep = block(1, sized(Some(200.0), 900.0, Color::WHITE), (0..8).map(|i| {
        let base = 10 + i * 10;
        clip(base, vec![clip(base + 1, vec![positioned(base + 2, vec![clip(base + 3, vec![positioned(base + 4, vec![])])])])])
    }).collect());
    let flat = block(1, sized(Some(200.0), 900.0, Color::WHITE), vec![clip(2, vec![positioned(3, vec![LayoutInputNode::text(4, "text")])])]);
    let viewport = Size::new(200.0, 160.0);
    let mut scratch = WindowPaintScratch::default();
    for root in [&deep, &flat, &deep] {
        let tree = compute_layout(root, viewport, &mut FixedTextMeasurer);
        let index = PaintIndex::build(&tree);
        let reused = build_display_list_windowed_with_scratch(&tree, &index, viewport, Size::new(0.0, 80.0), &mut scratch);
        let fresh = build_display_list_windowed_with_scratch(&tree, &index, viewport, Size::new(0.0, 80.0), &mut WindowPaintScratch::default());
        assert!(reused.list == fresh.list, "a reused scratch changes nothing");
        let full = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
        assert!(full.rgba == rasterize_display_list(&reused.list, &Default::default()).rgba);
    }
}

#[test]
fn promoted_scroller_includes_overscan_and_preserves_layer_identity() {
    use crate::{build_display_list_windowed_with_scratch, LayerProperty, WindowPaintScratch};
    use makepad_web_types::DisplayItem;
    let viewport = Size::new(100., 80.);
    let mut scratch = WindowPaintScratch::default();
    for insert in [false, true] {
        let mut style = ComputedStyle::default().anonymous_block();
        style.box_style.height = LengthOrAuto::px(40.);
        style.box_style.overflow_y = Overflow::Auto;
        style.box_style.fx_mut().will_change = vec!["transform".into(), "opacity".into()];
        style.box_style.ext.get_or_insert_with(Default::default)
            .set_extra(makepad_web_css::PropId::OverscrollBehaviorY, Some("contain".into()));
        let rows = (0..10).map(|k| {
            let mut row = ComputedStyle::default().anonymous_block();
            row.box_style.height = LengthOrAuto::px(20.);
            row.box_style.paint_mut().background_color = Color::rgb(k as u8 * 20, 0, 0);
            LayoutInputNode::element(10 + k, "div", row, Vec::new())
        }).collect();
        let mut children = vec![LayoutInputNode::element(2, "div", style, rows)];
        if insert {
            let mut sibling = ComputedStyle::default().anonymous_block();
            sibling.box_style.position = Position::Absolute;
            sibling.box_style.fx_mut().opacity = 0.6;
            sibling.box_style.pos_mut().z_index = Some(-1);
            sibling.box_style.height = LengthOrAuto::px(5.);
            sibling.box_style.width = LengthOrAuto::px(5.);
            sibling.box_style.paint_mut().background_color = Color::BLACK;
            children.insert(0, LayoutInputNode::element(3, "div", sibling, Vec::new()));
        }
        let root = LayoutInputNode::element(1, "div", ComputedStyle::default().anonymous_block(), children);
        let mut tree = compute_layout(&root, viewport, &mut FixedTextMeasurer);
        let mut window = build_display_list_windowed_with_scratch(&tree, &PaintIndex::build(&tree),
            viewport, Size::new(0., 40.), &mut scratch);
        let mut count = 0;
        for slot in window.list.layer_slots.iter().filter(|s| s.node == 2) {
            match (slot.property, &mut window.list.items[slot.item]) {
                (LayerProperty::Scroll(b), DisplayItem::PushScroll { offset, .. }) => {
                    assert_eq!((b.max.y, b.covered_max.y, b.chain), (160., 40., [true, false]));
                    offset.y = 40.;
                }
                (LayerProperty::Transform, DisplayItem::PushTransform(m)) => assert_eq!(*m, [1., 0., 0., 1., 0., 0.]),
                (LayerProperty::Opacity, DisplayItem::PushOpacity(a)) => assert_eq!(*a, 1.),
                _ => panic!("unexpected slot {slot:?}"),
            }
            count += 1;
        }
        assert_eq!(count, 3);
        tree.set_scroll_offset(LayoutNodeId(2), Point::new(0., 40.));
        let shifted = rasterize_display_list(&window.list, &Default::default());
        let fresh = rasterize_display_list(&build_display_list(&tree, viewport), &Default::default());
        assert_eq!(shifted.pixel(10, 10), Color::rgb(40, 0, 0));
        assert!(shifted.rgba == fresh.rgba);
    }
}
