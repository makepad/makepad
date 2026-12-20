use super::*;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

const DEFS: wt::SvgHandle = wt::SvgHandle::DOC_DEFS;

fn store(defs: &str) -> WebResourceStore {
    let mut res = WebResourceStore::new();
    res.put_svg(DEFS, &format!("<svg xmlns='http://www.w3.org/2000/svg'>{defs}</svg>")).unwrap();
    res
}

fn key(res: &WebResourceStore, id: &str, mask: Option<Option<bool>>, side: f32) -> Key {
    Key { svg: DEFS, generation: res.svg(DEFS).unwrap().generation, id: id.into(), mask, size: wt::Size::new(side, side),
        axes: [1., 0., 0., 1.], phase: wt::Point::ZERO }
}

fn software(res: &WebResourceStore) -> SoftwareResources {
    let mut software = SoftwareResources::default();
    software.put_svg_doc(DEFS, res.svg(DEFS).unwrap().doc.clone());
    software
}

#[test]
fn svg_filter_layers_resolve_named_inputs_and_track_their_document() {
    use crate::{DisplayListSpatialIndex, PaintPlanScratch, PlanEnv};
    use crate::spatial_plan::plan_windowed_with_resources;
    use wt::DisplayItem::*;
    let mut res = store("<filter id='f' color-interpolation-filters='sRGB' x='0' y='0' width='1' height='1'>\
        <feFlood flood-color='red' result='red'/><feOffset in='SourceGraphic' dx='6'/>\
        <feComposite in='red' operator='in'/></filter>");
    let bbox = wt::Rect::new(0., 0., 20., 10.);
    let viewport = wt::Rect::new(0., 0., 40., 40.);
    let mut list = wt::DisplayList::new(wt::Size::new(40., 40.), wt::Size::ZERO, wt::Color::WHITE);
    list.items.extend([
        wt::DisplayItem::push_svg_filter(bbox, bbox, DEFS, "url(#f)", wt::Color::BLACK),
        FillRect { rect: wt::Rect::new(-6., 0., 5., 5.), color: wt::Color::BLACK, radii: wt::BorderRadii::ZERO }, PopFilter,
    ]);
    let mut plan = PaintPlanScratch::default();
    let index = DisplayListSpatialIndex::build(&list);
    let build = |plan: &mut PaintPlanScratch, res: &WebResourceStore, pass_budget| {
        let env = PlanEnv { pass_budget, ..Default::default() };
        plan_windowed_with_resources(&list, &index, viewport, env, plan, Some(res));
    };
    build(&mut plan, &res, 4);
    assert_eq!((plan.stats.layers, plan.stats.layer_passes, plan.stats.drawn), (1, 4, 1));
    assert!(plan.filters_current(&res));
    let [FxStage::Svg(graph)] = &plan.layers[0].stages[..] else { panic!("missing filter") };
    let [flood, offset, composite] = &graph.passes[..] else { panic!("missing primitive") };
    assert_eq!(flood.kind, FxPassKind::Svg(SvgOp::Flood([1., 0., 0., 1.])));
    assert_eq!(offset.kind, FxPassKind::Svg(SvgOp::Offset(wt::Point::new(6., 0.))));
    assert_eq!(offset.inputs, Some([0, 0]));
    assert_eq!(composite.kind, FxPassKind::Svg(SvgOp::Composite(CompOp::In)));
    assert_eq!(composite.inputs, Some([1, 2]));
    assert_eq!(composite.region, Some(bbox));
    build(&mut plan, &res, 3);
    assert_eq!((plan.stats.layer_passes, plan.stats.layer_fallbacks), (0, 1));
    res.remove_svg(DEFS);
    assert!(!plan.filters_current(&res));
    build(&mut plan, &res, 4);
    assert_eq!(plan.stats.layers, 0, "missing references behave as none");
    res.put_svg(DEFS, "<svg><filter id='f'><feFlood flood-color='blue'/></filter></svg>").unwrap();
    assert!(!plan.filters_current(&res));
    build(&mut plan, &res, 4);
    assert_eq!((plan.stats.layers, plan.stats.drawn), (1, 0), "generated ink needs no visible source draw");
}

#[test]
fn svg_filter_window_indexes_generated_ink_only_after_definitions_arrive() {
    use crate::{DisplayListSpatialIndex, PaintPlanScratch, PlanEnv};
    use crate::spatial_plan::plan_windowed_with_resources;
    let mut res = WebResourceStore::new();
    let mut list = wt::DisplayList::new(wt::Size::new(40., 40.), wt::Size::ZERO, wt::Color::WHITE);
    for row in 0..120 {
        let b = wt::Rect::new(0., row as f32 * 64., 20., 20.);
        list.items.push(wt::DisplayItem::push_svg_filter(b, b, DEFS, "url(#f)", wt::Color::BLACK));
        list.items.push(wt::DisplayItem::PopFilter);
    }
    let index = DisplayListSpatialIndex::build(&list);
    let mut plan = PaintPlanScratch::default();
    let build = |plan: &mut PaintPlanScratch, res: &WebResourceStore, y| {
        let viewport = wt::Rect::new(0., y, 40., 40.);
        plan_windowed_with_resources(&list, &index, viewport, PlanEnv::default(), plan, Some(res));
    };
    build(&mut plan, &res, 0.);
    assert!(plan.hits.is_empty());
    res.put_svg(DEFS, "<svg><filter id='f' filterUnits='userSpaceOnUse' x='0' y='-64' width='20' height='20'>\
        <feFlood flood-color='blue'/></filter></svg>").unwrap();
    assert!(!plan.filters_current(&res));
    for row in [0, 60, 118] {
        build(&mut plan, &res, row as f32 * 64.);
        assert_eq!(plan.hits, [row + 1], "the only filter in the window belongs to the box below it");
        assert_eq!(plan.stats.layers, 1);
    }
}

