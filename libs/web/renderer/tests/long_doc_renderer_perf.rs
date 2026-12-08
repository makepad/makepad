//! Repeatable renderer-side long-document benchmark (`plan_paint` & `DisplayListPainter::paint`
//! across 60 scroll positions on a 16,000-item / 75,000 px tall page with offscreen opacity layers).
#![forbid(unsafe_code)]

use makepad_web_renderer::makepad_widgets;
use makepad_web_renderer::painter::plan_paint_with;
use makepad_web_renderer::wt::{
    BorderRadii, BorderStyle, Color, DisplayItem, DisplayList, EdgeSizes, FontSpec, Point, Rect,
    ScrollId, Size, TextDecoration,
};
use makepad_web_renderer::{
    plan_paint_indexed, DisplayListPainter, DisplayListSpatialIndex, PlanEnv, WebResourceStore,
};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use makepad_widgets::*;
use std::time::Instant;

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

fn build_long_layered_display_list(sections: usize, scroll_y: f32) -> DisplayList {
    let mut items = Vec::with_capacity(sections * 10 + 8);
    let body_font = FontSpec { families: vec!["sans-serif".into()], size_px: 14.0, weight: 400, ..Default::default() };
    let head_font = FontSpec { families: vec!["sans-serif".into()], size_px: 16.0, weight: 700, ..Default::default() };
    items.push(DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, scroll_y) });
    for i in 0..sections {
        let y = 52.0 + (i as f32) * 184.0;
        let card = Rect::new(140.0, y, 1000.0, 172.0);
        items.push(DisplayItem::FillRect { rect: card, color: Color::rgb(246, 248, 250), radii: BorderRadii::all(6.0) });
        items.push(DisplayItem::Border {
            rect: card,
            widths: EdgeSizes::all(1.0),
            colors: [Color::rgb(208, 215, 222); 4],
            styles: [BorderStyle::Solid; 4],
            radii: BorderRadii::all(6.0),
        });
        items.push(DisplayItem::PushOpacity(0.75));
        items.push(DisplayItem::FillRect {
            rect: Rect::new(152.0, y + 8.0, 80.0, 22.0),
            color: Color::rgb(221, 244, 255),
            radii: BorderRadii::all(4.0),
        });
        items.push(DisplayItem::TextRun {
            pos: Point::new(158.0, y + 11.0),
            max_width: 68.0,
            text: format!("tag-{}", i % 16),
            font: body_font.clone(),
            color: Color::rgb(9, 105, 218),
            decoration: TextDecoration::default(),
        });
        items.push(DisplayItem::PopOpacity);
        items.push(DisplayItem::TextRun {
            pos: Point::new(244.0, y + 10.0),
            max_width: 400.0,
            text: format!("Section heading number {i}"),
            font: head_font.clone(),
            color: Color::rgb(31, 35, 40),
            decoration: TextDecoration::default(),
        });
        for row in 0..3 {
            items.push(DisplayItem::TextRun {
                pos: Point::new(156.0, y + 46.0 + (row as f32) * 26.0),
                max_width: 960.0,
                text: format!("Body line {row} in section {i}: measuring real scroll render performance."),
                font: body_font.clone(),
                color: Color::rgb(31, 35, 40),
                decoration: TextDecoration::default(),
            });
        }
    }
    // Fixed toolbar at the top.
    items.push(DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, scroll_y]));
    items.push(DisplayItem::FillRect {
        rect: Rect::new(0.0, 0.0, 1280.0, 44.0),
        color: Color::rgb(36, 41, 47),
        radii: BorderRadii::ZERO,
    });
    items.push(DisplayItem::TextRun {
        pos: Point::new(16.0, 12.0),
        max_width: 400.0,
        text: "Fixed Header Toolbar".into(),
        font: head_font,
        color: Color::WHITE,
        decoration: TextDecoration::default(),
    });
    items.push(DisplayItem::PopTransform);
    items.push(DisplayItem::PopScroll);
    DisplayList {
        viewport: Size::new(1280.0, 800.0),
        content_size: Size::new(1280.0, 52.0 + (sections as f32) * 184.0),
        background: Color::WHITE,
        items,
    }
}

