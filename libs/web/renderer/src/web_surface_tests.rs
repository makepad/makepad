//! `WebSurface` scroll bars and display-list installation.
use super::*;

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
    let down_only = bars_of(&list((800.0, 600.0), (800.0, 2400.0), None), wt::Point::ZERO);
    assert_eq!((down_only[0], down_only[1].map(|b| b.track_len)), (None, Some(600.0)), "vertical bar alone");
    let both = bars_of(&list((800.0, 600.0), (1600.0, 2400.0), None), wt::Point::new(400.0, 0.0));
    assert_eq!(both.map(|b| b.map(|b| b.track_len)), [Some(800.0 - BAR_TRACK), Some(600.0 - BAR_TRACK)], "corner left free");
    assert_eq!(both[0].unwrap().thumb_pos, (788.0 - 394.0) * 0.5, "the bar across follows the x offset");
    assert_eq!(bars_of(&list((800.0, 600.0), (800.0, 600.0), None), wt::Point::ZERO), [None; 2], "a page that fits has no bars");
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
                background: wt::Color::WHITE, items })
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
    });
}
