//! `WebSurface` scroll bars and display-list installation.
#![forbid(unsafe_code)]
use super::*;
use std::sync::Arc;

fn list(viewport: (f32, f32), content: (f32, f32), scroll: Option<(f32, f32)>) -> wt::DisplayList {
    let mut items = vec![wt::DisplayItem::PushOpacity(1.0)];
    if let Some((x, y)) = scroll {
        items.push(wt::DisplayItem::PushScroll { id: wt::ScrollId(7), offset: wt::Point::new(1.0, 2.0) });
        items.push(wt::DisplayItem::PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(x, y) });
    }
    wt::DisplayList {
        viewport: wt::Size::new(viewport.0, viewport.1),
        content_size: wt::Size::new(content.0, content.1),
        background: wt::Color::WHITE,
        items,
        ..Default::default()
    }
}

#[test]
fn scrollbar_geometry_and_drag_math() {
    // Nothing to scroll, no bar: content that fits, to the half pixel, and an empty track.
    assert_eq!(compute_bar_geom(600.0, 600.0, 0.0, 600.0, 32.0), None, "content as tall as the viewport");
    assert_eq!(compute_bar_geom(600.0, 600.4, 0.0, 600.0, 32.0), None, "rounding slack is no scroll range");
    assert_eq!(compute_bar_geom(600.0, 300.0, 0.0, 600.0, 32.0), None, "content shorter than the viewport");
    assert_eq!(compute_bar_geom(600.0, 2400.0, 0.0, 0.0, 32.0), None, "no track to draw on");

    // The thumb is the viewport's share of the content and travels the rest of the track.
    let bar = compute_bar_geom(600.0, 2400.0, 0.0, 600.0, 32.0).expect("a page four viewports tall");
    assert_eq!((bar.thumb_len, bar.thumb_pos, bar.max_scroll), (150.0, 0.0, 1800.0), "thumb at the top");
    let mid = compute_bar_geom(600.0, 2400.0, 900.0, 600.0, 32.0).unwrap();
    assert_eq!(mid.thumb_pos, 225.0, "half way down the page is half way down the travel");
    let end = compute_bar_geom(600.0, 2400.0, 1800.0, 600.0, 32.0).unwrap();
    assert_eq!(end.thumb_pos + end.thumb_len, 600.0, "thumb ends at the end of the track");
    assert_eq!(compute_bar_geom(600.0, 2400.0, 9999.0, 600.0, 32.0).unwrap().thumb_pos, 450.0, "overscroll is clamped");
    assert_eq!(compute_bar_geom(600.0, 2400.0, -50.0, 600.0, 32.0).unwrap().thumb_pos, 0.0, "underscroll is clamped");

    // Dragging maps the thumb's place back to the scroll offset, exactly at both ends.
    assert_eq!(bar.scroll_at(0.0), 0.0, "thumb at the start");
    assert_eq!(bar.scroll_at(450.0), 1800.0, "thumb at the end");
    assert_eq!(bar.scroll_at(225.0), 900.0, "thumb in the middle");
    assert_eq!(bar.scroll_at(-80.0), 0.0, "dragged past the start");
    assert_eq!(bar.scroll_at(5000.0), 1800.0, "dragged past the end");
    for scroll in [0.0, 1.0, 450.0, 1799.0, 1800.0] {
        let at = compute_bar_geom(600.0, 2400.0, scroll, 600.0, 32.0).unwrap();
        assert!((at.scroll_at(at.thumb_pos) - scroll).abs() < 0.01, "drag undoes layout at {scroll}");
    }

    // A very long page keeps a thumb one can take hold of, and still reaches both ends.
    let long = compute_bar_geom(600.0, 600_000.0, 0.0, 600.0, 32.0).unwrap();
    assert_eq!(long.thumb_len, 32.0, "minimum thumb length");
    assert_eq!(long.scroll_at(600.0 - 32.0), 599_400.0, "the end of the travel is the end of the page");
    // A track shorter than the minimum thumb: the thumb fills it and cannot move.
    let tiny = compute_bar_geom(20.0, 400.0, 100.0, 20.0, 32.0).unwrap();
    assert_eq!((tiny.thumb_len, tiny.thumb_pos, tiny.scroll_at(10.0)), (20.0, 0.0, 0.0), "thumb as long as its track");

    // The viewport's offset is the outermost scroll's, not a scrolled box's; none is (0, 0).
    assert_eq!(scroll_offset_of(&list((800.0, 600.0), (800.0, 2400.0), Some((30.0, 900.0)))), wt::Point::new(30.0, 900.0));
    assert_eq!(scroll_offset_of(&list((800.0, 600.0), (800.0, 2400.0), None)), wt::Point::ZERO);

    // One bar takes the whole edge; two leave the corner to each other.
    let down_only = bars_of(&list((800.0, 600.0), (800.0, 2400.0), None), wt::Point::ZERO, wt::Size::new(800., 600.));
    assert_eq!((down_only[0], down_only[1].map(|b| b.track_len)), (None, Some(600.0)), "vertical bar alone");
    let both = bars_of(&list((800.0, 600.0), (1600.0, 2400.0), None), wt::Point::new(400.0, 0.0), wt::Size::new(800., 600.));
    assert_eq!(both.map(|b| b.map(|b| b.track_len)), [Some(800.0 - BAR_TRACK), Some(600.0 - BAR_TRACK)], "corner left free");
    assert_eq!(both[0].unwrap().thumb_pos, (788.0 - 394.0) * 0.5, "the bar across follows the x offset");
    assert_eq!(bars_of(&list((800.0, 600.0), (800.0, 600.0), None), wt::Point::ZERO, wt::Size::new(800., 600.)), [None; 2], "a page that fits has no bars");
}