#[test]
fn benchmark_renderer_long_layered_scroll() {
    let sections = 1600; // ~16,006 items, ~294,452 px tall
    let mut list = build_long_layered_display_list(sections, 0.0);
    let total_items = list.items.len();

    // 1. Direct plan_paint_with vs spatial plan_paint_indexed across 60 scroll positions.
    let env = PlanEnv { dpi: 2.0, ..PlanEnv::default() };
    let frames = 60usize;
    let mut drawn_total = 0usize;
    let t_plan = Instant::now();
    for f in 0..frames {
        let sy = (f as f32) * 400.0;
        list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, sy) };
        let n = list.items.len();
        list.items[n - 5] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, sy]);
        let plan = plan_paint_with(&list, env);
        drawn_total += plan.stats.drawn;
    }
    let plan_per_frame_ms = t_plan.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    let avg_drawn = drawn_total / frames;

    // 1b. Indexed plan_paint_indexed (one-time build + 60 scroll frames).
    list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::ZERO };
    let n = list.items.len();
    list.items[n - 5] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let t_idx_build = Instant::now();
    let spatial = DisplayListSpatialIndex::build(&list);
    let idx_build_ms = t_idx_build.elapsed().as_secs_f64() * 1000.0;

    let mut idx_drawn_total = 0usize;
    let t_idx_plan = Instant::now();
    for f in 0..frames {
        let sy = (f as f32) * 400.0;
        list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, sy) };
        let n = list.items.len();
        list.items[n - 5] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, sy]);
        let plan = plan_paint_indexed(&list, &spatial, env);
        idx_drawn_total += plan.stats.drawn;
    }
    let idx_plan_per_frame_ms = t_idx_plan.elapsed().as_secs_f64() * 1000.0 / frames as f64;
    assert_eq!(drawn_total, idx_drawn_total);

    // Exact equivalence spot-check.
    let full_ref = plan_paint_with(&list, env);
    let idx_ref = plan_paint_indexed(&list, &spatial, env);
    assert_eq!(full_ref.ops, idx_ref.ops);
    assert_eq!(full_ref.layers, idx_ref.layers);
    assert_eq!(full_ref.stats, idx_ref.stats);

    // 2. Full DisplayListPainter::paint vs paint_with_index on Cx2d across 20 scroll frames.
    on_test_cx(move || {
        let mut cx = checkout_test_cx(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let store = WebResourceStore::new();
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(1280.0, 800.0);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let paint_once = |cx: &mut Cx, painter: &mut DisplayListPainter, draw_list: &mut DrawList2d,
                          list: &DisplayList, idx: Option<&DisplayListSpatialIndex>| {
            paint_frame(cx, painter, draw_list, &pass, list, idx, &store);
        };

        // Warm once.
        paint_once(&mut cx, &mut painter, &mut draw_list, &list, Some(&spatial));

        let paint_frames = 20usize;
        let t_paint = Instant::now();
        for f in 0..paint_frames {
            let sy = (f as f32) * 200.0;
            list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, sy) };
            let n = list.items.len();
            list.items[n - 5] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, sy]);
            paint_once(&mut cx, &mut painter, &mut draw_list, &list, None);
        }
        let paint_per_frame_ms = t_paint.elapsed().as_secs_f64() * 1000.0 / paint_frames as f64;

        let t_idx_paint = Instant::now();
        for f in 0..paint_frames {
            let sy = (f as f32) * 200.0;
            list.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0.0, sy) };
            let n = list.items.len();
            list.items[n - 5] = DisplayItem::PushTransform([1.0, 0.0, 0.0, 1.0, 0.0, sy]);
            paint_once(&mut cx, &mut painter, &mut draw_list, &list, Some(&spatial));
        }
        let idx_paint_per_frame_ms = t_idx_paint.elapsed().as_secs_f64() * 1000.0 / paint_frames as f64;
        assert!(painter.stats.drawn > 0);
        eprintln!(
            "RENDERER_LONG_BENCH total_items={total_items} avg_drawn={avg_drawn} \
             idx_build_ms={idx_build_ms:.3} plan_frame_ms={plan_per_frame_ms:.3} \
             idx_plan_frame_ms={idx_plan_per_frame_ms:.3} \
             full_paint_frame_ms={paint_per_frame_ms:.3} \
             idx_paint_frame_ms={idx_paint_per_frame_ms:.3}"
        );
    });
}

