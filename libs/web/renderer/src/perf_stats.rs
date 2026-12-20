#![forbid(unsafe_code)]

use crate::PaintStats;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheHitCounter {
    pub hits: u64,
    pub misses: u64,
    pub entries: u32,
}

impl CacheHitCounter {
    pub fn hit_rate_pct(self) -> f32 {
        let total = self.hits.saturating_add(self.misses);
        if total == 0 { 100.0 } else { (self.hits as f64 * 100.0 / total as f64) as f32 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderProfileSnapshot {
    pub paint_plan_us: u32,
    pub draw_submit_us: u32,
    pub total_raster_us: u32,
    pub paint_stats: PaintStats,
    pub glyph_width_cache: CacheHitCounter,
    pub font_metrics_cache: CacheHitCounter,
    pub font_style_cache: CacheHitCounter,
    pub image_cache: CacheHitCounter,
    pub svg_raster_cache: CacheHitCounter,
    pub web_fonts_loaded: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{wt, MakepadTextMeasurer, WebFonts, WebResourceStore, WebSurface};
    use makepad_widgets::makepad_draw::cx_draw::CxDraw;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use makepad_widgets::*;
    use std::rc::Rc;
    use wt::TextMeasurer;

    #[test]
    fn renderer_profile_snapshot_tracks_cache_hits_and_paint_stats() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            // The fonts' own caches: the second identical question is answered from them.
            let mut fonts = WebFonts::new(&mut cx);
            let store = WebResourceStore::new();
            let spec = wt::FontSpec::default();
            let ask = |cx: &mut Cx, fonts: &mut WebFonts| {
                let mut measurer = MakepadTextMeasurer::with_resources(cx, fonts, &store);
                (measurer.measure_width(&spec, "profile me"), measurer.font_metrics(&spec))
            };
            let first = ask(&mut cx, &mut fonts);
            let [width, metrics, style] = fonts.cache_counters();
            assert_eq!((width.hits, width.misses, width.entries), (0, 1, 1), "the first width is measured");
            assert_eq!((metrics.hits, metrics.misses, metrics.entries), (0, 1, 1), "the first metrics are measured");
            assert!(style.misses >= 1 && style.entries == 1, "the style is resolved once: {style:?}");
            assert_eq!(width.hit_rate_pct(), 0.0);
            assert_eq!(ask(&mut cx, &mut fonts), first, "a cached answer is the same answer");
            let [width, metrics, again] = fonts.cache_counters();
            assert_eq!((width.hits, width.misses, metrics.hits, metrics.misses), (1, 1, 1, 1));
            assert_eq!(width.hit_rate_pct(), 50.0);
            assert_eq!(again.misses, style.misses, "no style is resolved twice");
            assert_eq!(CacheHitCounter::default().hit_rate_pct(), 100.0, "an unused cache has missed nothing");

            let mut surface = cx.with_vm(|vm| WebSurface::script_new_with_default(vm));
            surface.resources().put_image_rgba(&mut cx, wt::ImageHandle(1), 1, 1, &[255, 0, 0, 255]).unwrap();
            let mut items: Vec<wt::DisplayItem> = (0..200).map(|i| wt::DisplayItem::FillRect {
                rect: wt::Rect::new((i % 20) as f32 * 30.0, (i / 20) as f32 * 30.0, 24.0, 24.0),
                color: wt::Color::rgba(i as u8, 80, 160, 255),
                radii: wt::BorderRadii::ZERO,
            }).collect();
            items.push(wt::DisplayItem::DrawImage { rect: wt::Rect::new(0.0, 0.0, 8.0, 8.0), image: wt::ImageHandle(1) });
            items.push(wt::DisplayItem::DrawImage { rect: wt::Rect::new(8.0, 0.0, 8.0, 8.0), image: wt::ImageHandle(2) });
            // Past the viewport: planned away, so the plan culls it.
            items.push(wt::DisplayItem::FillRect {
                rect: wt::Rect::new(0.0, 5000.0, 10.0, 10.0), color: wt::Color::WHITE, radii: wt::BorderRadii::ZERO,
            });
            let list = wt::DisplayList {
                viewport: wt::Size::new(800.0, 600.0),
                content_size: wt::Size::new(800.0, 6000.0),
                background: wt::Color::WHITE,
                items,
                ..Default::default()
            };
            let measured = {
                let mut measurer = surface.text_measurer(&mut cx);
                (measurer.measure_width(&spec, "on the surface"), measurer.measure_width(&spec, "on the surface"))
            };
            assert_eq!(measured.0, measured.1);

            let size = dvec2(800.0, 600.0);
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, size);
            let mut draw_list = DrawList2d::new(&mut cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draw_list.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            surface.set_display_list(&mut cx2d, Rc::new(list));
            let _ = surface.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(800.0, 600.0));

            // Nobody had read a snapshot: that draw read no clock.
            let cold = surface.render_profile_snapshot();
            assert_eq!((cold.paint_plan_us, cold.draw_submit_us, cold.total_raster_us), (0, 0, 0), "an unread surface is untimed");
            assert_eq!(cold.paint_stats, surface.paint_stats());
            assert_eq!((cold.paint_stats.items, cold.paint_stats.culled), (203, 1), "the plan's own counts");
            assert_eq!((cold.image_cache.hits, cold.image_cache.misses, cold.image_cache.entries), (1, 1, 1), "one stored picture, one absent");
            assert_eq!((cold.glyph_width_cache.hits, cold.glyph_width_cache.misses), (1, 1), "the surface's own fonts");
            assert_eq!(cold.svg_raster_cache, CacheHitCounter::default());
            assert_eq!(cold.web_fonts_loaded, 0);

            // Reading armed the next draws.
            let _ = surface.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(800.0, 600.0));
            let warm = surface.render_profile_snapshot();
            assert!(warm.total_raster_us > 0, "an armed draw of 200 boxes takes measurable time: {warm:?}");
            assert_eq!(warm.total_raster_us, warm.paint_plan_us + warm.draw_submit_us);
            assert_eq!((warm.image_cache.hits, warm.image_cache.misses), (2, 2), "counts are cumulative");
            cx2d.end_pass_sized_turtle();
            draw_list.end(&mut cx2d);
            cx2d.end_pass(&pass);
        });
    }
}