#[test]
fn css_scrollbars_are_the_live_bars() {
    use wt::ScrollTrack::*;
    let view = wt::Size::new(800., 600.);
    let page = |bars| wt::DisplayList { scrollbars: bars, ..list((800., 600.), (1588., 2400.), None) };
    let styled = wt::Scrollbars { thickness: 12., gutters: wt::Size::new(12., 12.), ..Default::default() };
    // The scroll range ends where the scrollport does, not at the gutter's far edge.
    let bars = bars_of(&page(styled), wt::Point::new(0., 1812.), view);
    assert_eq!(bars.map(|b| b.unwrap().max_scroll), [800., 1812.]);
    assert_eq!(bars[1].unwrap().thumb_pos + bars[1].unwrap().thumb_len, 588.);
    // At the left edge the bar across starts after the bar down, and a right-to-left page
    // scrolls it from its negative end.
    let rtl = page(wt::Scrollbars { left: true, reversed: [true, false], ..styled });
    assert_eq!(bar_tracks(&rtl, view), [Some((12., 788.)), Some((0., 588.))]);
    let across = |x| bars_of(&rtl, wt::Point::new(x, 0.), view)[0].unwrap();
    assert_eq!((across(-800.).thumb_pos, across(0.).thumb_pos + across(0.).thumb_len), (0., 788.));
    // `scrollbar-width: none` and a locked axis have none, whatever overflows.
    assert_eq!(bar_tracks(&page(wt::Scrollbars { tracks: [Never; 2], ..Default::default() }), view), [None; 2]);
    let down = page(wt::Scrollbars { tracks: [Never, Auto], ..styled });
    assert_eq!(bar_tracks(&down, view), [None, Some((0., 600.))]);
    // `overflow: scroll` keeps the empty track of a gutter, but no overlay bar without a thumb.
    let fits = |bars| wt::DisplayList { scrollbars: bars, ..list((800., 600.), (788., 588.), None) };
    let always = wt::Scrollbars { tracks: [Never, Always], ..styled };
    assert_eq!(bar_tracks(&fits(always), view), [None, Some((0., 600.))]);
    assert_eq!(bars_of(&fits(always), wt::Point::ZERO, view), [None; 2]);
    assert_eq!(bar_tracks(&fits(wt::Scrollbars { tracks: [Always; 2], ..Default::default() }), view), [None; 2]);
}

