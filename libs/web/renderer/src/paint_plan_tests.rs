use super::*;
use crate::painter::ItemColors;
use makepad_widgets::vec4;
use wt::DisplayItem::*;

const V: wt::Rect = wt::Rect::new(0., 0., 100., 100.);
fn page(items: Vec<wt::DisplayItem>) -> wt::DisplayList {
    wt::DisplayList { viewport: wt::Size::new(V.width, V.height), items, ..Default::default() }
}
fn fill(rect: wt::Rect) -> wt::DisplayItem {
    FillRect { rect, color: wt::Color::WHITE, radii: wt::BorderRadii::ZERO }
}
fn filter(ops: Vec<wt::FilterOp>) -> wt::DisplayItem {
    PushFilter { bounds: wt::Rect::new(900., 800., 1., 1.), ops }
}
fn draws<'a>(plan: &'a PaintPlan) -> Vec<&'a PlannedItem<'a>> {
    plan.ops.iter().filter_map(|op| match op { PaintOp::Draw(draw) => Some(draw), _ => None }).collect()
}
#[test]
fn mask_layer_plans_two_segments() {
    let bounds = wt::Rect::new(1., 2., 8., 7.);
    let content = fill(V);
    let source = fill(bounds);
    let marker = MaskSource { luminance: true };
    let backdrop = BackdropFilter { rect: V, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::Blur(1.)] };
    let list = page(vec![PushMask { bounds }, content.clone(), marker.clone(), source.clone(), backdrop.clone(),
        MaskSource { luminance: false }, PopMask]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.layers, p.stats.layer_passes, p.stats.layer_texels), (1, 2, 2 * 9 * 8));
    assert_eq!((p.layers[0].kind, p.layers[0].extent, p.layers[0].luminance), (LayerKind::Mask, bounds, true));
    assert!(matches!(&p.ops[..], [PaintOp::BeginLayer(0), PaintOp::Draw(a), PaintOp::MaskSource(0),
        PaintOp::Draw(b), PaintOp::EndLayer(0)] if a.item == &content && b.item == &source));
    // Folded, the content is unmasked, but still cut at the mask's bounds.
    let cut = |ops: &[PaintOp]| matches!(ops, [PaintOp::PushClip(clip), PaintOp::Draw(a), PaintOp::PopClip]
        if *clip == bounds && a.item == &content);
    let folded = plan_paint_with(&list, PlanEnv { texel_budget: 0, ..Default::default() });
    assert_eq!((folded.stats.layers, folded.stats.layer_fallbacks, folded.stats.items), (0, 1, 1));
    assert!(cut(&folded.ops));

    let no_source = page(vec![PushMask { bounds }, PushOpacity(1.), marker.clone(), PopOpacity, content.clone(), PopMask]);
    let p = plan_paint(&no_source);
    assert!(p.layers.is_empty() && cut(&p.ops), "a mask without a source cuts its group at its bounds, as in software");
    assert_eq!(p.stats.layer_fallbacks, 0);
    let no_source = page(vec![PushMask { bounds }, content.clone(), backdrop.clone(), PopMask]);
    let p = plan_paint(&no_source);
    assert_eq!((p.layers.len(), p.layers[0].kind, p.layers[0].backdrops.len()), (1, LayerKind::Root, 1));

    let nested = page(vec![PushMask { bounds }, content.clone(), backdrop, marker.clone(),
        PushMask { bounds }, source.clone(), marker, source, PopMask, PopMask]);
    let p = plan_paint(&nested);
    assert_eq!((p.stats.layers, p.layers[0].backdrops.len(), p.layers[1].parent), (2, 1, Some(0)));
    let folded = plan_paint_with(&nested, PlanEnv { pass_budget: 1, ..Default::default() });
    assert_eq!((folded.stats.layers, folded.stats.items, folded.stats.layer_fallbacks), (0, 1, 1));
    assert!(cut(&folded.ops));
}
#[test]
fn a_mask_with_no_pixels_hides_its_group() {
    // The mask's box is above the viewport; its content overflows into view. Software draws
    // nothing (CSS Masking 1 §6: nothing shows where the mask has no coverage), and so does
    // the plan: no layer, no draw, and no fallback to count or log.
    let above = wt::Rect::new(0., -50., 100., 40.);
    let (content, marker) = (fill(V), MaskSource { luminance: false });
    let backdrop = BackdropFilter { rect: V, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::Blur(1.)] };
    for (bounds, items) in [
        (above, vec![content.clone(), marker.clone(), fill(above)]),
        (wt::Rect::ZERO, vec![content.clone(), marker.clone(), fill(V)]),
        (above, vec![content.clone()]),
        (above, vec![PushOpacity(0.5), content.clone(), content.clone(), PopOpacity, backdrop, marker.clone(),
            PushMask { bounds: V }, fill(V), marker, fill(V), PopMask]),
    ] {
        let drawing = items.iter().filter(|item| item_bounds(item).is_some()).count();
        let mut all = vec![PushMask { bounds }];
        all.extend(items);
        all.push(PopMask);
        let list = page(all);
        for env in [PlanEnv::default(), PlanEnv { texel_budget: 0, ..Default::default() }] {
            let p = plan_paint_with(&list, env);
            assert!(p.ops.is_empty() && p.layers.is_empty(), "{bounds:?}: {:?}", p.ops);
            assert_eq!((p.stats.layer_fallbacks, p.stats.unsupported_effects, p.stats.drawn), (0, 0, 0));
            assert!(p.stats.items <= drawing && p.stats.culled == p.stats.items, "{:?}", p.stats);
        }
    }
    // On screen again, the same group takes its layer.
    let list = page(vec![PushMask { bounds: V }, content, MaskSource { luminance: false }, fill(V), PopMask]);
    assert_eq!(plan_paint(&list).stats.layers, 1);
}
#[test]
fn a_grid_of_blended_thumbnails_stays_layered() {
    // Twenty 100×100 `mix-blend-mode: multiply` siblings on a 1000×1000 page. A split costs the
    // group's size, so they take about 1.4 viewports of the 16 the budget has, at any scale.
    let mut items = vec![fill(wt::Rect::new(0., 0., 1000., 1000.))];
    for i in 0..20 {
        let thumb = wt::Rect::new((i % 5) as f32 * 200., (i / 5) as f32 * 200., 100., 100.);
        items.extend([PushGroup { blend: wt::BlendMode::Multiply, isolate: false }, fill(thumb), PopGroup]);
    }
    let mut list = page(items);
    list.viewport = wt::Size::new(1000., 1000.);
    for (dpi, root, thumb) in [(1., 1001 * 1001, 101 * 101), (2., 2001 * 2001, 201 * 201)] {
        let p = plan_paint_with(&list, PlanEnv { dpi, ..Default::default() });
        assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.layers[0].backdrops.len()), (21, 0, 20), "dpi {dpi}");
        assert!(p.layers.iter().all(|l| l.layered));
        assert_eq!((p.stats.layer_passes, p.stats.layer_texels), (1 + 20 * 3, root + 20 * 2 * thumb),
            "a copy and a layer of its own size per thumbnail, and two passes for its split");
        assert!(p.stats.layer_texels * 10 < p.stats.layer_texels + p.stats.texels_left, "under a tenth of the budget");
    }
}
#[test]
fn blend_splits_the_owner_segment() {
    let r = wt::Rect::new(4., 7., 8., 9.);
    let blend = wt::BlendMode::Multiply;
    let group = PushGroup { blend, isolate: false };
    let isolate = PushGroup { blend: wt::BlendMode::Normal, isolate: true };
    let list = page(vec![fill(V), PushClip { rect: r, radii: wt::BorderRadii::ZERO },
        group.clone(), fill(r), PopGroup, PopClip]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.layers, p.stats.layer_passes, p.stats.layer_texels), (2, 4, 101 * 101 + 2 * 9 * 10),
        "the root, then the group and the copy of the root under it; the split is two passes");
    assert_eq!((p.layers[0].kind, p.layers[1].kind, p.layers[1].extent), (LayerKind::Root, LayerKind::Blend(blend), r));
    assert_eq!(p.layers[0].backdrops[0].open_clips, [r]);
    assert!(matches!(&p.ops[..], [PaintOp::BeginLayer(0), PaintOp::Draw(_), PaintOp::PushClip(_),
        PaintOp::Backdrop { layer: 0, index: 0 }, PaintOp::BeginLayer(1), PaintOp::Draw(_),
        PaintOp::EndLayer(1), PaintOp::PopClip, PaintOp::EndLayer(0)]));
    for budget in [0, p.stats.layer_texels - 1] {
        let folded = plan_paint_with(&list, PlanEnv { texel_budget: budget, ..Default::default() });
        assert_eq!((folded.stats.layers, folded.stats.layer_passes, folded.stats.layer_fallbacks), (0, 0, 1));
        assert!(matches!(&folded.ops[..], [PaintOp::Draw(_), PaintOp::PushClip(_), PaintOp::Draw(_), PaintOp::PopClip]));
    }

    let plain = page(vec![isolate.clone(), fill(r), PopGroup]);
    assert!(plan_paint(&plain).layers.is_empty());
    let isolated = page(vec![isolate.clone(), fill(r), group.clone(), fill(r), PopGroup, PopGroup]);
    let p = plan_paint(&isolated);
    assert_eq!((p.layers[0].kind, p.layers[0].backdrops.len(), p.layers[1].parent), (LayerKind::Isolate, 1, Some(0)));
    let nested = page(vec![isolate, PushOpacity(0.5), group.clone(), fill(r), PopGroup, PopOpacity, PopGroup]);
    let p = plan_paint(&nested);
    assert_eq!((p.layers.len(), p.layers[0].kind, p.layers[0].backdrops.len()), (2, LayerKind::Opacity, 1));
    let list = page(vec![group.clone(), fill(r), PopGroup, group, fill(r), PopGroup]);
    let p = plan_paint_with(&list, PlanEnv { pass_budget: 5, ..Default::default() });
    assert_eq!((p.stats.layers, p.stats.layer_passes, p.stats.layer_fallbacks, p.layers[0].backdrops.len()), (2, 4, 1, 1),
        "the second group folds without splitting when only its own target fits");
    let mut list = list;
    list.items.extend([PushOpacity(0.5), fill(r), fill(r), PopOpacity]);
    let p = plan_paint_with(&list, PlanEnv { texel_budget: 9 * 10, ..Default::default() });
    assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.stats.layer_passes), (1, 2, 1),
        "folding the root blends leaves the small opacity layer funded");
}
#[test]
fn single_draw_scopes_fold_and_overlaps_layer() {
    let m = [0.25; 20];
    let f = filter(vec![wt::FilterOp::ColorMatrix(m)]);
    let ink = fill(wt::Rect::new(1., 2., 8., 7.));
    let list = page(vec![PushOpacity(0.5), f.clone(), ink.clone(), PopFilter, PopOpacity,
        PushOpacity(0.5), ink.clone(), ink.clone(), PopOpacity,
        f, ink.clone(), ink.clone(), PopFilter,
        PushOpacity(0.25), filter(vec![wt::FilterOp::Blur(1.)]), ink, PopFilter, PopOpacity]);
    let plan = plan_paint(&list);
    let draws = draws(&plan);
    assert_eq!((plan.stats.layers, plan.stats.drawn, plan.stats.flattened_opacity), (3, 6, 1));
    assert_eq!((draws[0].opacity, draws[0].matrix.as_deref()), (0.5, Some(&ColorMatrix(m))));
    assert!(draws[1..].iter().all(|d| d.opacity == 1. && d.matrix.is_none()));
    assert_eq!((plan.layers[0].kind, plan.layers[0].opacity), (LayerKind::Opacity, 0.5));
    assert!(matches!(&plan.layers[1].stages[..], [FxStage::Matrix(v)] if v.0 == m));
    assert_eq!((plan.layers[2].kind, plan.layers[2].opacity), (LayerKind::Filter, 0.25));
    let outer = [0.5; 20];
    let list = page(vec![filter(vec![wt::FilterOp::ColorMatrix(outer)]),
        filter(vec![wt::FilterOp::Blur(1.), wt::FilterOp::ColorMatrix(m)]), fill(V), PopFilter, PopFilter]);
    let p = plan_paint(&list);
    assert!(matches!(&p.layers[0].stages[..], [FxStage::Blur { .. }, FxStage::Matrix(a), FxStage::Matrix(b)]
        if a.0 == m && b.0 == outer));
    assert_eq!(p.stats.layer_passes, 4, "the inherited matrix needs a separate clamped copy");
}
#[test]
fn filter_extent_follows_ink_and_reach() {
    let rect = |x| wt::Rect::new(x, 20., 4., 8.);
    for (x, expected) in [(12., wt::Rect::new(5., 13., 18., 22.)), (98., wt::Rect::new(91., 13., 16., 22.)),
        (-9., wt::Rect::new(-7., 13., 9., 22.))] {
        let list = page(vec![filter(vec![wt::FilterOp::Blur(f32::NAN), wt::FilterOp::ColorMatrix([f32::NAN; 20]),
            wt::FilterOp::Blur(2.)]), fill(rect(x)), fill(rect(108.)), PopFilter]);
        let p = plan_paint(&list);
        assert_eq!(p.layers[0].extent, expected, "ink at {x}");
        assert_eq!(p.layers[0].stages, [FxStage::Blur { sigma: wt::Size::new(2., 2.) }]);
        assert_eq!((p.stats.drawn, p.stats.culled), (1, 1));
    }
    let list = page(vec![filter(vec![wt::FilterOp::Blur(-1.)]), fill(rect(12.)), PopFilter]);
    assert_eq!(plan_paint(&list).layers[0].stages, [FxStage::Blur { sigma: wt::Size::ZERO }]);
    let list = page(vec![PushTransform([0., 2., -3., 0., 90., 0.]),
        filter(vec![wt::FilterOp::DropShadow { offset: wt::Point::new(1., -2.), blur: 2., color: wt::Color::BLACK }]),
        fill(rect(12.)), PopFilter, PopTransform]);
    assert_eq!(plan_paint(&list).layers[0].stages, [FxStage::DropShadow { offset: wt::Point::new(6., 2.),
        sigma: wt::Size::new(6., 4.), color: wt::Color::BLACK }]);
}
#[test]
fn backdrop_splits_segments_and_replays_clips() {
    let target = wt::Rect::new(8., 17., 10., 9.);
    let clip = wt::Rect::new(10., 20., 20., 20.);
    let inner = wt::Rect::new(10., 20., 14., 13.);
    let radii = wt::BorderRadii::all(2.);
    let blur = BackdropFilter { rect: target, radii, ops: vec![wt::FilterOp::Blur(1.)] };
    let tint = BackdropFilter { rect: clip, radii, ops: vec![wt::FilterOp::ColorMatrix([0.; 20])] };
    let list = page(vec![fill(V), PushClip { rect: clip, radii }, PushClip { rect: inner, radii: wt::BorderRadii::ZERO },
        PushOpacity(1.), filter(vec![]), PushTransform([1., 0., 0., 1., 2., 3.]), blur.clone(),
        PopTransform, PopFilter, PopOpacity, PopClip, PopClip, tint.clone(),
        BackdropFilter { rect: wt::Rect::ZERO, radii, ops: vec![wt::FilterOp::Blur(1.)] }]);
    let p = plan_paint(&list);
    assert_eq!((p.ops.first(), p.ops.last()), (Some(&PaintOp::BeginLayer(0)), Some(&PaintOp::EndLayer(0))));
    let marks: Vec<_> = p.ops.iter().filter_map(|op| match op {
        PaintOp::Backdrop { layer, index } => Some((*layer, *index)), _ => None }).collect();
    assert_eq!(marks, [(0, 0), (0, 1)]);
    let root = &p.layers[0];
    assert_eq!((root.kind, root.extent, root.parent), (LayerKind::Root, V, None));
    let b = &root.backdrops[0];
    assert_eq!((b.rect, b.radii, b.transform), (target, radii, Affine::translation(2., 3.)));
    assert_eq!((b.extent, b.rounded_clip), (wt::Rect::new(10., 20., 10., 9.), Some(RoundedClip { rect: clip, radii })));
    assert_eq!(b.open_clips, [clip, inner]);
    assert!(root.backdrops[1].open_clips.is_empty() && root.backdrops[1].rounded_clip.is_none());
    assert_eq!((p.stats.layers, p.stats.layer_passes, p.stats.layer_texels), (1, 5, 3 * 101 * 101 + 2 * 19 * 18));
    for (push, pop, kind) in [(PushOpacity(0.5), PopOpacity, LayerKind::Opacity),
                              (filter(vec![wt::FilterOp::ColorMatrix([0.; 20])]), PopFilter, LayerKind::Filter)] {
        let list = page(vec![PushClip { rect: clip, radii }, push, fill(inner), tint.clone(), pop, PopClip]);
        let p = plan_paint(&list);
        assert_eq!((p.stats.layers, p.layers[0].kind), (1, kind));
        let b = &p.layers[0].backdrops[0];
        assert_eq!(b.extent, inner);
        assert!(b.open_clips.is_empty());
        assert_eq!(b.rounded_clip.is_some(), kind == LayerKind::Opacity);
    }
    let mut bare = page(vec![blur]);
    bare.viewport = wt::Size::ZERO;
    let p = plan_paint(&bare);
    assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.stats.unsupported_effects), (0, 1, 1));
}
#[test]
fn budget_degrades_to_fold_and_counts() {
    let r = wt::Rect::new(4., 4., 8., 8.);
    let radii = wt::BorderRadii::all(2.);
    let list = page(vec![PushClip { rect: V, radii }, PushOpacity(0.5),
        PushClipShape(wt::ClipShape::Ellipse { center: wt::Point::new(8., 8.), radii: wt::Size::new(4., 4.) }),
        filter(vec![wt::FilterOp::Blur(1.)]), fill(r), PopFilter, PopClip, fill(r), PopOpacity, PopClip]);
    let p = plan_paint(&list);
    assert_eq!(p.layers.iter().map(|l| l.parent).collect::<Vec<_>>(), [None, Some(0), Some(1)]);
    assert_eq!(p.layers[1].extent, r, "the shape cuts off its blurred child's expanded ink");
    assert_eq!(p.layers[1].outer_clip, Some(RoundedClip { rect: V, radii }));
    assert!(p.layers[1].shape.is_some() && p.layers[0].outer_clip.is_none());
    for (texel_budget, pass_budget) in [(80, 256), (1_000_000, 0)] {
        let p = plan_paint_with(&list, PlanEnv { dpi: 1., texel_budget, pass_budget });
        assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.stats.unsupported_effects), (0, 1, 1));
        assert_eq!((p.stats.drawn, p.stats.culled, p.stats.flattened_opacity), (2, 0, 2));
        assert!(p.layers.iter().all(|l| !l.layered));
        assert!(matches!(&p.ops[..], [PaintOp::PushClip(_), PaintOp::PushClip(_), PaintOp::Draw(_), PaintOp::PopClip,
            PaintOp::Draw(_), PaintOp::PopClip]));
    }
    let p = plan_paint_with(&list, PlanEnv { dpi: 1., texel_budget: 81, pass_budget: 1 });
    assert!(p.layers[0].layered && !p.layers[1].layered && !p.layers[2].layered);
    assert_eq!((p.stats.layer_fallbacks, p.stats.layer_passes, p.stats.layer_texels), (1, 1, 81));
    let list = page(vec![filter(vec![wt::FilterOp::Blur(f32::MAX)]), fill(r), PopFilter]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.drawn, p.stats.layer_fallbacks), (1, 1));
    let list = page(vec![BackdropFilter { rect: r, radii, ops: vec![wt::FilterOp::Blur(2f32.powi(36))] }]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.layers, p.stats.layer_fallbacks), (0, 1));
    let list = page(vec![BackdropFilter { rect: V, radii, ops: vec![wt::FilterOp::Blur(20.)] }]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.layer_passes, p.stats.layer_texels), (5, 2 * 101 * 101 + 3 * 51 * 51));
}
#[test]
fn coarse_backdrop_folds_and_reach_is_bounded_in_device_pixels() {
    let rect = wt::Rect::new(0., 0., 10., 10.);
    let list = page(vec![PushOpacity(0.5), fill(rect),
        BackdropFilter { rect, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::Blur(30000.)] },
        fill(rect), PopOpacity]);
    let p = plan_paint(&list);
    assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.stats.flattened_opacity), (0, 1, 2));
    assert_eq!((p.stats.layer_texels, p.stats.texels_left, p.stats.passes_left), (0, 160000, 256));
    let stages = [FxStage::Blur { sigma: wt::Size::new(1e6, 1e6) }];
    assert_eq!(reach(&stages, 2.0), wt::Size::new(1024., 1024.));

    for (width, layers) in [(8189., 1), (8190., 0)] {
        let rect = wt::Rect::new(0., 0., width, 1.);
        let mut list = page(vec![PushOpacity(0.5), fill(rect), fill(rect), PopOpacity]);
        list.viewport = wt::Size::ZERO;
        let stats = plan_paint(&list).stats;
        assert_eq!(stats.layers, layers, "snapped side limit at width {width}");
        assert_eq!(stats.texels_left, u64::MAX, "automatic budget without a viewport");
    }
}
#[test]
fn nested_filter_order_restoration_and_fallbacks() {
    let rect = wt::Rect::new(0., 0., 12., 12.);
    let radii = wt::BorderRadii::all(6.);
    let mut half = [0.; 20];
    for i in [0, 6, 12, 18] { half[i] = 1.; }
    half[0] = 0.5;
    let mut bias = half;
    bias[0] = 1.;
    bias[4] = 0.25;
    let matrix = wt::FilterOp::ColorMatrix;
    let list = page(vec![PushClip { rect, radii }, filter(vec![matrix(half)]),
        filter(vec![matrix(bias), wt::FilterOp::Blur(1.), matrix(half),
            wt::FilterOp::DropShadow { offset: wt::Point::ZERO, blur: 1., color: wt::Color::BLACK }]),
        fill(rect), PopFilter, fill(rect), PopFilter, fill(rect), PopClip,
        PushClipShape(wt::ClipShape::Ellipse { center: wt::Point::ZERO, radii: wt::Size::new(4., 5.) }), PopClip,
        PushClipShape(wt::ClipShape::Polygon { points: vec![wt::Point::ZERO], even_odd: false }), PopClip,
        BackdropFilter { rect, radii, ops: vec![matrix(half)] }]);
    let plan = plan_paint(&list);
    let outer = plan.layers.iter().find(|l| l.kind == LayerKind::Filter).unwrap();
    assert_eq!(outer.outer_clip, Some(RoundedClip { rect, radii }));
    assert!(matches!(&outer.stages[..], [FxStage::Matrix(m)] if m.0 == half));
    let inner = plan.layers.iter().find(|l| l.stages.len() == 4).unwrap();
    assert!(matches!(&inner.stages[..], [FxStage::Matrix(b), FxStage::Blur { .. }, FxStage::Matrix(h),
        FxStage::DropShadow { .. }] if b.0 == bias && h.0 == half));
    let exact = draws(&plan);
    assert!(exact.iter().all(|d| d.matrix.is_none()));
    assert!(exact[0].rounded_clip.is_none() && exact[1].rounded_clip.is_none());
    assert_eq!(exact[2].rounded_clip, outer.outer_clip);
    let fallback = plan_paint_with(&list, PlanEnv { pass_budget: 0, ..Default::default() });
    let folded = draws(&fallback);
    assert_eq!(folded[0].rounded_clip, outer.outer_clip);
    let ink = ItemColors { opacity: 0.5, matrix: folded[0].matrix.as_deref() };
    assert_eq!(ink.premul(wt::Color::WHITE), vec4(0.15625, 0.5, 0.5, 0.5));
    assert_eq!(folded[1].matrix.as_deref(), Some(&ColorMatrix(half)));
    assert!(folded[2].matrix.is_none());
    assert_eq!((plan.stats.unsupported_effects, fallback.stats.unsupported_effects), (0, 1));
}

