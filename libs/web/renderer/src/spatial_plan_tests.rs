//! `spatial_plan` against the full planner: every indexed plan equals `plan_paint_with`.
use super::*;
use crate::paint_plan::plan_paint_with;
use crate::wt::{BorderRadii, Color, DisplayItem, DisplayList, FilterOp, Point, PushFilterData, Rect, ScrollId, Size};

#[test]
fn indexed_plan_keeps_edge_ink_after_a_transform_rounds_scroll() {
    let view = Rect::new(0., 0., 100., 100.);
    // Shrinking one axis eightfold rounds 4.5 scrolled pixels to one device
    // pixel. Ink starting at 806 then reaches the viewport at 99.75.
    for (viewport, rect) in [
        (Size::new(800., 100.), fill(806., 2., 20., 20.)),
        (Size::new(100., 800.), fill(2., 806., 20., 20.)),
    ] {
        let scroll = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(4.5, 4.5) };
        let list = DisplayList { viewport, content_size: Size::new(1000., 1000.),
            items: vec![scroll, rect, DisplayItem::PopScroll], ..Default::default() };
        let index = DisplayListSpatialIndex::build(&list);
        assert!(index.usable);
        let mut full = PaintPlanScratch::default();
        let mut indexed = PaintPlanScratch::default();
        let (sx, sy) = if viewport.width > viewport.height { (0.125, 1.) } else { (1., 0.125) };
        full.overrides.pinch = Some([sx, 0., 0., sy, 0., 0.]);
        indexed.overrides.pinch = full.overrides.pinch;
        plan_full_into(&list, view, PlanEnv::default(), &mut full, None);
        plan_windowed_into(&list, &index, view, PlanEnv::default(), &mut indexed);
        assert_eq!(full.stats.drawn, 1);
        assert_eq!(indexed.ops, full.ops);
        assert_eq!(indexed.stats, full.stats);
    }
}

#[test]
fn indexed_plan_keeps_filter_reach_when_one_axis_shrinks() {
    let view = Rect::new(0., 0., 100., 100.);
    // Three 8px blurs at 1/8 scale reach 3 * (3 + 1) = 12px. The
    // source starts 11px outside, beyond the indexed 3 * 26 / 8px.
    for (viewport, bounds) in [
        (Size::new(800., 100.), Rect::new(888., 20., 32., 40.)),
        (Size::new(100., 800.), Rect::new(20., 888., 40., 32.)),
    ] {
        let blur = |n| DisplayItem::from(PushFilterData { bounds, ops: vec![FilterOp::Blur(8.); n] });
        let list = DisplayList { viewport, content_size: Size::new(1000., 1000.),
            items: vec![blur(1), blur(2), fill(bounds.x, bounds.y, bounds.width, bounds.height),
                DisplayItem::PopFilter, DisplayItem::PopFilter], ..Default::default() };
        let index = DisplayListSpatialIndex::build(&list);
        assert!(index.usable);
        let mut full = PaintPlanScratch::default();
        let mut indexed = PaintPlanScratch::default();
        let (sx, sy) = if viewport.width > viewport.height { (0.125, 1.) } else { (1., 0.125) };
        full.overrides.pinch = Some([sx, 0., 0., sy, 0., 0.]);
        indexed.overrides.pinch = full.overrides.pinch;
        let env = PlanEnv { dpi: 2., ..Default::default() };
        plan_full_into(&list, view, env, &mut full, None);
        plan_windowed_into(&list, &index, view, env, &mut indexed);
        assert_eq!(full.stats.drawn, 1);
        assert_eq!(indexed.ops, full.ops);
        assert_eq!(indexed.layers, full.layers);
        assert_eq!(indexed.stats, full.stats);
    }
}