#[test]
fn the_pointer_meets_css_scrollbars_where_they_are_drawn() {
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let mut show = |surface: &mut WebSurface, bars| surface.set_display_list(&mut cx,
            Rc::new(wt::DisplayList { scrollbars: bars, ..list((800., 600.), (1600., 2400.), Some((-800., 0.))) }));
        let thin = wt::Scrollbars { thickness: 6., gutters: wt::Size::new(6., 6.), ..Default::default() };
        show(&mut surface, thin);
        assert_eq!([(790., 10.), (787., 10.), (10., 590.)].map(|(x, y)| surface.bar_at(x, y)), [Some(1), None, Some(0)]);
        show(&mut surface, wt::Scrollbars { tracks: [wt::ScrollTrack::Never; 2], ..Default::default() });
        assert_eq!([(799., 10.), (10., 599.)].map(|(x, y)| surface.bar_at(x, y)), [None; 2], "the page has its edges to itself");
        show(&mut surface, wt::Scrollbars { left: true, reversed: [true, false], ..thin });
        assert_eq!([(3., 10.), (797., 10.)].map(|(x, y)| surface.bar_at(x, y)), [Some(1), None]);
        surface.press_bar(&mut cx, 0, 6.);
        let actions = cx.capture_actions(|cx| surface.drag_bar(cx, 800.));
        let to = actions.filter_widget_actions(surface.uid).find_map(|a| match a.cast::<WebSurfaceAction>() {
            WebSurfaceAction::ScrollTo { x, y } => Some((x, y)),
            _ => None,
        });
        assert_eq!(to, Some((0., 0.)), "dragged from the far left to the start of a right-to-left page");
    });
}

#[test]
fn live_resize_positions_tracks_at_the_drawable_edges_with_the_committed_scroll_range() {
    let list = list((800., 600.), (1600., 2400.), None);
    for size in [wt::Size::new(1200., 750.), wt::Size::new(400., 450.)] {
        let bars = bars_of(&list, wt::Point::new(400., 900.), size);
        for (axis, extent, end) in [(0, size.width, 800.), (1, size.height, 1800.)] {
            let bar = bars[axis].unwrap();
            assert_eq!(bar.track_len, extent - BAR_TRACK);
            assert_eq!(bar.scroll_at(bar.thumb_pos), end * 0.5);
            assert_eq!(bar.scroll_at(extent), end);
        }
    }
}

#[test]
fn live_resize_keeps_the_grabbed_fraction_of_the_thumb_under_the_pointer() {
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let page = list((800., 600.), (800., 1200.), None);
        surface.compositor.committed = Some(CompositorFrame { viewport: page.viewport, dpi: 1., ..Default::default() });
        surface.set_display_list(&mut cx, Rc::new(page));
        surface.press_bar(&mut cx, 1, 225.); // three quarters along the 300px thumb
        for (height, pointer, scroll) in [(300., 262.5, 600.), (1200., 750., 300.)] {
            surface.report_viewport(&mut cx, (800., height, 1.));
            let actions = cx.capture_actions(|cx| surface.drag_bar(cx, pointer));
            let target = actions.filter_widget_actions(surface.uid).find_map(|a| match a.cast::<WebSurfaceAction>() {
                WebSurfaceAction::ScrollTo { x, y } => Some((x, y)),
                _ => None,
            });
            assert_eq!(target, Some((0., scroll)));
        }
    });
}

#[test]
fn a_resized_drawable_updates_the_clip_even_during_page_zoom() {
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        surface.report_viewport(&mut cx, (800., 600., 2.));
        surface.compositor.committed = Some(CompositorFrame {
            viewport: wt::Size::new(400., 300.), dpi: 4., ..Default::default()
        });
        let zooming = list((1000., 750.), (1000., 4800.), None);
        surface.begin_page_zoom(2.5);
        assert_eq!(surface.viewport(&zooming), zooming.viewport, "a pending zoom keeps its scale");
        surface.report_viewport(&mut cx, (960., 640., 2.));
        assert_eq!(surface.viewport(&zooming), wt::Size::new(960., 640.), "the drawable was resized");
        surface.report_viewport(&mut cx, (1600., 1200., 1.));
        assert_eq!(surface.viewport(&zooming), wt::Size::new(1600., 1200.), "same physical size on a different monitor");
    });
}

