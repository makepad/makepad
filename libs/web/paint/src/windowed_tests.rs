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
fn windowed_paint_and_indexed_hit_test_match_full_walk_pixel_for_pixel() {
    let mut children = Vec::new();
    let fixed_bs = BoxStyle {
        display: Display::Block,
        position: Position::Fixed,
        width: LengthOrAuto::px(200.0),
        height: LengthOrAuto::px(24.0),
        background_color: Color::rgb(20, 40, 80),
        z_index: Some(10),
        ..Default::default()
    };
    children.push(LayoutInputNode::element(
        2,
        "div",
        ComputedStyle { box_style: fixed_bs, ..Default::default() },
        vec![],
    ));
    for i in 0..120u32 {
        let mut card_bs = BoxStyle {
            display: Display::Block,
            width: LengthOrAuto::px(200.0),
            height: LengthOrAuto::px(40.0),
            background_color: if i % 2 == 0 {
                Color::rgb(240, 240, 240)
            } else {
                Color::rgb(220, 230, 245)
            },
            border_width: makepad_web_types::EdgeSizes::all(1.0),
            border_style: [BorderStyle::Solid; 4],
            border_color: [Color::rgb(120, 120, 120); 4],
            ..Default::default()
        };
        if i % 10 == 0 {
            card_bs.opacity = 0.75;
        }
        if i == 15 {
            card_bs.transform = vec![TransformOp::Translate(
                LengthPercentage::Px(12.0),
                LengthPercentage::Px(-4.0),
            )];
        }
        if i == 25 {
            card_bs.filter = vec![Filter::Blur(4.0)];
        }
        if i == 45 {
            card_bs.outline_width = 4.0;
            card_bs.outline_offset = 6.0;
            card_bs.outline_style = BorderStyle::Solid;
            card_bs.outline_color = Color::rgb(190, 40, 160);
        }
        let inner = if i == 30 {
            let mut sticky_bs = BoxStyle {
                display: Display::Block,
                position: Position::Sticky,
                height: LengthOrAuto::px(16.0),
                background_color: Color::rgb(200, 50, 50),
                ..Default::default()
            };
            sticky_bs.inset.top = LengthOrAuto::px(24.0);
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
            box_style: BoxStyle {
                display: Display::Block,
                position: Position::Relative,
                width: LengthOrAuto::px(180.0),
                height: LengthOrAuto::px(400.0),
                background_color: Color::rgb(50, 180, 90),
                ..Default::default()
            },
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

    let root_bs = BoxStyle { display: Display::Block, background_color: Color::WHITE, ..Default::default() };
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
    BoxStyle { width: w.map_or(LengthOrAuto::Auto, LengthOrAuto::px), height: LengthOrAuto::px(h), background_color: color, ..Default::default() }
}

/// A sticky box `w`×`h`, `margin-left: ml`, with insets `[top, right, bottom, left]`.
fn sticky(id: u32, (w, h, ml): (f32, f32, f32), insets: [Option<f32>; 4], color: Color) -> LayoutInputNode {
    let mut bs = BoxStyle { position: Position::Sticky, ..sized(Some(w), h, color) };
    bs.margin.left = LengthOrAuto::px(ml);
    let [t, r, b, l] = insets.map(|v| v.map_or(LengthOrAuto::Auto, LengthOrAuto::px));
    (bs.inset.top, bs.inset.right, bs.inset.bottom, bs.inset.left) = (t, r, b, l);
    block(id, bs, vec![])
}

#[test]
fn sticky_shift_scroll_matches_full_windowed_paint_at_every_offset() {
    let px = |v: f32| Some(v);
    let mut transformed = sticky(41, (60.0, 20.0, 20.0), [px(12.0), None, None, None], Color::rgb(230, 140, 20));
    if let LayoutInputNode::Element { style, .. } = &mut transformed {
        style.box_style.transform = vec![TransformOp::Translate(LengthPercentage::Px(15.0), LengthPercentage::Px(3.0))];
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
        style.box_style.inset.top = LengthOrAuto::px(0.0);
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
    let sticky_style = |top, width, height, color| BoxStyle {
        position: Position::Sticky,
        inset: Edges { top: LengthOrAuto::px(top), ..Default::default() },
        ..sized(Some(width), height, color)
    };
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
    let overflow = block(23, BoxStyle {
        transform: vec![TransformOp::Translate(LengthPercentage::Px(0.0), LengthPercentage::Px(-16.0))],
        outline_style: BorderStyle::Solid, outline_width: 1.0, outline_color: marker,
        ..sized(Some(15.0), 6.0, marker)
    }, vec![]);
    let mut both = sticky_style(20.0, 48.0, 20.0, Color::rgb(74, 91, 150));
    both.inset.left = LengthOrAuto::px(10.0);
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
    pinned.inset.top = LengthOrAuto::px(0.0);
    let reversed = BoxStyle { display: Display::Flex, flex_direction: FlexDirection::ColumnReverse, overflow_y: Overflow::Auto,
        ..sized(Some(180.0), 100.0, Color::WHITE) };
    let root = block(1, sized(Some(200.0), 3000.0, Color::WHITE), vec![
        block(10, sized(None, 2000.0, Color::rgb(245, 245, 245)), vec![
            block(11, pinned, vec![block(12, sized(None, 400.0, Color::rgb(230, 230, 250)), vec![])]),
        ]),
        LayoutInputNode::element(20, "div", ComputedStyle { box_style: reversed, ..Default::default() },
            vec![block(21, BoxStyle { flex_shrink: 0.0, ..sized(None, 400.0, Color::rgb(250, 230, 230)) }, vec![])]),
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
