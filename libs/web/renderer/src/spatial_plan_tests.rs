//! `spatial_plan` against the full planner: every indexed plan equals `plan_paint_with`.
use super::*;
use crate::paint_plan::plan_paint_with;
use crate::wt::{BorderRadii, Color, DisplayItem, DisplayList, FilterOp, Point, Rect, ScrollId, Size};

#[test]
fn indexed_plan_matches_full_plan_across_scrolls_and_effects() {
    let viewport = Size::new(800.0, 600.0);
    let mut items = Vec::new();
    items.push(DisplayItem::PushScroll { id: ScrollId(0), offset: Point::ZERO });
    for i in 0..400u32 {
        let y = 50.0 + i as f32 * 120.0;
        items.push(DisplayItem::FillRect {
            rect: Rect::new(20.0, y, 760.0, 100.0),
            color: Color::rgb(240, 240, 240),
            radii: BorderRadii::ZERO,
        });
        if i % 5 == 0 {
            items.push(DisplayItem::PushOpacity(0.75));
            items.push(DisplayItem::FillRect {
                rect: Rect::new(40.0, y + 10.0, 100.0, 24.0),
                color: Color::rgb(30, 90, 200),
                radii: BorderRadii::ZERO,
            });
            items.push(DisplayItem::FillRect {
                rect: Rect::new(60.0, y + 14.0, 80.0, 16.0),
                color: Color::rgb(255, 255, 255),
                radii: BorderRadii::ZERO,
            });
            items.push(DisplayItem::PopOpacity);
        }
        if i == 100 {
            items.push(DisplayItem::PushFilter {
                bounds: Rect::new(40.0, y, 200.0, 80.0),
                ops: vec![FilterOp::Blur(4.0)],
            });
            items.push(DisplayItem::FillRect {
                rect: Rect::new(40.0, y, 200.0, 80.0),
                color: Color::rgb(200, 40, 40),
                radii: BorderRadii::ZERO,
            });
            items.push(DisplayItem::PopFilter);
        }
        if i == 150 {
            items.push(DisplayItem::PushClip {
                rect: Rect::new(40.0, y, 300.0, 50.0),
                radii: BorderRadii::all(6.0),
            });
            items.push(DisplayItem::FillRect {
                rect: Rect::new(40.0, y, 300.0, 50.0),
                color: Color::rgb(50, 180, 90),
                radii: BorderRadii::ZERO,
            });
            items.push(DisplayItem::PopClip);
        }
    }
    // Fixed toolbar at the end.
    let fixed_idx = items.len();
    items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]));
    items.push(DisplayItem::FillRect {
        rect: Rect::new(0.0, 0.0, 800.0, 40.0),
        color: Color::rgb(20, 30, 50),
        radii: BorderRadii::ZERO,
    });
    items.push(DisplayItem::PopTransform);
    items.push(DisplayItem::PopScroll);

    let mut list = DisplayList {
        viewport,
        content_size: Size::new(800.0, 49_000.0),
        background: Color::WHITE,
        items,
    };
    let index = DisplayListSpatialIndex::build(&list);
    assert!(index.usable);

    for scroll_y in [0.0f32, 1200.0, 12_000.0, 18_000.0, 40_000.0] {
        list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, scroll_y) };
        list.items[fixed_idx] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, scroll_y]);
        let full = plan_paint_with(&list, PlanEnv::default());
        let indexed = plan_paint_indexed(&list, &index, PlanEnv::default());
        assert_eq!(full.ops, indexed.ops, "ops mismatch at scroll_y={scroll_y}");
        assert_eq!(full.layers, indexed.layers, "layers mismatch at scroll_y={scroll_y}");
        assert_eq!(full.stats, indexed.stats, "stats mismatch at scroll_y={scroll_y}");
    }
}