#[test]
fn live_resize_maps_pinched_input_and_embedded_wheel_remainders() {
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use wt::DisplayItem::*;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let child = wt::SurfaceId(12);
        let viewport = wt::Size::new(800., 600.);
        surface.compositor.on_frame_committed(CompositorFrame { viewport, dpi: 1., ..Default::default() });
        surface.set_display_list(&mut cx, Rc::new(wt::DisplayList { viewport, items: vec![
            PushClip { rect: wt::Rect::new(320., 160., 160., 80.), radii: wt::BorderRadii::ZERO },
            EmbedSurface { surface_id: child, rect: wt::Rect::new(300., 100., 200., 200.), clip_radii: wt::BorderRadii::ZERO },
            PopClip,
        ], ..Default::default() }));
        surface.resources().register_surface(child);
        assert!(surface.resources().commit_surface(child, CompositorFrame {
            nav_epoch: 1, frame_rev: 1, viewport: wt::Size::new(100., 100.), ..Default::default()
        }));
        let size = wt::Size::new(1600., 300.);
        surface.report_viewport(&mut cx, (size.width, size.height, 1.));
        assert_eq!(surface.input_transform(), Affine::IDENTITY);
        assert!(surface.hit_surface(wt::Point::new(650., 75.)).is_none(), "outside the original clip");
        surface.compositor.pinch(wt::Point::new(400., 200.), 2., viewport);
        let at = surface.input_transform().map_point(wt::Point::new(440., 240.));
        assert_eq!(at, wt::Point::new(420., 220.));
        let hit = surface.hit_surface(at).unwrap();
        assert_eq!(hit.point, wt::Point::new(120., 120.));
        let delta = hit.child_delta(40., 10.);
        assert_eq!(delta, wt::Point::new(40., 10.));
        assert_eq!(hit.parent_delta(delta), wt::Point::new(40., 10.));
        assert!(surface.resources().commit_surface(child, CompositorFrame {
            nav_epoch: 1, frame_rev: 2, viewport: wt::Size::new(200., 50.), ..Default::default()
        }));
        let hit = surface.hit_surface(at).unwrap();
        assert_eq!(hit.point, wt::Point::new(120., 120.));
        assert_eq!(hit.child_delta(40., 10.), delta);
        assert_eq!(hit.parent_delta(wt::Point::new(10., 5.)), wt::Point::new(10., 5.));
    });
}

