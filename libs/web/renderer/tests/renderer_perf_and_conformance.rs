//! Conformance tests and interactive-frame microbenchmarks for `makepad-web-renderer`.
#![forbid(unsafe_code)]

use makepad_web_types::{BackdropFilterData, BorderData, BoxShadowData, FillGradientData, FormControlData};
use makepad_web_renderer::domain_ipc::{decode_event, encode_event};
use makepad_web_renderer::makepad_widgets;
use makepad_web_renderer::painter::{item_bounds_in, plan_paint, plan_paint_with, PaintOp, PlanEnv};
use makepad_web_renderer::wt::{
    BlendMode, BorderRadii, BorderStyle, CanvasHandle, ClipShape, Color, DisplayItem, DisplayList, EdgeSizes,
    FilterOp, FontSpec, FormControlKind, GradientFill, GradientKind, GradientStop, PageEvent, Point, Rect, ScrollId,
    Size, TextDecoration, TextMeasurer,
};
use makepad_web_renderer::{DisplayListPainter, MakepadTextMeasurer, WebFonts, WebResourceStore};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use makepad_widgets::*;
use std::fs;
use std::path::Path;
use std::time::Instant;

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

fn realistic_font_stack(size_px: f32, weight: u16) -> FontSpec {
    FontSpec {
        families: FontSpec::families_from_strs(&[
            "-apple-system",
            "BlinkMacSystemFont",
            "Segoe UI",
            "Roboto",
            "Helvetica Neue",
            "Arial",
            "sans-serif",
        ]),
        size_px,
        weight,
        italic: false,
        letter_spacing: 0.0,
        word_spacing: 0.0,
    }
}

fn build_large_plain_page(item_groups: usize) -> DisplayList {
    let mut list = DisplayList::new(Size::new(1280.0, 800.0), Size::new(1280.0, (item_groups as f32) * 24.0), Color::WHITE);
    list.items.reserve(item_groups * 5 + 4);
    list.push(DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, 400.0) });
    let body_font = realistic_font_stack(14.0, 400);
    let bold_font = realistic_font_stack(16.0, 700);
    let plain = TextDecoration::default();
    for i in 0..item_groups {
        let y = (i as f32) * 24.0;
        let rect = Rect::new(16.0, y, 760.0, 22.0);
        list.push(DisplayItem::FillRect {
            rect,
            color: if i % 2 == 0 { Color::rgb(248, 249, 250) } else { Color::WHITE },
            radii: BorderRadii::all(4.0),
        });
        list.push(BorderData {
            rect,
            widths: EdgeSizes::all(1.0),
            colors: [Color::rgb(220, 224, 228); 4],
            styles: [BorderStyle::Solid; 4],
            radii: BorderRadii::all(4.0),
        });
        let label = format!("Interactive row item number {}", i % 64);
        let font = if i % 5 == 0 { &bold_font } else { &body_font };
        list.push_text_run(Point::new(24.0, y + 4.0), 240.0, &label, font, Color::rgb(24, 24, 28), plain);
        let pangram = "The quick brown fox jumps over the lazy dog 0123456789";
        list.push_text_run(Point::new(280.0, y + 4.0), 460.0, pangram, &body_font, Color::rgb(64, 70, 80), plain);
    }
    list.push(DisplayItem::PopScroll);
    list
}

fn build_layered_page(groups: usize) -> DisplayList {
    let mut items = Vec::with_capacity(groups * 6);
    for i in 0..groups {
        let x = ((i % 10) as f32) * 100.0;
        let y = ((i / 10) as f32) * 40.0;
        let rect = Rect::new(x, y, 90.0, 32.0);
        items.push(DisplayItem::PushOpacity(0.85));
        items.push(DisplayItem::FillRect { rect, color: Color::rgb(40, 120, 220), radii: BorderRadii::all(6.0) });
        items.push(DisplayItem::FillRect {
            rect: Rect::new(x + 4.0, y + 4.0, 82.0, 24.0),
            color: Color::rgba(255, 255, 255, 180),
            radii: BorderRadii::all(4.0),
        });
        items.push(DisplayItem::PopOpacity);
    }
    DisplayList {
        viewport: Size::new(1280.0, 800.0),
        content_size: Size::new(1280.0, 2000.0),
        background: Color::WHITE,
        items,
        ..Default::default()
    }
}