fn paint_frame(cx: &mut Cx, painter: &mut DisplayListPainter, draw_list: &mut DrawList2d,
               pass: &DrawPass, list: &DisplayList, index: Option<&DisplayListSpatialIndex>, store: &WebResourceStore) {
    let event = DrawEvent::default();
    let mut draw = CxDraw::new(cx, &event);
    let mut cx2d = Cx2d::new(&mut draw);
    cx2d.begin_pass(pass, Some(2.0));
    draw_list.begin_always(&mut cx2d);
    cx2d.begin_root_turtle(dvec2(list.viewport.width as f64, list.viewport.height as f64), Layout::flow_down());
    painter.paint_with_index(&mut cx2d, dvec2(0.0, 0.0), list, index, store);
    cx2d.end_pass_sized_turtle();
    draw_list.end(&mut cx2d);
    cx2d.end_pass(pass);
}

/// Both arms install the replacement and paint it with the same windowed planner.
/// Alternate their order and prepare list payloads outside the timed interval.
#[test]
fn benchmark_web_surface_scroll_updates() {
    use makepad_web_renderer::can_reuse_for_scroll_update;
    use std::time::Duration;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let store = WebResourceStore::new();
        let mut prev = build_long_layered_display_list(1600, 0.);
        let mut next = prev.clone();
        let fixed = prev.items.len() - 5;
        let mut arms = std::array::from_fn::<_, 2, _>(|_| {
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, dvec2(1280., 800.));
            let mut draws = DrawList2d::new(&mut cx);
            let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
            let idx = DisplayListSpatialIndex::build(&prev);
            paint_frame(&mut cx, &mut painter, &mut draws, &pass, &prev, Some(&idx), &store);
            (pass, draws, painter, idx)
        });
        let mut install = [Duration::ZERO; 2];
        let mut total = [Duration::ZERO; 2];
        for f in 1..=60 {
            let sy = f as f32 * 400.;
            let scroll = Point::new(0., sy);
            next.items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: scroll };
            next.items[fixed] = DisplayItem::PushTransform([1., 0., 0., 1., 0., sy]);
            for i in [f % 2, (f + 1) % 2] {
                let (pass, draws, painter, index) = &mut arms[i];
                let t = Instant::now();
                if i == 0 {
                    *index = DisplayListSpatialIndex::build(&next);
                } else {
                    assert!(can_reuse_for_scroll_update(&prev, &next, index));
                    index.apply_scroll_update(scroll, &next.items);
                }
                install[i] += t.elapsed();
                paint_frame(&mut cx, painter, draws, pass, &next, Some(index), &store);
                total[i] += t.elapsed();
            }
            assert_eq!(arms[0].2.stats, arms[1].2.stats);
            std::mem::swap(&mut prev, &mut next);
        }
        let us = |d: Duration| d.as_secs_f64() * 1e6 / 60.;
        eprintln!("RENDERER_SCROLL_UPDATE frames=60 items={} fresh_install_us={:.3} reuse_install_us={:.3} fresh_frame_us={:.3} reuse_frame_us={:.3} speedup={:.3}",
            prev.items.len(), us(install[0]), us(install[1]), us(total[0]), us(total[1]), us(total[0]) / us(total[1]));
    });
}