#[test]
fn set_display_list_with_gen_reuses_spatial_index_without_eq_scan() {
    use crate::wt::DisplayItem::*;
    use crate::{can_reuse_for_scroll_update, plan_paint_indexed, plan_paint_with, PlanEnv};
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let fill = |y: f32, color| FillRect { rect: wt::Rect::new(0.0, y, 400.0, 30.0), color, radii: wt::BorderRadii::ZERO };
        // 300 rows under a root scroll, the first one `shade` grey, and a fixed header.
        let page = |sy: f32, shade: u8| {
            let mut items = vec![PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, sy) }];
            items.extend((0..300).map(|i| fill(i as f32 * 40.0, if i == 0 { wt::Color::rgb(shade, shade, shade) } else { wt::Color::WHITE })));
            items.extend([PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, sy]), fill(0.0, wt::Color::BLACK), PopTransform, PopScroll]);
            Rc::new(wt::DisplayList { viewport: wt::Size::new(400.0, 300.0), content_size: wt::Size::new(400.0, 12_000.0),
                background: wt::Color::WHITE, items, ..Default::default() })
        };
        let fixed = 301;
        let first = page(0.0, 0);
        surface.set_display_list_with_gen(&mut cx, first.clone(), 7, 1.0);
        assert!(surface.spatial_index.is_some() && surface.spatial_reuse_count() == 0, "the first list builds its index");

        // (a) The same generation moves the index in place, without the scan that a static
        // change (the first row's colour) would fail.
        let next = page(120.0, 90);
        assert!(!can_reuse_for_scroll_update(&first, &next, surface.spatial_index.as_ref().unwrap()), "a scan refuses the repaint");
        surface.set_display_list_with_gen(&mut cx, next.clone(), 7, 1.0);
        assert_eq!(surface.spatial_reuse_count(), 1, "same generation reuses the index");
        let index = surface.spatial_index.as_ref().unwrap();
        assert_eq!(plan_paint_indexed(&next, index, PlanEnv::default()), plan_paint_with(&next, PlanEnv::default()));

        // (b) A list that breaks the generation's promise (its fixed translation is gone) rebuilds.
        let mut broken = (*page(240.0, 90)).clone();
        broken.items[fixed] = fill(0.0, wt::Color::BLACK);
        broken.items[fixed + 2] = fill(40.0, wt::Color::BLACK);
        let broken = Rc::new(broken);
        surface.set_display_list_with_gen(&mut cx, broken.clone(), 7, 1.0);
        assert_eq!(surface.spatial_reuse_count(), 1, "a changed moving item rebuilds");
        let index = surface.spatial_index.as_ref().unwrap();
        assert_eq!(plan_paint_indexed(&broken, index, PlanEnv::default()), plan_paint_with(&broken, PlanEnv::default()));
        // Another zoom is another structure.
        surface.set_display_list_with_gen(&mut cx, page(0.0, 90), 8, 1.0);
        surface.set_display_list_with_gen(&mut cx, page(60.0, 90), 8, 1.25);
        assert_eq!(surface.spatial_reuse_count(), 1, "a zoom change rebuilds");

        // (c) Releasing the layers (a tab switch) forgets the generation.
        surface.set_display_list_with_gen(&mut cx, page(100.0, 90), 8, 1.25);
        assert_eq!(surface.spatial_reuse_count(), 2);
        surface.release_layers(&mut cx);
        assert_eq!(surface.spatial_structure_gen, None, "release_layers invalidates the generation");
        surface.set_display_list_with_gen(&mut cx, page(200.0, 90), 8, 1.25);
        assert_eq!(surface.spatial_reuse_count(), 2, "the first list after a release rebuilds");
        // The legacy install never trusts a generation.
        surface.set_display_list(&mut cx, page(300.0, 90));
        assert_eq!((surface.spatial_structure_gen, surface.spatial_reuse_count()), (None, 3), "a legacy scroll reuse still counts");

        // (d) An index that cannot model its list (an SVG clip path) is kept as built: a rebuild
        // would find the same, and such a list is planned whole.
        let unmodelled = |sy: f32| {
            let mut list = (*page(sy, 90)).clone();
            let clip = wt::SvgClipPathData { bbox: wt::Rect::new(0.0, 0.0, 20.0, 20.0), svg: wt::SvgHandle(1), clip_id: "c".into() };
            list.items.splice(1..1, [clip.into(), fill(0.0, wt::Color::BLACK), PopClip]);
            Rc::new(list)
        };
        surface.set_display_list_with_gen(&mut cx, unmodelled(0.0), 9, 1.0);
        assert_eq!(surface.spatial_reuse_count(), 3);
        let next = unmodelled(80.0);
        surface.set_display_list_with_gen(&mut cx, next.clone(), 9, 1.0);
        assert_eq!(surface.spatial_reuse_count(), 4, "an unmodelled list keeps its index on scroll");
        let index = surface.spatial_index.as_ref().unwrap();
        assert_eq!(plan_paint_indexed(&next, index, PlanEnv::default()), plan_paint_with(&next, PlanEnv::default()));
    });
}