#[test]
fn transformed_rounded_clips_keep_their_local_shape_and_hit_region() {
    use crate::compositor::LayerValue;
    use crate::paint_plan::{LayerKind, MaskShape};
    use DisplayItem::*;
    let rect = Rect::new(0., 0., 80., 80.);
    let radii = BorderRadii::all(40.);
    let view = Rect::new(0., 0., 100., 100.);
    let viewport = Size::new(800., 100.);
    let fit = Affine { a: 0.125, ..Affine::IDENTITY };
    let plan = |list: &DisplayList, scale: Affine, change, env| {
        let index = DisplayListSpatialIndex::build(list);
        assert!(index.usable);
        let mut full = PaintPlanScratch::default();
        let mut indexed = PaintPlanScratch::default();
        full.overrides.pinch = Some(scale.to_array());
        if let Some(value) = change { full.overrides.values.insert(0, value); }
        indexed.overrides = full.overrides.clone();
        plan_full_into(list, view, env, &mut full, None);
        plan_windowed_into(list, &index, view, env, &mut indexed);
        assert_eq!(indexed.ops, full.ops);
        assert_eq!(indexed.layers, full.layers);
        assert_eq!(indexed.stats, full.stats);
        indexed
    };
    let mut list = DisplayList { viewport, items: vec![
        PushClip { rect, radii }, fill(0., 0., 80., 80.), PopClip,
    ], ..Default::default() };
    let env = PlanEnv::default();
    assert_eq!(plan(&list, Affine::IDENTITY, None, env).stats.layers, 0);
    let folded = plan(&list, fit, None, PlanEnv { texel_budget: 0, ..env });
    assert_eq!((folded.stats.layers, folded.stats.approximated_clips), (0, 1));
    assert!(folded.ops.iter().any(|op| matches!(op, crate::PlanOp::Draw(draw) if draw.rounded_clip.is_some())));
    for animated in [false, true] {
        let change = animated.then_some(LayerValue::ClipPath(rect, radii));
        if animated { list.items[0] = PushClip { rect: view, radii: BorderRadii::ZERO }; }
        let p = plan(&list, fit, change, env);
        assert_eq!((p.stats.layers, p.stats.layer_passes, p.stats.approximated_clips), (1, 1, 0));
        assert_eq!(p.layers[0].kind, LayerKind::TurnedClip);
        let shape = p.layers[0].shape.as_ref().unwrap();
        assert_eq!(shape.resolved.is_some(), animated);
        let MaskShape::Box(clip) = shape.borrowed(&list).shape else { panic!() };
        assert_eq!((clip.rect, clip.radii, shape.transform), (rect, radii, fit));
        for (point, inside) in [(Point::new(0.5, 5.5), false), (Point::new(5., 40.), true)] {
            let local = fit.invert().unwrap().map_point(point);
            assert_eq!(makepad_web_paint::rounded_rect_sdf(local, clip.rect, clip.radii) <= 0., inside);
            assert_eq!(crate::surface_hit::hit_path(&list, &[0], local, |i| p.overrides.get(i)).is_some(), inside);
        }
    }
    assert_eq!(plan(&list, fit, None, env).stats.layers, 0, "square corners use a scissor");
    // A tall clipped list has its own scope outside the indexed entries.
    list.items[0] = PushClip { rect, radii };
    list.items.pop();
    let away = Rect::new(0., 400., 20., 20.);
    list.items.extend([DisplayItem::push_filter(away, vec![FilterOp::Blur(2.)]), fill(0., 400., 20., 20.), PopFilter,
        PushClip { rect: away, radii }, fill(0., 400., 20., 20.), PopClip]);
    list.items.extend((0..scopes::CLIP_SPLIT_MIN_SPAN).map(|_| fill(0., 400., 20., 20.)));
    list.items.push(PopClip);
    assert_eq!(DisplayListSpatialIndex::build(&list).scope_count(), 1);
    assert_eq!(plan(&list, fit, None, env).stats.layers, 1);
    list.items[1] = fill(32., 32., 16., 16.);
    assert_eq!(plan(&list, fit, None, env).stats.layers, 0, "ink clear of the corners needs no target");
    // A translated descendant of a nonuniform CSS transform also needs
    // its ancestor's scale after the spatial index separates moving ink.
    list.items = vec![PushScroll { id: ScrollId(0), offset: Point::ZERO },
        PushTransform(fit.to_array()), translate(3.), PushClip { rect, radii }, fill(0., 0., 80., 80.),
        PopClip, PopTransform, PopTransform, PopScroll];
    assert_eq!(plan(&list, Affine::IDENTITY, None, env).stats.layers, 1);
}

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
            items.push(DisplayItem::from(PushFilterData {
                bounds: Rect::new(40.0, y, 200.0, 80.0),
                ops: vec![FilterOp::Blur(4.0)],
            }));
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
        ..Default::default()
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
    DisplayList { viewport: scale(list.viewport), content_size: scale(list.content_size), background: list.background, items,
        fonts: list.fonts.clone(), text_arena: list.text_arena.clone(), ..Default::default() }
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
fn projected_scene_is_one_entry_inside_a_tall_clip() {
    use DisplayItem::*;
    let mut items = vec![PushScroll { id: ScrollId(0), offset: Point::ZERO },
        PushClip { rect: Rect::new(0., 0., 100., 5120.), radii: BorderRadii::ZERO }];
    for row in 0..256 {
        let y = row as f32 * 20.;
        let quad = fill(0., y, 80., 20.);
        if row == 100 {
            let m = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., -0.002, 0., -y, 100., 0.8];
            items.extend([PushScene3D, DisplayItem::begin_plane_3d(m, Rect::new(0., y, 80., 20.), false),
                quad, EndPlane3D, PopScene3D]);
        } else {
            items.push(quad);
        }
    }
    items.extend([PopClip, PopScroll]);
    let mut list = DisplayList { viewport: Size::new(100., 60.), items, ..Default::default() };
    let mut index = DisplayListSpatialIndex::build(&list);
    assert_eq!((index.scope_count(), index.entry_count()), (1, 256));
    for y in [0., 2000.] {
        let offset = Point::new(0., y);
        list.items[0] = PushScroll { id: ScrollId(0), offset };
        assert!(index.can_fast_apply_scroll_update(&list.items));
        index.apply_scroll_update(offset, &list.items);
        assert_eq!(walked(&list, &index), 13, "four wrappers, four flat rows, five scene items");
        let indexed = plan_paint_indexed(&list, &index, PlanEnv::default());
        assert_eq!(indexed, plan_paint_with(&list, PlanEnv::default()));
        assert_eq!(indexed.planes.len(), 1);
    }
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
            if i == 50 { items.extend([DisplayItem::from(PushFilterData { bounds: Rect::new(40., y, 200., 80.), ops: vec![FilterOp::Blur(3.)] }), fill(40., y, 200., 80.), PopFilter]); }
        }
        items.extend([translate(sy), fill(0., 0., 800., 40.), PopTransform]);
        items.extend([translate((sy - 200.).clamp(0., 30_000.)), fill(740., 200., 60., 300.),
            DisplayItem::from(PushFilterData { bounds: Rect::new(740., 520., 60., 20.), ops: vec![FilterOp::Blur(2.)] }), fill(740., 520., 60., 20.), PopFilter, PopTransform]);
        if root_scroll { items.push(PopScroll); }
        DisplayList { viewport: Size::new(800., 600.), content_size: Size::new(800., 36_200.), background: Color::WHITE, items, ..Default::default() }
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
        DisplayList { viewport: Size::new(800., 600.), content_size: Size::new(800., 47_000.), background: Color::WHITE, items, ..Default::default() }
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