fn build_paint_scene() -> DisplayList {
    let mut list = DisplayList::new(Size::new(1280.0, 800.0), Size::new(1280.0, 800.0), Color::WHITE);
    let items = &mut list.items;
    let body_font = realistic_font_stack(14.0, 400);
    let head_font = realistic_font_stack(20.0, 700);
    let grad = GradientFill {
        kind: GradientKind::Linear { angle_deg: 90.0 },
        stops: vec![
            GradientStop { offset: 0.0, color: Color::rgb(26, 115, 232) },
            GradientStop { offset: 0.5, color: Color::rgb(52, 168, 83) },
            GradientStop { offset: 1.0, color: Color::rgb(251, 188, 5) },
        ],
        repeating: false,
    };
    for i in 0..250 {
        let x = ((i % 10) as f32) * 124.0 + 12.0;
        let y = ((i / 10) as f32) * 30.0 + 8.0;
        let r = Rect::new(x, y, 116.0, 26.0);
        items.push(DisplayItem::FillRect { rect: r, color: Color::rgb(245, 247, 250), radii: BorderRadii::all(4.0) });
        items.push(DisplayItem::from(BorderData {
            rect: r,
            widths: EdgeSizes::all(1.0),
            colors: [Color::rgb(210, 215, 220); 4],
            styles: [BorderStyle::Solid; 4],
            radii: BorderRadii::all(4.0),
        }));
        if i % 5 == 0 {
            items.push(DisplayItem::from(FillGradientData {
                rect: Rect::new(x, y, 116.0, 4.0),
                radii: BorderRadii::ZERO,
                tile: Rect::new(x, y, 116.0, 4.0),
                pitch: Size::ZERO,
                fill: grad.clone(),
            }));
        }
    }
    for i in 0..400 {
        let x = ((i % 8) as f32) * 155.0 + 16.0;
        let y = ((i / 8) as f32) * 15.0 + 12.0;
        let text = format!("Cell value {}", i % 32);
        let font = if i % 8 == 0 { &head_font } else { &body_font };
        list.push_text_run(Point::new(x, y), 148.0, &text, font, Color::rgb(20, 24, 30), TextDecoration::default());
    }
    list
}

#[test]
fn microbenchmark_text_measure_plan_paint_and_ipc() {
    let words: Vec<String> = (0..50).map(|i| format!("token_word_{i:02}_sample")).collect();
    let specs = [
        realistic_font_stack(14.0, 400),
        realistic_font_stack(14.0, 700),
        realistic_font_stack(16.0, 400),
        realistic_font_stack(22.0, 600),
        FontSpec { families: FontSpec::families_from_strs(&["monospace"]), size_px: 13.0, ..Default::default() },
    ];

    on_test_cx(move || {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let mut store = WebResourceStore::new();

        // Warm once so one-time font loading isn't mixed with steady-state interactive reflows.
        {
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            for spec in &specs {
                let _ = m.font_metrics(spec);
                for w in &words {
                    let _ = m.measure_width(spec, w);
                }
            }
        }

        // 1. Repeated text measurement (10,000 measure_width + 2,000 font_metrics).
        let t0 = Instant::now();
        let mut sum = 0.0f64;
        {
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            for round in 0..200 {
                let spec = &specs[round % specs.len()];
                for _ in 0..10 {
                    sum += f64::from(m.font_metrics(spec).line_height);
                }
                for w in &words {
                    sum += f64::from(m.measure_width(spec, w));
                }
            }
        }
        let measure_us = t0.elapsed().as_micros();
        assert!(sum > 0.0);

        // 2. Plan 10,000-item plain page x 50 frames.
        let plain_page = build_large_plain_page(2500);
        assert!(plain_page.items.len() >= 10_000);
        let t1 = Instant::now();
        let mut total_drawn = 0usize;
        for _ in 0..50 {
            let plan = plan_paint(&plain_page);
            total_drawn += plan.stats.drawn;
        }
        let plan_plain_us = t1.elapsed().as_micros();
        assert!(total_drawn > 0);

        // 3. Plan layered page (4,000 items) x 50 frames.
        let layered_page = build_layered_page(1000);
        let t2 = Instant::now();
        let mut total_layers = 0usize;
        for _ in 0..50 {
            let plan = plan_paint(&layered_page);
            total_layers += plan.stats.layers;
        }
        let plan_layered_us = t2.elapsed().as_micros();
        assert!(total_layers > 0);

        // 4. Full DisplayListPainter::paint (950 visible items: 550 boxes + 400 text runs) x 20 frames.
        let paint_scene = build_paint_scene();
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(1280.0, 800.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let mut paint_once = |cx: &mut Cx, painter: &mut DisplayListPainter, draw_list: &mut DrawList2d| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, Some(2.0));
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            painter.paint(&mut cx2d, dvec2(0.0, 0.0), &paint_scene, &mut store);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };
        // Warm once.
        paint_once(&mut cx, &mut painter, &mut draw_list);
        let t3 = Instant::now();
        for _ in 0..20 {
            paint_once(&mut cx, &mut painter, &mut draw_list);
        }
        let paint_us = t3.elapsed().as_micros();
        assert_eq!(painter.stats.drawn, 950);

        // 5. IPC encode + decode of 10,000-item display list x 10 frames.
        let evt = PageEvent::Frame(plain_page);
        let t4 = Instant::now();
        let mut bytes_total = 0usize;
        for _ in 0..10 {
            let mut buf = Vec::new();
            encode_event(&evt, &mut buf);
            let decoded = decode_event(&buf).expect("roundtrip");
            assert!(matches!(decoded, PageEvent::Frame(_)));
            bytes_total += buf.len();
        }
        let ipc_us = t4.elapsed().as_micros();
        assert!(bytes_total > 0);

        // 6. Steady-state settled-font text measurement (10,000 measure_width + 2,000 font_metrics).
        let settled_specs = [
            FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 14.0, weight: 400, ..Default::default() },
            FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 14.0, weight: 700, ..Default::default() },
            FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 16.0, weight: 400, ..Default::default() },
            FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 22.0, weight: 600, ..Default::default() },
            FontSpec { families: FontSpec::families_from_strs(&["monospace"]), size_px: 13.0, weight: 400, ..Default::default() },
        ];
        {
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            for spec in &settled_specs {
                let _ = m.font_metrics(spec);
                for w in &words {
                    let _ = m.measure_width(spec, w);
                }
            }
        }
        let t5 = Instant::now();
        let mut settled_sum = 0.0f64;
        {
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            for round in 0..200 {
                let spec = &settled_specs[round % settled_specs.len()];
                for _ in 0..10 {
                    settled_sum += f64::from(m.font_metrics(spec).line_height);
                }
                for w in &words {
                    settled_sum += f64::from(m.measure_width(spec, w));
                }
            }
        }
        let settled_measure_us = t5.elapsed().as_micros();
        assert!(settled_sum > 0.0);

        eprintln!(
            "BENCH_METRICS measure_12k_us={} measure_settled_12k_us={} plan_plain_50x10k_us={} plan_layered_50x4k_us={} paint_20x950_us={} ipc_10x10k_us={}",
            measure_us, settled_measure_us, plan_plain_us, plan_layered_us, paint_us, ipc_us
        );
    });
}