/// While the site is busy the compositor scrolls the shown list in place; a frame the site
/// committed before the newest scroll is shown at the compositor's scroll, never its own.
#[test]
fn late_site_commit_never_snaps_scroll_backwards() {
    use crate::compositor::*;
    use crate::wt::DisplayItem::*;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        // 300 rows scrolled to `y` under a fixed header (item 301).
        let page = |y: f32, shade: u8| {
            let fill = |top: f32, color| FillRect { rect: wt::Rect::new(0.0, top, 400.0, 30.0), color, radii: wt::BorderRadii::ZERO };
            let mut items = vec![PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, y) }];
            items.extend((0..300).map(|i| fill(i as f32 * 40.0, wt::Color::rgb(shade, shade, shade))));
            items.extend([PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, y]), fill(0.0, wt::Color::BLACK), PopTransform, PopScroll]);
            wt::DisplayList { viewport: wt::Size::new(400.0, 300.0), content_size: wt::Size::new(400.0, 12_000.0), background: wt::Color::WHITE, items, ..Default::default() }
        };
        let plan = Arc::new(ScrollShiftPlan { fixed_indices: vec![301], sticky_slots: Vec::new() });
        // The site's frame at `y`, covering 384 px above and below the viewport.
        let frame = |ack: u64, y: f32, shade: u8| CompositorFrame {
            frame_rev: ack + 1, nav_epoch: 1, ack_scroll_seq: ack, viewport: wt::Size::new(400.0, 300.0), scroll_offset: wt::Point::new(0.0, y),
            content_size: wt::Size::new(400.0, 12_000.0), can_shift_scroll: true, shift_plan: plan.clone(),
            overscan_rect: wt::Rect::new(-128.0, y - 384.0, 656.0, 1068.0), display_list: Arc::new(page(y, shade)), ..Default::default()
        };
        // The host's install: the new list, shifted where the compositor says, then shown.
        let install = |surface: &mut WebSurface, cx: &mut Cx, f: CompositorFrame| {
            let list = f.display_list.clone();
            let action = surface.install_compositor_frame(cx, f, 1.0);
            if let FrameInstallAction::Install { scroll, shifted } = action {
                let mut list = (*list).clone();
                assert!(!shifted || makepad_web_paint::shift_display_list_root_scroll(&mut list, &plan, 0, scroll, 1.0));
                surface.set_display_list_with_gen(cx, Rc::new(list), 7, 1.0);
            }
            action
        };
        install(&mut surface, &mut cx, frame(0, 1000.0, 200));
        let before = Rc::as_ptr(surface.display_list().unwrap());
        for tick in 1..=3u64 {
            let r = surface.apply_compositor_scroll(&mut cx, 10.0, 10.0, 0.0, 60.0, 1.0);
            let CompositorScrollResult::AsyncShifted { scroll_seq, target, .. } = r else { panic!("tick {tick}: {r:?}") };
            assert_eq!((scroll_seq, target.y), (tick, 1000.0 + 60.0 * tick as f32), "each wheel moves at once");
        }
        assert_eq!(Rc::as_ptr(surface.display_list().unwrap()), before, "shifted in place, never copied");
        assert_eq!((surface.scroll.y, surface.compositor().displayed_scroll.y), (1180.0, 1180.0));
        assert!(matches!(surface.display_list().unwrap().items[301], PushTransform(m) if m[5] == 1180.0), "the fixed header follows");

        // The site commits against the first tick only now: its new content, at the compositor's scroll.
        assert_eq!(install(&mut surface, &mut cx, frame(1, 1060.0, 90)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1180.0), shifted: true });
        assert_eq!(surface.scroll.y, 1180.0, "no snap back to the frame's own 1060");
        assert!(matches!(&surface.display_list().unwrap().items[1], FillRect { color, .. } if color.r == 90), "the late frame's content shows");
        assert_eq!(install(&mut surface, &mut cx, frame(0, 1000.0, 200)), FrameInstallAction::Drop, "an older ack never replaces it");
        assert_eq!(install(&mut surface, &mut cx, frame(3, 1180.0, 90)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1180.0), shifted: false });
        assert_eq!(surface.scroll.y, 1180.0);

        // At 200% the list sits under one scale transform: the shift skips it and scales the root.
        let base = page(1180.0, 90);
        let mut items = vec![PushScroll { id: wt::ScrollId(0), offset: wt::Point::new(0.0, 2360.0) }, PushTransform([2.0, 0.0, 0.0, 2.0, 0.0, 0.0])];
        items.extend_from_slice(&base.items[1..base.items.len() - 1]);
        items.extend([PopTransform, PopScroll]);
        surface.set_display_list_with_gen(&mut cx, Rc::new(wt::DisplayList { items, ..base }), 8, 2.0);
        assert!(surface.shift_active_display_list(&mut cx, wt::Point::new(0.0, 1240.0), 2.0));
        let list = surface.display_list().unwrap();
        assert!(matches!(list.items[0], PushScroll { offset, .. } if offset.y == 2480.0), "the root scroll is in surface points");
        assert!(matches!(list.items[302], PushTransform(m) if m[5] == 1240.0), "the fixed header stays in CSS px");
        assert_eq!((surface.scroll.y, surface.compositor().displayed_scroll.y), (2480.0, 1240.0), "the shown scroll in CSS px");

        // The shown list again, with a plan naming another item: nothing moves, and the shown
        // scroll stays where the list is, which tells the host to install the list afresh.
        surface.compositor_mut().move_to(wt::Point::new(0.0, 1300.0));
        let stale_plan = Arc::new(ScrollShiftPlan { fixed_indices: vec![1], sticky_slots: Vec::new() });
        let bad = CompositorFrame { shift_plan: stale_plan, ..frame(3, 1180.0, 90) };
        assert_eq!(surface.install_compositor_frame(&mut cx, bad, 2.0), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1300.0), shifted: true });
        assert_eq!((surface.scroll.y, surface.compositor().displayed_scroll.y), (2480.0, 1240.0), "a failed shift is never recorded");
    });
}