#[test]
fn backdrop_host_plans_root_crop_and_handles_folded_opacity() {
    let r = wt::Rect::new(20., 20., 40., 40.);
    let host = PushGroup { blend: wt::BlendMode::Normal, isolate: false };
    let blur = BackdropFilter { rect: r, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::Blur(2.)] };
    let tint = BackdropFilter { rect: r, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::ColorMatrix([0.5; 20])] };
    let ellipse = wt::ClipShape::Ellipse { center: wt::Point::new(40., 40.), radii: wt::Size::new(20., 20.) };

    // Opacity + backdrop-filter under PushBackdropHost.
    let list1 = page(vec![fill(V), host.clone(), PushOpacity(0.5), blur.clone(), fill(r), PopOpacity, PopGroup]);
    let p = plan_paint(&list1);
    assert_eq!((p.stats.layers, p.layers[0].kind, p.layers[1].kind), (2, LayerKind::Root, LayerKind::Opacity));
    assert!(p.layers[1].backdrops[0].host_region.is_some());

    // Single-child Opacity folds into ClipShape; host crop routes directly to ClipShape.
    let list2 = page(vec![fill(V), host.clone(), PushOpacity(0.5), PushClipShape(ellipse), blur, fill(r), PopClip, PopOpacity, PopGroup]);
    let p2 = plan_paint(&list2);
    assert_eq!((p2.stats.layers, p2.layers[0].kind, p2.layers[1].kind), (2, LayerKind::Root, LayerKind::ClipShape));
    assert!(p2.layers[1].backdrops[0].host_region.is_some());

    // Backdrop root isolation: own backdrop reads Root host crop; descendant backdrop reads Isolate layer.
    let list3 = page(vec![fill(V), host, PushGroup { blend: wt::BlendMode::Normal, isolate: true }, tint.clone(), fill(r), tint, PopGroup, PopGroup]);
    let p3 = plan_paint(&list3);
    assert_eq!((p3.stats.layers, p3.layers[0].kind, p3.layers[1].kind), (2, LayerKind::Root, LayerKind::Isolate));
    assert_eq!(p3.layers[1].backdrops.len(), 2);
    assert!(p3.layers[1].backdrops[0].host_region.is_some() && p3.layers[1].backdrops[1].host_region.is_none());
}