fn fixture(path: &str) -> Vec<u8> {
    fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).expect("workspace font fixture")
}

#[test]
fn text_spacing_zero_size_and_font_order_cache_conformance() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let mut store = WebResourceStore::new();

        // Zero, negative, and NaN font sizes must return zero metrics and zero advance.
        for bad_size in [0.0, -12.0, f32::NAN] {
            let spec = FontSpec { size_px: bad_size, ..Default::default() };
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            let metrics = m.font_metrics(&spec);
            assert_eq!((metrics.ascent, metrics.descent, metrics.line_height), (0.0, 0.0, 0.0));
            assert_eq!(m.measure_width(&spec, "Hello world"), 0.0);
        }

        // Letter spacing measures cluster-by-cluster, matching GPU rendering exactly.
        let base = FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 16.0, ..Default::default() };
        let letter_spec = FontSpec { letter_spacing: 2.5, ..base.clone() };
        let word_spec = FontSpec { word_spacing: 6.0, ..base.clone() };
        {
            let mut m = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            let sample = "AVAV test";
            let measured = m.measure_width(&letter_spec, sample);
            let expected: f32 = makepad_web_renderer::wt::spacing_clusters(sample)
                .map(|c| m.measure_width(&base, c) + letter_spec.cluster_spacing(c))
                .sum();
            assert!((measured - expected).abs() < 1e-3, "letter-spacing {measured} vs {expected}");

            // Word spacing splits only at space / NBSP separators, keeping intra-word advances intact.
            let phrase = "hello world\u{A0}again";
            let w_measured = m.measure_width(&word_spec, phrase);
            let w_expected = m.measure_width(&base, "hello")
                + (m.measure_width(&base, " ") + 6.0)
                + m.measure_width(&base, "world")
                + (m.measure_width(&base, "\u{A0}") + 6.0)
                + m.measure_width(&base, "again");
            assert!((w_measured - w_expected).abs() < 1e-3, "word-spacing {w_measured} vs {w_expected}");
        }

        // Cache invalidation on set_font_order tie-break change and removal.
        let anton = fixture("../../../widgets/sheets/resources/Anton-Regular.ttf");
        let lexend = fixture("../../../widgets/sheets/resources/LexendZetta-Variable.ttf");
        let family_spec = FontSpec { families: FontSpec::families_from_strs(&["OrderFace"]), size_px: 16.0, ..Default::default() };
        let baseline = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store).measure_width(&family_spec, "HELLO");
        store.put_font(&mut cx, 10, "OrderFace", 400, 400, false, vec![], &anton).unwrap();
        store.put_font(&mut cx, 20, "OrderFace", 400, 400, false, vec![], &lexend).unwrap();
        // Latest in document order (20 = Lexend) wins initially.
        let w_lexend = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store).measure_width(&family_spec, "HELLO");
        assert!(w_lexend > baseline * 1.4, "expected wide Lexend ({w_lexend}) > baseline ({baseline})");
        // Reorder so handle 10 (Anton) is last in document order -> wins tie-break!
        assert!(store.set_font_order(&[20, 10]));
        let w_anton = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store).measure_width(&family_spec, "HELLO");
        assert!(w_anton < baseline * 0.9, "expected narrow Anton ({w_anton}) after set_font_order, baseline {baseline}");
        // Removing both restores baseline.
        assert!(store.remove_font(&mut cx, 10));
        assert!(store.remove_font(&mut cx, 20));
        let restored = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store).measure_width(&family_spec, "HELLO");
        assert_eq!(restored, baseline);
        store.clear_with_cx(&mut cx);
    });
}