#[test]
fn coverage_is_the_clip_and_the_mask_of_the_reference_rasterizer() {
    let res = store("<clipPath id='c'><rect x='2' y='1' width='3' height='2'/></clipPath>\
        <mask id='m' maskUnits='userSpaceOnUse' x='0' y='0' width='8' height='8'>\
        <rect width='4' height='8' fill='white'/><rect x='4' width='4' height='8' fill='black'/></mask>");
    let software = software(&res);
    let clip = key(&res, "c", None, 8.).rasterize(&software, [-2, 0, 8, 4]);
    for (i, &v) in clip.iter().enumerate() {
        let (x, y) = (i as i32 % 10 - 2, i as i32 / 10);
        assert_eq!(v, if (2..5).contains(&x) && (1..3).contains(&y) { 255 } else { 0 }, "clip at {x},{y}");
    }
    let row = |mode| key(&res, "m", Some(mode), 8.).rasterize(&software, [0, 3, 8, 4]);
    assert_eq!(row(None), [255, 255, 255, 255, 0, 0, 0, 0], "the mask's own mode is its luminance");
    assert_eq!(row(Some(false)), [255; 8], "read by alpha, black shows too");

    // Areas larger than a tile are evaluated in several, which meet without a seam.
    let res = store("<clipPath id='c'><rect x='1000' width='1100' height='2'/></clipPath>");
    let wide = key(&res, "c", None, 2200.).rasterize(&self::software(&res), [900, 0, 2200, 1]);
    assert!(wide.iter().enumerate().all(|(x, &v)| v == if (100..1200).contains(&x) { 255 } else { 0 }));
}

#[test]
fn a_box_that_scrolls_keeps_its_coverage_until_the_document_changes() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
        let mut res = store("<clipPath id='c'><circle cx='20' cy='20' r='20'/></clipPath>");
        let bbox = wt::Rect::new(10., 30., 40., 40.);
        let clip = wt::SvgClipPathData { bbox, svg: DEFS, clip_id: "c".into() };
        let mut cache = SvgCoverage::default();
        let mut at = |cx: &mut Cx, res: &WebResourceStore, scroll: f32, first, px| {
            cache.next_frame();
            let cover = cache.over(cx, res, MaskShape::SvgClip(&clip), Affine::translation(0., -scroll), first, px, 2.);
            assert!(matches!(cover, Coverage::Texture(_)));
            let raster = &cache.rasters[0];
            (cache.rasters.len(), raster.area, raster.coverage.as_ptr(), raster.cuts.len())
        };
        // Half of the box shows; all of it is evaluated, and scrolling it in evaluates no more.
        let (count, area, pixels, _) = at(&mut cx, &res, 0., (20, 60), (80, 40));
        assert_eq!((count, area), (1, [0, 0, 80, 80]));
        for (scroll, first, px) in [(5., (20, 50), (80, 50)), (10., (20, 40), (80, 60)), (10., (20, 40), (80, 60))] {
            let (count, now, kept, cuts) = at(&mut cx, &res, scroll, first, px);
            assert_eq!((count, now, kept), (1, area, pixels), "scroll {scroll}");
            assert!(cuts <= 3, "cuts of earlier paints are let go: {cuts}");
        }
        res.put_svg(DEFS, "<svg xmlns='http://www.w3.org/2000/svg'><clipPath id='c'><rect width='9' height='9'/></clipPath></svg>").unwrap();
        assert_eq!(at(&mut cx, &res, 0., (20, 60), (80, 80)).0, 2, "another document is another coverage");

        let mask = wt::SvgMaskData { bounds: bbox, bbox, svg: DEFS, mask_id: "gone".into(), luminance: None };
        let gone = wt::SvgClipPathData { clip_id: "gone".into(), ..clip.clone() };
        let mut over = |shape| cache.over(&mut cx, &res, shape, Affine::IDENTITY, (0, 0), (8, 8), 1.);
        assert!(matches!(over(MaskShape::SvgClip(&gone)), Coverage::Whole), "a clip that names nothing does not clip");
        assert!(matches!(over(MaskShape::SvgMask(&mask)), Coverage::Nothing), "a mask that names nothing hides its box");
    });
}

#[test]
fn a_box_too_large_to_evaluate_whole_is_evaluated_around_the_view() {
    let mut key = key(&store("<clipPath id='c'/>"), "c", None, 400_000.);
    let view = [100, 100_000, 2100, 101_000];
    assert_eq!(ahead(&key, view, None), [0, 99_500, 3100, 101_500], "half a view more each way, inside the box");
    assert!(texels(ahead(&key, [0, 0, 8000, 8000], None)) == 64_000_000, "never less than the layer needs");
    key.size = wt::Size::new(300., 200.);
    assert_eq!(ahead(&key, [0, 0, 300, 50], Some([0, -10, 300, 40])), [0, -10, 300, 200]);
}