#[test]
fn paint_plan_scratch_reuse_produces_identical_plan_across_100_frames() {
    use crate::{plan_windowed_into, DisplayListSpatialIndex};
    let list = page(vec![
        PushClip { rect: V, radii: Default::default() },
        PushClipShape(wt::ClipShape::Ellipse { center: wt::Point::new(40., 35.), radii: wt::Size::new(20., 25.) }),
        PushOpacity(0.6), fill(V), fill(V), PopOpacity,
        BackdropFilter { rect: V, radii: Default::default(), ops: vec![wt::FilterOp::Blur(1.)] }, PopClip, PopClip,
    ]);
    let plain = page(vec![fill(V)]);
    let indices = [DisplayListSpatialIndex::build(&list), DisplayListSpatialIndex::build(&plain)];
    let lists = [&list, &plain];
    let expected = lists.map(plan_paint);
    let mut scratch = PaintPlanScratch::default();
    let mut buffers = None;
    for frame in 0..100 {
        let i = frame % 2;
        plan_windowed_into(lists[i], &indices[i], V, PlanEnv::default(), &mut scratch);
        let ops: Vec<_> = scratch.ops.iter().cloned().map(|op| op.into_borrowed(lists[i])).collect();
        let layers: Vec<_> = scratch.layers.iter().cloned().map(|l| l.into_borrowed(lists[i])).collect();
        assert_eq!(ops, expected[i].ops, "frame {frame}");
        assert_eq!(layers, expected[i].layers);
        assert_eq!(scratch.stats, expected[i].stats);
        let current = (scratch.ops.as_ptr(), scratch.layers.as_ptr(), scratch.stack.as_ptr(), scratch.clips.as_ptr());
        assert_eq!(*buffers.get_or_insert(current), current, "warmed buffers moved at frame {frame}");
    }
}