#[test]
fn paint_plan_fast_path_flipped_clips_nested_clips_and_text_bounds() {
    let vp = Size::new(200.0, 200.0);
    let r = Rect::new(10.0, 10.0, 80.0, 60.0);
    let fill = |rect| DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO };

    // Single-pass fast path handles unbalanced pops, unclosed pushes, clips, scrolls, and culling.
    let fast_list = DisplayList {
        viewport: vp,
        items: vec![
            DisplayItem::PopClip,
            DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, 20.0) },
            DisplayItem::PushClip { rect: Rect::new(0.0, 20.0, 100.0, 100.0), radii: BorderRadii::ZERO },
            fill(Rect::new(5.0, 25.0, 20.0, 20.0)),
            fill(Rect::new(500.0, 500.0, 20.0, 20.0)),
        ],
        ..Default::default()
    };
    let fast = plan_paint(&fast_list);
    assert_eq!((fast.stats.drawn, fast.stats.culled, fast.stats.unbalanced_pops, fast.stats.unclosed_pushes), (1, 1, 1, 2));
    assert_eq!((fast.stats.clips_pushed, fast.stats.max_clip_depth), (1, 1));
    assert!(matches!(fast.ops.as_slice(), [PaintOp::PushClip(_), PaintOp::Draw(_), PaintOp::PopClip]));

    // Flipped rounded clips must swap corner radii accurately.
    let asym = BorderRadii { tl: 2.0, tr: 6.0, br: 10.0, bl: 14.0 };
    for (m, expected) in [
        ([-1.0, 0.0, 0.0, 1.0, 100.0, 0.0], BorderRadii { tl: 6.0, tr: 2.0, br: 14.0, bl: 10.0 }),
        ([1.0, 0.0, 0.0, -1.0, 0.0, 100.0], BorderRadii { tl: 14.0, tr: 10.0, br: 6.0, bl: 2.0 }),
        ([-1.0, 0.0, 0.0, -1.0, 100.0, 100.0], BorderRadii { tl: 10.0, tr: 14.0, br: 2.0, bl: 6.0 }),
    ] {
        let list = DisplayList {
            viewport: vp,
            items: vec![
                DisplayItem::PushTransform(m),
                DisplayItem::PushClip { rect: r, radii: asym },
                fill(r),
                DisplayItem::PopClip,
                DisplayItem::PopTransform,
            ],
            ..Default::default()
        };
        let p = plan_paint(&list);
        assert_eq!(p.stats.approximated_clips, 0);
        let draw = p.ops.iter().find_map(|op| match op { PaintOp::Draw(d) => Some(d), _ => None }).unwrap();
        assert_eq!(draw.rounded_clip.unwrap().radii, expected, "transform {m:?}");
    }

    // Nested rounded clip strictly inside outer rounded corners is exact; corner overlap is approximated.
    let outer_clip = DisplayItem::PushClip { rect: Rect::new(0.0, 0.0, 100.0, 100.0), radii: BorderRadii::all(20.0) };
    let inner_safe = DisplayItem::PushClip { rect: Rect::new(20.0, 20.0, 60.0, 60.0), radii: BorderRadii::all(5.0) };
    let inner_overlap = DisplayItem::PushClip { rect: Rect::new(2.0, 2.0, 96.0, 96.0), radii: BorderRadii::all(4.0) };
    let safe_list = DisplayList {
        viewport: vp,
        items: vec![outer_clip.clone(), inner_safe, fill(Rect::new(25.0, 25.0, 10.0, 10.0)), DisplayItem::PopClip, DisplayItem::PopClip],
        ..Default::default()
    };
    let safe_plan = plan_paint(&safe_list);
    assert_eq!(safe_plan.stats.approximated_clips, 0, "inner rounded clip strictly inside outer corners");
    let overlap_list = DisplayList {
        viewport: vp,
        items: vec![outer_clip, inner_overlap, fill(Rect::new(25.0, 25.0, 10.0, 10.0)), DisplayItem::PopClip, DisplayItem::PopClip],
        ..Default::default()
    };
    let overlap_plan = plan_paint(&overlap_list);
    assert_eq!(overlap_plan.stats.approximated_clips, 1, "inner rounded clip cuts outer corner arc");

    // TextRun with positive letter-spacing and max_width == 0 includes spacing in culling bounds.
    let mut spaced_list = DisplayList::default();
    let spaced_font = FontSpec { size_px: 10.0, letter_spacing: 30.0, ..Default::default() };
    let spaced_run = spaced_list.text_run(Point::new(-50.0, 20.0), 0.0, "ABCD", &spaced_font, Color::BLACK, TextDecoration::default());
    let bounds = item_bounds_in(&spaced_list, &spaced_run).unwrap();
    assert!(bounds.right() > 50.0, "letter-spaced text bounds {bounds:?} must extend into viewport");
}