#[test]
fn spatial_index_reused_on_scroll_matches_fresh_build_query_results() {
    use wt::DisplayItem::*;
    let translate = |y| PushTransform([1., 0., 0., 1., 0., y]);
    let fill = |y| FillRect { rect: Rect::new(0., y, 80., 17.5), radii: BorderRadii::ZERO, color: Color::WHITE };
    let mut items = vec![PushScroll { id: ScrollId(0), offset: Point::ZERO }];
    items.extend((0..100).map(|row| fill(row as f32 * 25.)));
    let fixed = items.len();
    items.extend([translate(0.), fill(0.), PopTransform]);
    let sticky = items.len() + 1;
    items.extend([PushOpacity(0.5), translate(0.), fill(124.5), fill(130.), PopTransform, PopOpacity, PopScroll]);
    let mut prev = DisplayList { viewport: Size::new(100., 90.), items, ..Default::default() };
    let mut index = DisplayListSpatialIndex::build(&prev);
    let bvh = index.bvh.as_ref().unwrap().nodes.as_ptr();
    let mut reused = PaintPlanScratch::default();
    for sy in [80.5_f32, 240., 900., 124.5, 0.] {
        let scroll = Point::new(0., sy);
        let mut next = prev.clone();
        next.items[0] = PushScroll { id: ScrollId(0), offset: scroll };
        next.items[fixed] = translate(sy);
        next.items[sticky] = translate((sy - 124.5).clamp(0., 300.));
        assert!(can_reuse_for_scroll_update(&prev, &next, &index));
        let mut repaint = next.clone();
        if let FillRect { color, .. } = &mut repaint.items[1] { *color = Color::BLACK; }
        assert!(!can_reuse_for_scroll_update(&prev, &repaint, &index), "same-size repaint");
        repaint = next.clone();
        repaint.items.swap(1, 2);
        assert!(!can_reuse_for_scroll_update(&prev, &repaint, &index), "item order");
        repaint = next.clone();
        repaint.items[sticky] = PushTransform([2., 0., 0., 2., 0., sy]);
        assert!(!can_reuse_for_scroll_update(&prev, &repaint, &index), "changed linear transform");

        index.apply_scroll_update(scroll, &next.items);
        assert_eq!(bvh, index.bvh.as_ref().unwrap().nodes.as_ptr());
        let fresh_index = DisplayListSpatialIndex::build(&next);
        let mut fresh = PaintPlanScratch::default();
        for window in [viewport_of(&next), Rect::new(0., 13.25, 50., 45.)] {
            plan_windowed_into(&next, &index, window, PlanEnv::default(), &mut reused);
            plan_windowed_into(&next, &fresh_index, window, PlanEnv::default(), &mut fresh);
            assert_eq!(reused.ranges, fresh.ranges, "query ranges at {sy}");
            assert_eq!(reused.ops, fresh.ops);
            assert_eq!(reused.layers, fresh.layers);
            assert_eq!(reused.stats, fresh.stats);
        }
        assert_eq!(plan_paint_indexed(&next, &index, PlanEnv::default()), plan_paint_with(&next, PlanEnv::default()));
        prev = next;
    }
}

fn fill(x: f32, y: f32, w: f32, h: f32) -> DisplayItem {
    DisplayItem::FillRect { rect: Rect::new(x, y, w, h), color: Color::rgb(200, 200, 200), radii: BorderRadii::ZERO }
}

fn translate(y: f32) -> DisplayItem {
    DisplayItem::PushTransform([1., 0., 0., 1., 0., y])
}

/// The browser's zoom wrapper: the root scroll scaled, the body under `[z, 0, 0, z, 0, 0]`.
fn zoomed(list: &DisplayList, z: f32) -> DisplayList {
    use DisplayItem::*;
    let n = list.items.len();
    let mut items = Vec::with_capacity(n + 2);
    let body = match list.items[0] {
        PushScroll { id, offset } => {
            items.push(PushScroll { id, offset: Point::new(offset.x * z, offset.y * z) });
            &list.items[1..n - 1]
        }
        _ => &list.items[..],
    };
    let wrapped = items.len() == 1;
    items.push(PushTransform([z, 0., 0., z, 0., 0.]));
    items.extend(body.iter().cloned());
    items.push(PopTransform);
    if wrapped { items.push(PopScroll); }
    let scale = |s: Size| Size::new(s.width * z, s.height * z);
    DisplayList { viewport: scale(list.viewport), content_size: scale(list.content_size), background: list.background, items }
}

fn assert_same_plan(list: &DisplayList, index: &DisplayListSpatialIndex, what: &str) {
    let full = plan_paint_with(list, PlanEnv::default());
    let indexed = plan_paint_indexed(list, index, PlanEnv::default());
    assert_eq!(full.ops, indexed.ops, "ops mismatch {what}");
    assert_eq!(full.layers, indexed.layers, "layers mismatch {what}");
    assert_eq!(full.stats, indexed.stats, "stats mismatch {what}");
}

/// Items a windowed plan walks, against the whole list.
fn walked(list: &DisplayList, index: &DisplayListSpatialIndex) -> usize {
    let mut scratch = PaintPlanScratch::default();
    plan_windowed_into(list, index, viewport_of(list), PlanEnv::default(), &mut scratch);
    scratch.ranges.iter().map(|(a, b)| b - a + 1).sum()
}