#[test]
fn items_with_state_of_their_own_keep_it_in_a_window() {
    use DisplayItem::*;
    let image = |y| DrawImage { rect: Rect::new(10., y, 40., 40.), image: wt::ImageHandle(1) };
    let mut items = vec![PushScroll { id: ScrollId(0), offset: Point::ZERO }];
    for i in 0..120 {
        let y = i as f32 * 60.;
        let bbox = Rect::new(60., y, 40., 40.);
        items.extend([SetImageRendering { pixelated: true }, image(y), SetImageRendering { pixelated: false }, image(y)]);
        items.push(match i % 3 {
            0 => wt::SvgClipPathData { bbox, svg: wt::SvgHandle::DOC_DEFS, clip_id: "c".into() }.into(),
            1 => wt::SvgMaskData { bounds: bbox, bbox, svg: wt::SvgHandle::DOC_DEFS, mask_id: "m".into(), luminance: None }.into(),
            _ => wt::SvgFilterData { bounds: bbox, bbox, svg: wt::SvgHandle::DOC_DEFS, filter: "url(#f)".into(), current_color: Color::BLACK }.into(),
        });
        items.extend([fill(60., y, 40., 40.), [PopClip, PopMask, PopFilter][i % 3].clone()]);
        // A turned clip, which takes a layer.
        items.extend([PushTransform([0.8, 0.6, -0.6, 0.8, 120., y]), PushClip { rect: Rect::new(0., 0., 30., 20.), radii: BorderRadii::all(3.) },
            fill(-5., -5., 40., 40.), PopClip, PopTransform]);
    }
    items.push(PopScroll);
    let mut list = DisplayList { viewport: Size::new(200., 150.), items, ..Default::default() };
    let index = DisplayListSpatialIndex::build(&list);
    assert!(index.usable && index.entry_count() >= 360, "{} entries", index.entry_count());
    for sy in [0., 1234.5, 7050.] {
        list.items[0] = PushScroll { id: ScrollId(0), offset: Point::new(0., sy) };
        assert_same_plan(&list, &index, &format!("at scroll {sy}"));
        // An index that was told of the scroll looks at no transform out of the window.
        let current = DisplayListSpatialIndex::build(&list);
        assert_same_plan(&list, &current, &format!("at scroll {sy}, indexed there"));
        assert!(walked(&list, &current) * 10 < list.items.len(), "a window walks a tenth of the list");
    }
    // A hint left open across a scope has no entry of its own: such a list is planned whole.
    for items in [vec![SetImageRendering { pixelated: true }, image(0.)],
        vec![SetImageRendering { pixelated: true }, PushOpacity(0.5), SetImageRendering { pixelated: false }, image(0.), PopOpacity]] {
        let list = DisplayList { viewport: Size::new(200., 150.), items, ..Default::default() };
        let index = DisplayListSpatialIndex::build(&list);
        assert!(!index.usable);
        assert_same_plan(&list, &index, "with an open hint");
    }
}