#[test]
fn backdrop_host_plan_variants_and_budget_degradation() {
    let vp = Size::new(100.0, 100.0);
    let bg = DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 100.0, 100.0), color: Color::rgb(200, 50, 50), radii: BorderRadii::ZERO };
    let box_rect = Rect::new(20.0, 20.0, 40.0, 40.0);
    let fg = DisplayItem::FillRect { rect: box_rect, color: Color::rgba(255, 255, 255, 80), radii: BorderRadii::ZERO };
    let host = DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: false };
    let blur = DisplayItem::from(BackdropFilterData { rect: box_rect, radii: BorderRadii::ZERO, ops: vec![FilterOp::Blur(2.0)] });
    let tint = DisplayItem::from(BackdropFilterData { rect: box_rect, radii: BorderRadii::ZERO, ops: vec![FilterOp::ColorMatrix([0.5; 20])] });

    // 1. PushBackdropHost -> PushOpacity(0.5) -> BackdropFilter(Blur) -> FillRect.
    let opacity_case = DisplayList {
        viewport: vp,
        items: vec![bg.clone(), host.clone(), DisplayItem::PushOpacity(0.5), blur.clone(), fg.clone(), DisplayItem::PopOpacity, DisplayItem::PopGroup],
        ..Default::default()
    };
    let p = plan_paint(&opacity_case);
    assert_eq!((p.stats.layers, p.stats.layer_fallbacks, p.layers.len()), (2, 0, 2));
    assert!(matches!(p.ops.as_slice(), [
        PaintOp::BeginLayer(0), PaintOp::Draw(_), PaintOp::Backdrop { layer: 0, index: 0 },
        PaintOp::BeginLayer(1), PaintOp::Backdrop { layer: 1, index: 0 }, PaintOp::Draw(_),
        PaintOp::EndLayer(1), PaintOp::EndLayer(0)
    ]), "unexpected ops: {:?}", p.ops);

    // Budget = 0 degrades cleanly without panic and reports a fallback.
    let folded = plan_paint_with(&opacity_case, PlanEnv { texel_budget: 0, ..Default::default() });
    assert_eq!(folded.stats.layers, 0);
    assert!(folded.stats.layer_fallbacks >= 1);

    // 2. Folded single-child PushOpacity -> PushClipShape -> BackdropFilter routes host crop to ClipShape.
    let ellipse = ClipShape::Ellipse { center: Point::new(40.0, 40.0), radii: Size::new(20.0, 20.0) };
    let folded_opacity_case = DisplayList {
        viewport: vp,
        items: vec![
            bg.clone(), host.clone(), DisplayItem::PushOpacity(0.5), DisplayItem::push_clip_shape(ellipse),
            blur.clone(), fg.clone(), DisplayItem::PopClip, DisplayItem::PopOpacity, DisplayItem::PopGroup,
        ],
        ..Default::default()
    };
    let p2 = plan_paint(&folded_opacity_case);
    assert_eq!((p2.stats.layers, p2.stats.layer_fallbacks, p2.layers.len()), (2, 0, 2));

    // 3. PushBackdropHost -> PushIsolate -> own BackdropFilter + descendant BackdropFilter.
    let isolate_case = DisplayList {
        viewport: vp,
        items: vec![
            bg, host, DisplayItem::PushGroup { blend: BlendMode::Normal, isolate: true },
            tint.clone(), fg, tint, DisplayItem::PopGroup, DisplayItem::PopGroup,
        ],
        ..Default::default()
    };
    let p3 = plan_paint(&isolate_case);
    assert_eq!((p3.stats.layers, p3.stats.layer_fallbacks, p3.layers.len()), (2, 0, 2));
}