#[test]
fn zoomed_display_list_splits_into_many_entries_and_matches_full_plan() {
    use DisplayItem::*;
    // 300 rows, effects in some, a fixed header and a sticky sidebar holding a blur.
    let page = |sy: f32, root_scroll: bool| {
        let mut items = Vec::new();
        if root_scroll { items.push(PushScroll { id: ScrollId(0), offset: Point::new(0., sy) }); }
        for i in 0..300 {
            let y = 40. + i as f32 * 120.;
            items.push(fill(20., y, 700., 100.));
            if i % 7 == 0 { items.extend([PushOpacity(0.5), fill(40., y + 10., 80., 20.), PopOpacity]); }
            if i == 50 { items.extend([PushFilter { bounds: Rect::new(40., y, 200., 80.), ops: vec![FilterOp::Blur(3.)] }, fill(40., y, 200., 80.), PopFilter]); }
        }
        items.extend([translate(sy), fill(0., 0., 800., 40.), PopTransform]);
        items.extend([translate((sy - 200.).clamp(0., 30_000.)), fill(740., 200., 60., 300.),
            PushFilter { bounds: Rect::new(740., 520., 60., 20.), ops: vec![FilterOp::Blur(2.)] }, fill(740., 520., 60., 20.), PopFilter, PopTransform]);
        if root_scroll { items.push(PopScroll); }
        DisplayList { viewport: Size::new(800., 600.), content_size: Size::new(800., 36_200.), background: Color::WHITE, items }
    };
    let z = 1.25;
    let mut prev = zoomed(&page(0., true), z);
    let mut index = DisplayListSpatialIndex::build(&prev);
    assert!(index.usable && index.root_scale == Some((1, prev.items.len() - 2, z)), "root scale peeled");
    assert!(index.entry_count() >= 200, "zoomed list split into {} entries", index.entry_count());
    assert_eq!(index.moving.len(), 2, "fixed and sticky translations under the scale stay movable");
    assert_same_plan(&prev, &index, "at scroll 0");
    for sy in [400.0f32, 2000., 0.] {
        let next = zoomed(&page(sy, true), z);
        assert!(can_reuse_for_scroll_update(&prev, &next, &index), "reuse at {sy}");
        assert!(index.can_fast_apply_scroll_update(&next.items));
        index.apply_scroll_update(Point::new(0., sy * z), &next.items);
        assert_same_plan(&next, &index, &format!("at scroll {sy}"));
        assert!(walked(&next, &index) * 4 < next.items.len(), "a viewport walks a fraction of the list at {sy}");
        prev = next;
    }
    // A zoomed list without a root scroll keeps its scale peeled too.
    let unscrolled = zoomed(&page(0., false), z);
    let index = DisplayListSpatialIndex::build(&unscrolled);
    assert!(index.root_scroll.is_none() && index.root_scale.is_some() && index.entry_count() >= 200);
    assert_same_plan(&unscrolled, &index, "without a root scroll");
}

#[test]
fn tall_push_clip_container_splits_entries_and_preserves_clip_stats() {
    use DisplayItem::*;
    let clip = |x, y, w, h| PushClip { rect: Rect::new(x, y, w, h), radii: BorderRadii::ZERO };
    let page = |sy: f32| {
        let mut items = vec![PushScroll { id: ScrollId(0), offset: Point::new(0., sy) }, clip(0., 0., 800., 47_000.)];
        items.extend((0..300).map(|i| fill(10., i as f32 * 150., 700., 120.)));
        // On screen at every scroll, while none of its children is: it still pushes its clip.
        items.push(clip(0., 0., 800., 47_000.));
        items.extend((0..40).map(|i| fill(900., i as f32 * 200., 50., 50.)));
        items.push(PopClip);
        // On screen only near the bottom.
        items.push(clip(0., 46_000., 800., 900.));
        items.extend((0..40).map(|i| fill(20., 45_900. + i as f32 * 25., 300., 20.)));
        items.push(PopClip);
        items.extend([translate((sy - 300.).clamp(0., 46_000.)), fill(720., 300., 60., 200.), PopTransform]);
        items.push(PopClip);
        items.extend([translate(sy), fill(0., 0., 800., 40.), PopTransform, PopScroll]);
        DisplayList { viewport: Size::new(800., 600.), content_size: Size::new(800., 47_000.), background: Color::WHITE, items }
    };
    let mut prev = page(0.);
    let mut index = DisplayListSpatialIndex::build(&prev);
    assert!(index.usable && index.scope_count() == 3, "container and both nested clips peeled: {}", index.scope_count());
    assert!(index.entry_count() >= 200, "container split into {} entries", index.entry_count());
    assert_same_plan(&prev, &index, "at scroll 0");
    let top = plan_paint_indexed(&prev, &index, PlanEnv::default()).stats;
    assert_eq!((top.clips_pushed, top.max_clip_depth), (2, 2), "the nested clip pushes with no child on screen");
    for sy in [400.0f32, 2000., 45_800., 46_400., 0.] {
        let next = page(sy);
        assert!(can_reuse_for_scroll_update(&prev, &next, &index), "reuse at {sy}");
        assert!(index.can_fast_apply_scroll_update(&next.items));
        index.apply_scroll_update(Point::new(0., sy), &next.items);
        assert_same_plan(&next, &index, &format!("at scroll {sy}"));
        assert!(walked(&next, &index) * 4 < next.items.len(), "a viewport walks a fraction of the list at {sy}");
        prev = next;
    }
    let bottom = plan_paint_indexed(&page(46_400.), &DisplayListSpatialIndex::build(&page(46_400.)), PlanEnv::default()).stats;
    assert_eq!(bottom.clips_pushed, 3, "the bottom clip pushes once on screen");
}