#[test]
fn compositor_moves_ink_into_view_without_rebuilding_the_list_or_bvh() {
    use crate::{CompositorFrame, CompositorState, LayerProperty, LayerSlot, LayoutNodeId};
    use std::sync::Arc;
    use DisplayItem::*;
    let mut list = DisplayList::new(Size::new(100., 100.), Size::new(100., 20000.), Color::WHITE);
    list.items.push(PushScroll { id: ScrollId(0), offset: Point::ZERO });
    list.items.extend((0..400).map(|k| fill(0., 500. + k as f32 * 40., 20., 20.)));
    let item = list.items.len();
    list.items.extend([PushTransform([1., 0., 0., 1., 0., 500.]), PushOpacity(1.), fill(0., 10., 20., 20.),
        PopOpacity, PopTransform, PopScroll]);
    let list = Arc::new(list);
    let index = DisplayListSpatialIndex::build(&list);
    let bvh = index.bvh.as_ref().unwrap().nodes.as_ptr();
    let node = LayoutNodeId(18);
    let mut c = CompositorState::default();
    c.on_frame_committed(CompositorFrame { display_list: list.clone(), ..Default::default() });
    assert!(c.install_layers(0, &[LayerSlot { node, item, property: LayerProperty::Transform },
        LayerSlot { node, item: item + 1, property: LayerProperty::Opacity }]));
    let mut scratch = PaintPlanScratch::default();
    for y in [20., 40., 700., 10.] {
        assert!(c.set_layer_transform(node, [1., 0., 0., 1., 0., y]));
        assert!(c.set_layer_opacity(node, 0.3));
        std::mem::swap(&mut scratch.overrides, &mut c.layers.overrides);
        plan_windowed_into(&list, &index, viewport_of(&list), PlanEnv::default(), &mut scratch);
        std::mem::swap(&mut scratch.overrides, &mut c.layers.overrides);
        if y < 100. {
            let [crate::PlanOp::Draw(draw)] = scratch.ops.as_slice() else { panic!("{:?}", scratch.ops) };
            assert_eq!((draw.transform.ty, draw.opacity), (y, 0.3));
        } else { assert!(scratch.ops.is_empty()); }
        assert_eq!(bvh, index.bvh.as_ref().unwrap().nodes.as_ptr());
        assert!(Arc::ptr_eq(&list, &c.committed.as_ref().unwrap().display_list));
        assert_eq!(scratch.hits.len(), 1);
    }
}