/// A page moves its own focus on Tab: with the surface one of the window's tab stops, as a browser
/// makes it, Tab reaches the page and the keyboard stays with it. From another stop, Tab still
/// brings the keyboard into the page.
#[test]
fn tab_in_a_page_reaches_it_and_keeps_the_keyboard_there() {
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::makepad_script::script;
    use makepad_widgets::nav_control::NavControl;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| {
            makepad_widgets::script_mod(vm);
            crate::script_mod(vm);
        });
        let cx: &mut Cx = &mut cx;
        let (root, mut nav) = cx.with_vm(|vm| {
            let root = vm.eval(script! {
                use mod.prelude.widgets.*
                use mod.widgets.*
                View{ width: Fill height: Fill flow: Down save := Button{text: "Save"} page := WebSurface{width: Fill height: 100} }
            });
            let nav = vm.eval(script! { use mod.widgets.* NavControl{} });
            (WidgetRef::script_from_value(vm, root), NavControl::script_from_value(vm, nav))
        });
        let size = dvec2(320.0, 200.0);
        let pass = DrawPass::new(cx);
        pass.set_size(cx, size);
        let mut list = DrawList2d::new(cx);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            root.draw_all(&mut cx2d, &mut Scope::empty());
            let page = root.widget(&cx2d, ids!(page)).area();
            cx2d.add_nav_stop(page, NavRole::TextInput, Inset::default());
            cx2d.end_pass_sized_turtle();
            list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        }
        let (save, page) = (root.widget(cx, ids!(save)).area(), root.widget(cx, ids!(page)).area());
        let surface = root.widget(cx, ids!(page)).widget_uid();
        // Tab as the window hands it out: its tab stops first, then the widget with the keyboard.
        let mut tab = |cx: &mut Cx, shift: bool| {
            let key = KeyEvent { key_code: KeyCode::Tab, modifiers: KeyModifiers { shift, ..Default::default() }, ..Default::default() };
            nav.handle_event(cx, &Event::KeyDown(key.clone()), list.id());
            let actions = cx.capture_actions(|cx| root.handle_event(cx, &Event::KeyDown(key), &mut Scope::empty()));
            cx.action(());
            cx.handle_actions();
            actions.filter_widget_actions(surface).filter_map(|a| match a.cast::<WebSurfaceAction>() {
                WebSurfaceAction::Input(wt::WebInputEvent::KeyDown { key, shift, .. }) => Some((key, shift)),
                _ => None,
            }).collect::<Vec<_>>()
        };
        cx.set_key_focus(save);
        cx.action(());
        cx.handle_actions();
        assert_eq!(tab(cx, false), [], "the button's Tab is the window's");
        assert_eq!(cx.key_focus(), page, "Tab from another stop brings the keyboard into the page");
        for shift in [false, true, false] {
            assert_eq!(tab(cx, shift), [("Tab".to_string(), shift)], "the page has its Tab");
            assert_eq!(cx.key_focus(), page, "and keeps the keyboard");
        }
    });
}