#[test]
fn shader_backends_asymmetric_shadow_repeating_gradient_and_batch_order() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();

        // Compile all renderer shaders across all 4 shader backends.
        for draw in [&mut painter.draw_box.draw_vars, &mut painter.draw_layer.draw_vars, &mut painter.draw_blend.draw_vars,
            &mut painter.draw_fx.draw_vars, &mut painter.draw_image.draw_vars] {
            draw.ensure_compiled(&mut cx);
        }
        for (draw, marker) in [
            (&painter.draw_box.draw_vars, "shadow_4"),
            (&painter.draw_box.draw_vars, "border_ink"),
            (&painter.draw_layer.draw_vars, "opacity"),
            (&painter.draw_blend.draw_vars, "backdrop_pos"),
            (&painter.draw_fx.draw_vars, "kernel"),
            (&painter.draw_image.draw_vars, "src_premul"),
        ] {
            let id = draw.draw_shader_id.expect("registered shader");
            cx.with_vm(|vm| {
                let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                    let src = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                    let src = vm.heap().string_with(src, |_, s| s.to_string()).expect("shader text");
                    assert!(!src.starts_with("ERRORS:") && src.contains(marker), "{backend} missing {marker}: {src}");
                }
            });
        }

        let pass = DrawPass::new(&mut cx);
        let size = dvec2(240.0, 160.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let paint_one = |cx: &mut Cx, painter: &mut DisplayListPainter, draw_list: &mut DrawList2d, store: &mut WebResourceStore, list: &DisplayList| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, Some(2.0));
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            painter.paint(&mut cx2d, dvec2(0.0, 0.0), list, store);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };

        // Asymmetric BoxShadow preserves all 4 corner radii in vec_a.
        let asym_radii = BorderRadii { tl: 0.0, tr: 4.0, br: 12.0, bl: 24.0 };
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &DisplayList {
            viewport: Size::new(240.0, 160.0),
            items: vec![DisplayItem::from(BoxShadowData {
                rect: Rect::new(20.0, 20.0, 100.0, 60.0),
                offset: Point::new(4.0, 6.0),
                blur: 8.0,
                spread: 0.0,
                color: Color::rgba(0, 0, 0, 180),
                radii: asym_radii,
                inset: false,
            })],
            ..Default::default()
        });
        assert_eq!(painter.draw_box.vec_a, vec4(0.0, 4.0, 12.0, 24.0), "4-corner shadow radii preserved");

        // Zero-period repeating gradient collapses to last stop with finite window sentinels.
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &DisplayList {
            viewport: Size::new(240.0, 160.0),
            items: vec![DisplayItem::from(FillGradientData {
                rect: Rect::new(0.0, 0.0, 80.0, 40.0),
                radii: BorderRadii::ZERO,
                tile: Rect::new(0.0, 0.0, 80.0, 40.0),
                pitch: Size::ZERO,
                fill: GradientFill {
                    kind: GradientKind::Linear { angle_deg: 90.0 },
                    stops: vec![
                        GradientStop { offset: 0.5, color: Color::rgb(255, 0, 0) },
                        GradientStop { offset: 0.5, color: Color::rgb(0, 0, 255) },
                    ],
                    repeating: true,
                },
            })],
            ..Default::default()
        });
        assert!(painter.draw_box.vec_b.x.is_finite() && painter.draw_box.vec_b.y.is_finite(),
            "repeating gradient window sentinels must stay finite: {:?}", painter.draw_box.vec_b);
        assert!(painter.draw_box.color0.z > 0.99 && painter.draw_box.color0.x < 0.01,
            "zero-period repeating gradient must collapse to last stop (blue): {:?}", painter.draw_box.color0);

        // Trailing space in underlined TextRun stays seamlessly underlined.
        let font = FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px: 16.0, ..Default::default() };
        let w_trimmed = painter.fonts.width_with(&mut cx, &font, "hello", Some(&store));
        let w_with_space = painter.fonts.width_with(&mut cx, &font, "hello ", Some(&store));
        assert!(w_with_space > w_trimmed);
        let mut underlined = DisplayList { viewport: Size::new(240.0, 160.0), ..Default::default() };
        let underline = TextDecoration { underline: true, color: Color::BLACK, ..Default::default() };
        underlined.push_text_run(Point::new(10.0, 20.0), 0.0, "hello ", &font, Color::TRANSPARENT, underline);
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &underlined);
        // Both ends are on device pixels (two to a unit): the line starts at 10 and ends where the space does.
        assert_eq!(painter.draw_box.box_rect.z, (w_with_space * 2.0).round() / 2.0,
            "the underline must include the trailing space ({w_with_space}, without it {w_trimmed})");

        // Batching preserves exact z-order across alternating Box / Text / Box / Text runs.
        let mut interleaved = DisplayList { viewport: Size::new(240.0, 160.0), background: Color::TRANSPARENT, ..Default::default() };
        interleaved.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 50.0, 20.0), color: Color::WHITE, radii: BorderRadii::ZERO });
        interleaved.push_text_run(Point::new(4.0, 4.0), 40.0, "A", &font, Color::BLACK, TextDecoration::default());
        interleaved.push(DisplayItem::FillRect { rect: Rect::new(0.0, 20.0, 50.0, 20.0), color: Color::WHITE, radii: BorderRadii::ZERO });
        interleaved.push_text_run(Point::new(4.0, 24.0), 40.0, "B", &font, Color::BLACK, TextDecoration::default());
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &interleaved);
        let ascent = painter.fonts.layout_with(&mut cx, &font, "B", &store).rows[0].ascender_in_lpxs;
        let baseline = (painter.draw_text.xf_anchor.y + ascent) * 2.0;
        assert!((baseline - baseline.round()).abs() < 1e-3, "the baseline is on a device pixel: {baseline}");
        let box_shader = painter.draw_box.draw_vars.draw_shader_id.unwrap();
        let text_shader = painter.draw_text.draw_vars.draw_shader_id.unwrap();
        let items = &cx.draw_lists[draw_list.draw_list_id()].draw_items;
        let shaders: Vec<_> = (0..items.len())
            .filter_map(|i| items[i].kind.draw_call().map(|c| c.draw_shader_id))
            .collect();
        assert_eq!(shaders, [box_shader, text_shader, box_shader, text_shader], "batched z-order preserved");

        // Boxes after text that touch none of its glyphs join the box call before it: underlined
        // links and the boxes between them take one box and one text call, where list order
        // switches kind nine times. A clip closes the box batch; it reopens in the same call.
        let (box_shader, text_shader) = (box_shader.index, text_shader.index);
        let link = TextDecoration { underline: true, color: Color::rgb(0, 0, 200), ..Default::default() };
        let mut links = DisplayList { viewport: Size::new(240.0, 160.0), background: Color::TRANSPARENT, ..Default::default() };
        links.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 240.0, 160.0), color: Color::WHITE, radii: BorderRadii::ZERO });
        links.push(DisplayItem::PushClip { rect: Rect::new(2.0, 2.0, 8.0, 8.0), radii: BorderRadii::ZERO });
        links.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 12.0, 12.0), color: Color::rgb(200, 0, 0), radii: BorderRadii::ZERO });
        links.push(DisplayItem::PopClip);
        for row in 0..4 {
            let y = 16.0 + row as f32 * 34.0;
            links.push_text_run(Point::new(10.0, y), 120.0, "link", &font, Color::rgb(0, 0, 200), link);
            links.push(DisplayItem::FillRect { rect: Rect::new(200.0, y, 12.0, 12.0), color: Color::rgb(250, 180, 0), radii: BorderRadii::all(2.0) });
        }
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &links);
        assert_eq!(draw_calls(&cx, &draw_list), [(box_shader, 10), (text_shader, 16)], "boxes clear of the text share its box call");

        // A styled button only adds its label. Native faces clear of earlier labels
        // join the background, but a button on top of a label must cover it.
        let button = |x, face| DisplayItem::from(FormControlData {
            rect: Rect::new(x, 20., 60., 32.), face, disabled: false, accent: None, font_size: 14., ink: Color::BLACK,
            kind: FormControlKind::Button { label: "Go".into(), pressed: false },
        });
        let mut buttons = DisplayList { viewport: Size::new(240., 160.), background: Color::TRANSPARENT, ..Default::default() };
        buttons.push(DisplayItem::FillRect { rect: Rect::new(0., 0., 240., 160.), color: Color::WHITE, radii: BorderRadii::ZERO });
        buttons.push(button(0., false));
        buttons.push(button(80., false));
        buttons.push(button(160., true));
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &buttons);
        assert_eq!(draw_calls(&cx, &draw_list), [(box_shader, 3), (text_shader, 6)]);
        buttons.push(button(0., true));
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &buttons);
        assert_eq!(draw_calls(&cx, &draw_list), [(box_shader, 3), (text_shader, 6), (box_shader, 2), (text_shader, 2)]);

        // A box over glyphs drawn since the box call starts a call after them; so does a
        // line-through over its own glyphs. A box after it joins that call.
        let mut covered = DisplayList { viewport: Size::new(240.0, 160.0), background: Color::TRANSPARENT, ..Default::default() };
        covered.push(DisplayItem::FillRect { rect: Rect::new(0.0, 0.0, 240.0, 160.0), color: Color::WHITE, radii: BorderRadii::ZERO });
        covered.push_text_run(Point::new(10.0, 10.0), 120.0, "cover", &font, Color::BLACK, TextDecoration::default());
        covered.push(DisplayItem::FillRect { rect: Rect::new(20.0, 14.0, 10.0, 6.0), color: Color::rgba(255, 0, 0, 128), radii: BorderRadii::ZERO });
        let struck = TextDecoration { line_through: true, ..Default::default() };
        covered.push_text_run(Point::new(10.0, 60.0), 120.0, "struck", &font, Color::BLACK, struck);
        covered.push(DisplayItem::FillRect { rect: Rect::new(200.0, 120.0, 12.0, 12.0), color: Color::BLACK, radii: BorderRadii::ZERO });
        paint_one(&mut cx, &mut painter, &mut draw_list, &mut store, &covered);
        assert_eq!(draw_calls(&cx, &draw_list), [(box_shader, 1), (text_shader, 5), (box_shader, 1), (text_shader, 6), (box_shader, 2)],
            "a box over glyphs keeps list order");
    });
}

/// The shader and instance count of each draw call of `list`, in draw order.
fn draw_calls(cx: &Cx, list: &DrawList2d) -> Vec<(usize, usize)> {
    let items = &cx.draw_lists[list.draw_list_id()].draw_items;
    (0..items.len())
        .filter_map(|i| {
            let call = items[i].kind.draw_call()?;
            Some((call.draw_shader_id.index, items[i].instances.as_ref().map_or(0, |b| b.len()) / call.total_instance_slots.max(1)))
        })
        .collect()
}

#[test]
fn form_controls_long_text_scroll_accent_nan_range_and_canvas_reuse() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();

        // Repeated same-size canvas updates reuse backing buffer and advance generation.
        let canvas = CanvasHandle(7);
        let rgba1 = vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128];
        store.put_rgba(&mut cx, canvas, 2, 2, &rgba1);
        let gen1 = store.canvas(canvas).unwrap().generation;
        let rgba2 = vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255];
        store.put_rgba(&mut cx, canvas, 2, 2, &rgba2);
        let gen2 = store.canvas(canvas).unwrap().generation;
        assert!(gen2 > gen1);
        let mut packed = Vec::new();
        store.canvas(canvas).unwrap().texture.swap_vec_u32(&mut cx, &mut packed);
        assert_eq!(packed[0], 0xff_0a_14_1e, "RGBA (10,20,30,255) packs as 0xAARRGGBB");
        store.canvas(canvas).unwrap().texture.put_back_vec_u32(&mut cx, packed, None);

        let pass = DrawPass::new(&mut cx);
        let size = dvec2(200.0, 100.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let mut paint_one = |cx: &mut Cx, painter: &mut DisplayListPainter, draw_list: &mut DrawList2d, list: &DisplayList| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, Some(2.0));
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            painter.paint(&mut cx2d, dvec2(0.0, 0.0), list, &mut store);
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };

        // Long focused TextInput scrolls horizontally so the caret remains visible inside inner bounds.
        let long_text = "This text is much wider than an eighty-pixel input box";
        let input_rect = Rect::new(10.0, 10.0, 80.0, 28.0);
        let custom_accent = Color::rgb(0xee, 0x22, 0x66);
        paint_one(&mut cx, &mut painter, &mut draw_list, &DisplayList {
            viewport: Size::new(200.0, 100.0),
            background: Color::TRANSPARENT,
            items: vec![DisplayItem::from(FormControlData {
                rect: input_rect,
                kind: FormControlKind::TextInput {
                    value: long_text.into(),
                    placeholder: String::new(),
                    password: false,
                    focused: true,
                    caret: long_text.chars().count(),
                },
                font_size: 14.0,
                disabled: false,
                face: true,
                accent: Some(custom_accent),
                ink: Color::BLACK,
            })],
            ..Default::default()
        });
        // Last drawn box is the 1px caret inside inner [16, 84].
        assert_eq!(painter.draw_box.rect_size.x, 1.0, "caret must be drawn, not culled");
        assert!(painter.draw_box.rect_pos.x >= input_rect.x + 6.0 && painter.draw_box.rect_pos.x + 1.0 <= input_rect.right() - 6.0 + 1e-3,
            "caret x {} must stay inside inner bounds", painter.draw_box.rect_pos.x);

        // NaN Range value must not produce NaN box coordinates.
        paint_one(&mut cx, &mut painter, &mut draw_list, &DisplayList {
            viewport: Size::new(200.0, 100.0),
            background: Color::TRANSPARENT,
            items: vec![DisplayItem::from(FormControlData {
                rect: Rect::new(10.0, 50.0, 120.0, 20.0),
                kind: FormControlKind::Range { value: f32::NAN, focused: false, active: false },
                font_size: 14.0,
                disabled: false,
                face: true,
                accent: None,
                ink: Color::BLACK,
            })],
            ..Default::default()
        });
        assert!(painter.draw_box.rect_pos.x.is_finite() && painter.draw_box.rect_size.x.is_finite());
    });
}
