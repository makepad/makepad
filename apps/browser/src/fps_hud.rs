//! Browser display intervals, with the native engine's contribution to each frame.
#![forbid(unsafe_code)]

use crate::{tabs::TabId, WebView};
use makepad_web_runtime::PerfFrameSample;
use makepad_widgets::makepad_draw::text::layouter::LaidoutText;
use makepad_widgets::*;
use std::collections::VecDeque;
use std::fmt::Write;
use std::rc::Rc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.FpsHud = set_type_default() do #(FpsHud::register_widget(vm)){
        width: 252 height: 104 visible: false
        card +: {pixel: fn() {
            let sdf = Sdf2d.viewport(self.pos * self.rect_size)
            sdf.box(0.0, 0.0, self.rect_size.x, self.rect_size.y, 6.0)
            return sdf.fill(#x121923ec)
        }}
        header +: {color: #xf2f5f9 text_style: theme.font_code{font_size: 8.5}}
        label +: {text_style: theme.font_code{font_size: 7}}
    }
}

const CAPACITY: usize = 120;
/// Seconds between header updates: numbers that change on every frame can't be read.
const HEADER_INTERVAL: f64 = 0.25;
const HITCH_MS: f64 = 33.3;
const VSYNC_60_MS: f64 = 16.7;
const PHASE_COLORS: [u32; 8] = [
    0xb57d4fff, 0xb785e9ff, 0x6795efff, 0x7bb65fff,
    0x44b7b2ff, 0xe9ae4fff, 0x8c939bff, 0x57616bff,
];
const VSYNC_WAIT: u32 = 0x2b3848ff;
const STALL: u32 = 0xff5252ff;

// The Performance pane's stack, in milliseconds. Phase clocks can overlap.
fn phase_stack(frame: &PerfFrameSample) -> [f64; 8] {
    let p = &frame.phases;
    let us = f64::from;
    let mut groups = [
        us(p.html_parse_us) + us(p.dom_reconcile_us),
        us(p.style_engine_us) + us(p.style_recalc_us),
        us(p.layout_total_us),
        us(p.paint_build_us),
        us(p.raster_plan_us) + us(p.raster_draw_us) + us(p.gpu_upload_us),
        us(p.js_exec_us) + us(p.js_gc_us),
        us(p.net_wait_us),
        0.,
    ];
    let sum: f64 = groups.iter().sum();
    let total = us(frame.frame_total_us);
    groups[7] = (total - sum).max(0.);
    let scale = if sum > total { total / sum } else { 1. };
    groups.map(|v| v * scale / 1000.)
}

struct HudSample {
    dt_ms: f64,
    native: Option<[f64; 8]>,
}

impl HudSample {
    /// Normal vsync wait within a 60 Hz frame budget after native engine work.
    fn wait_ms(&self, runtime_ms: f64) -> f64 {
        (self.dt_ms.min(VSYNC_60_MS) - runtime_ms).max(0.)
    }

    /// Unattributed time past the 60 Hz budget (e.g. hal/GPU stalls outside the runtime timer).
    fn stall_ms(&self, runtime_ms: f64) -> f64 {
        (self.dt_ms - runtime_ms.max(VSYNC_60_MS)).max(0.)
    }
}

#[derive(Default)]
struct History {
    samples: VecDeque<HudSample>,
    last_time: Option<f64>,
    last_seen_revision: Option<(TabId, u64)>,
    last_seen_frame_seq: Option<u64>,
    // Index of the bar whose renderer timings can still be filled in after draw.
    native_bar: Option<usize>,
}

impl History {
    fn record_time(&mut self, now: f64) -> bool {
        let prev = self.last_time;
        self.last_time = now.is_finite().then_some(now);
        let Some(prev) = prev else { return false };
        let dt = now - prev;
        if !(dt > 0. && dt <= 2.) {
            return false;
        }
        if self.samples.len() == CAPACITY {
            self.samples.pop_front();
            self.native_bar = self.native_bar.and_then(|i| i.checked_sub(1));
        }
        self.samples.push_back(HudSample { dt_ms: dt * 1000., native: None });
        true
    }

    fn observe_perf(&mut self, key: Option<(TabId, u64)>, frames: &[PerfFrameSample], added: bool) {
        let same_tab = self.last_seen_revision.map(|r| r.0) == key.map(|r| r.0);
        self.last_seen_revision = key;
        let latest = frames.last();
        let seq = latest.map(|f| f.frame_seq);
        if same_tab {
            // A draw can revise the old bar even if another web frame also ran this tick.
            if let (Some(i), Some(prev)) = (self.native_bar, self.last_seen_frame_seq) {
                if let Some(frame) = frames.iter().rev().find(|f| f.frame_seq <= prev).filter(|f| f.frame_seq == prev) {
                    self.samples[i].native = Some(phase_stack(frame));
                }
            }
        }
        if !same_tab || seq != self.last_seen_frame_seq {
            self.native_bar = None;
            if added && same_tab {
                if let (Some(bar), Some(frame)) = (self.samples.back_mut(), latest) {
                    bar.native = Some(phase_stack(frame));
                    self.native_bar = Some(self.samples.len() - 1);
                }
            }
        }
        self.last_seen_frame_seq = seq;
    }

    fn stats(&self) -> (f64, f64, usize) {
        let mut elapsed = 0.;
        let mut frames = 0;
        let mut peak: f64 = 0.;
        let mut hitches = 0;
        let window_ms = if self.samples.back().is_some_and(|s| s.dt_ms >= 250.) { 250. } else { 750. };
        for bar in self.samples.iter().rev() {
            if elapsed < window_ms {
                elapsed += bar.dt_ms;
                frames += 1;
            }
            peak = peak.max(bar.dt_ms);
            hitches += usize::from(bar.dt_ms > HITCH_MS);
        }
        let fps = if frames == 0 { 0. } else { 1000. * f64::from(frames) / elapsed };
        (fps, peak, hitches)
    }
}

fn ceiling(peak: f64) -> f64 {
    peak.clamp(HITCH_MS, 66.7)
}

fn wall_color(ms: f64) -> u32 {
    if ms <= 1000. / 120. { 0x46d37aff } else if ms <= 16.7 { 0x38bdf8ff }
    else if ms <= HITCH_MS { 0xe9ae4fff } else { 0xe66554ff }
}

/// The shown page's compositor numbers, as the HUD's second line reads them (`WebView::page_telemetry`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PageTelemetry {
    /// How often the page commits frames now (0 when it has gone quiet), and its last interval.
    pub commit_hz: f64,
    pub commit_ms: f64,
    pub commit_count: u64,
    /// Wheels the compositor scrolled by itself, and those the page took.
    pub async_hits: u64,
    pub fallback_hits: u64,
}

#[derive(Script, ScriptHook, Widget)]
pub struct FpsHud {
    #[uid] uid: WidgetUid,
    #[source] source: ScriptObjectRef,
    #[walk] walk: Walk,
    #[live] #[visible] visible: bool,
    #[rust] #[redraw] area: Area,
    #[live] card: DrawQuad,
    #[live] ink: DrawColor,
    #[live] header: DrawText,
    #[live] label: DrawText,
    #[rust] draw_list: Option<DrawList2d>,
    #[rust] next_frame: NextFrame,
    #[rust] history: History,
    #[rust] title: String,
    /// The page's line under the title, from `page` as it was at the last header layout.
    #[rust] page_line: String,
    #[rust] page: Option<PageTelemetry>,
    /// The header and the page line laid out, paired with whether any frame sample had arrived yet.
    #[rust] heading: Option<(bool, Rc<LaidoutText>, Rc<LaidoutText>)>,
    /// Monotonic frame time accumulated since the last header layout.
    #[rust] header_elapsed_s: f64,
}

impl FpsHud {
    pub(crate) fn set_hud_visible(&mut self, cx: &mut Cx, visible: bool) {
        if self.visible == visible { return; }
        self.set_visible(cx, visible);
        self.history = History::default();
        self.heading = None;
        self.header_elapsed_s = 0.;
        self.next_frame = if visible { cx.new_next_frame() } else { NextFrame::default() };
    }

    pub(crate) fn tick(&mut self, cx: &mut Cx, event: &NextFrameEvent, web: &WebView) {
        if !self.visible || !event.set.contains(&self.next_frame) { return; }
        let added = self.history.record_time(event.time);
        if added {
            if let Some(bar) = self.history.samples.back() {
                self.header_elapsed_s += bar.dt_ms / 1000.;
            }
        }
        // The shown tab's frames bring their perf samples along: reading them never asks its site.
        let perf = web.active_perf();
        let revision = perf.map(|(id, revision, _)| (id, revision));
        if self.history.last_seen_revision != revision {
            self.history.observe_perf(revision, perf.map_or(&[], |p| p.2), added);
        }
        // The page's numbers are read only when the header is laid out again.
        if self.heading.is_none() || self.header_elapsed_s >= HEADER_INTERVAL {
            self.page = web.page_telemetry();
        }
        self.next_frame = cx.new_next_frame();
        if added {
            if let Some(list) = &self.draw_list { list.redraw(cx); }
        }
    }

    /// The header, laid out again every `HEADER_INTERVAL` of monotonic frame time and kept out of
    /// the font caches, which would otherwise keep every reading the HUD ever showed.
    fn heading(&mut self, cx: &mut Cx, (fps, peak, hitches): (f64, f64, usize)) -> (Rc<LaidoutText>, Rc<LaidoutText>) {
        let has_samples = !self.history.samples.is_empty();
        if let Some((had_samples, heading, page)) = &self.heading {
            if *had_samples == has_samples && (!has_samples || self.header_elapsed_s < HEADER_INTERVAL) {
                return (heading.clone(), page.clone());
            }
        }
        self.page_line.clear();
        match self.page {
            Some(p) => {
                let _ = write!(self.page_line, "Page {:.0} Hz ({:.1} ms) · Scroll {}f/{}s", p.commit_hz, p.commit_ms, p.async_hits, p.fallback_hits);
            }
            None => self.page_line.push_str("Page · no frames"),
        }
        let page = self.label.layout_uncached(cx, 0., 0., None, false, Align::default(), &self.page_line);
        self.title.clear();
        if let Some(bar) = self.history.samples.back() {
            let _ = write!(self.title, "{fps:.1} FPS · {:.1} ms · max {peak:.1} ms ({hitches})", bar.dt_ms);
        } else {
            self.title.push_str("FPS · waiting for a frame");
        }
        let heading = self.header.layout_uncached(cx, 0., 0., None, false, Align::default(), &self.title);
        self.heading = Some((has_samples, heading.clone(), page.clone()));
        self.header_elapsed_s = 0.;
        (heading, page)
    }

    fn draw_chart(&mut self, cx: &mut Cx2d, r: Rect) {
        let stats = self.history.stats();
        let peak = stats.1;
        let x = r.pos.x + 7.;
        let (heading, page) = self.heading(cx, stats);
        // Keep both the peak and the count legible even with four-digit hiccups.
        self.header.font_scale = ((r.size.x - 14.) as f32 / heading.size_in_lpxs.width.max(1.)).clamp(0., 1.);
        self.header.draw_walk_laidout(cx, Walk::fit().with_abs_pos(dvec2(x, r.pos.y + 4.)), &heading);
        self.label.color = Vec4f::from_u32(0xb8c2ceff);
        self.label.draw_walk_laidout(cx, Walk::fit().with_abs_pos(dvec2(x, r.pos.y + 19.)), &page);
        let top = r.pos.y + 34.;
        let bottom = r.pos.y + r.size.y - 19.;
        let width = (r.size.x - 42.).max(0.);
        let range = ceiling(peak);
        let height = bottom - top;
        let dx = width / CAPACITY as f64;
        let mut bx = x + dx * (CAPACITY - self.history.samples.len()) as f64;
        self.ink.begin_many_instances(cx);
        for bar in &self.history.samples {
            let mut used = 0.;
            let mut segment = |ms: f64, color: u32| {
                let base = used;
                used = (used + ms).min(range);
                if used > base {
                    self.ink.color = Vec4f::from_u32(color);
                    self.ink.draw_abs(cx, Rect {
                        pos: dvec2(bx, bottom - height * used / range),
                        size: dvec2(dx * 0.87, height * (used - base) / range),
                    });
                }
            };
            if let Some(phases) = bar.native {
                let runtime_ms: f64 = phases.iter().sum();
                // When clocks overlap display intervals, keep the bar's wall-clock height.
                let scale = if runtime_ms > bar.dt_ms { bar.dt_ms / runtime_ms } else { 1. };
                for (ms, color) in phases.into_iter().zip(PHASE_COLORS) { segment(ms * scale, color); }
                segment(bar.wait_ms(runtime_ms), VSYNC_WAIT);
                segment(bar.stall_ms(runtime_ms), STALL);
            } else {
                segment(bar.dt_ms, wall_color(bar.dt_ms));
            }
            if bar.dt_ms > range {
                self.ink.color = Vec4f::from_u32(0xff4d4dff);
                self.ink.draw_abs(cx, Rect { pos: dvec2(bx, top), size: dvec2(dx, 2.) });
            }
            bx += dx;
        }
        self.ink.end_many_instances(cx);
        let mut prev_label = bottom + 8.;
        for (ms, text, line, color) in [
            (8.3, "8.3", 0x6eedac77, 0x8decbaff),
            (16.7, "16.7", 0x77ae8588, 0xa2c7abff),
            (33.3, "33.3", 0xe9ae4f77, 0xe9bf7bff),
        ] {
            let y = bottom - height * ms / range;
            self.ink.color = Vec4f::from_u32(line);
            self.ink.draw_abs(cx, Rect { pos: dvec2(x, y), size: dvec2(width, 1.) });
            self.label.color = Vec4f::from_u32(color);
            let label_y = (y - 5.).min(prev_label - 10.);
            self.label.draw_abs(cx, dvec2(x + width + 3., label_y), text);
            prev_label = label_y;
        }
        for (offset, text, color) in [
            (0., "HTML", PHASE_COLORS[0]), (31., "Style", PHASE_COLORS[1]),
            (66., "Layout", PHASE_COLORS[2]), (108., "Paint", PHASE_COLORS[3]),
            (145., "GPU", PHASE_COLORS[4]), (172., "JS", PHASE_COLORS[5]), (194., "Stall", STALL),
        ] {
            self.label.color = Vec4f::from_u32(color);
            self.label.draw_abs(cx, dvec2(x + offset, bottom + 3.), text);
        }
    }
}

impl Widget for FpsHud {
    // All input belongs to the underlying viewport. App ticks us after WebView handles the frame.
    fn handle_event(&mut self, _: &mut Cx, _: &Event, _: &mut Scope) {}

    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        if !self.visible { return DrawStep::done(); }
        let list = self.draw_list.get_or_insert_with(|| DrawList2d::new(cx));
        cx.draw_lists[list.id()].input_transparent = true;
        if list.begin(cx, walk).is_not_redrawing() {
            cx.walk_turtle_with_area(&mut self.area, walk);
            return DrawStep::done();
        }
        cx.begin_turtle(walk, Layout::default());
        let rect = cx.turtle().rect();
        self.card.draw_abs(cx, rect);
        self.draw_chart(cx, rect);
        cx.end_turtle_with_area(&mut self.area);
        self.draw_list.as_mut().unwrap().end(cx);
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::makepad_draw::text::fonts::Fonts;
    use std::cell::RefCell;

    #[test]
    fn rolling_rate_counts_real_hitches_and_forgets_evicted_frames() {
        let mut h = History::default();
        for hz in [60., 120.] {
            for i in 0..=CAPACITY {
                h.record_time(i as f64 / hz);
            }
            assert!((h.stats().0 - hz).abs() < 1e-8);
            assert_eq!(h.stats().2, 0);
            assert_eq!(ceiling(h.stats().1), 33.3);
        }
        h.record_time(1.25);
        assert_eq!(h.stats(), (4., 250., 1));
        h.record_time(2.25);
        assert_eq!(h.stats(), (1., 1000., 2));
        assert_eq!(ceiling(h.stats().1), 66.7);
        assert_eq!(ceiling(51.), 51.);
        for i in 1..=CAPACITY {
            h.record_time(2.25 + i as f64 / 120.);
        }
        assert_eq!(h.samples.len(), CAPACITY);
        assert_eq!(h.stats().2, 0);
        assert!((h.stats().1 - 1000./120.).abs() < 1e-8);
    }

    #[test]
    fn suspend_and_invalid_clocks_reset_the_baseline_but_keep_real_hitches() {
        let mut h = History::default();
        assert!(!h.record_time(10.));
        assert!(h.record_time(12.));
        assert_eq!(h.stats(), (0.5, 2000., 1));
        assert!(!h.record_time(15.) && !h.record_time(f64::INFINITY));
        assert!(!h.record_time(20.) && !h.record_time(20.));
        assert!(!h.record_time(f64::NAN) && !h.record_time(30.));
        assert_eq!(h.samples.len(), 1);
        assert!(h.record_time(30.016));
        assert_eq!(h.stats().1, 2000.);
    }

    #[test]
    fn late_raster_revises_the_original_bar_including_its_stall_cap() {
        let mut h = History::default();
        let key = |n| Some((TabId(1), n));
        h.record_time(0.);
        h.observe_perf(key(0), &[], false);
        let mut frame = PerfFrameSample { frame_seq: 10, frame_total_us: 2000, ..Default::default() };
        frame.phases.layout_total_us = 1000;
        h.record_time(0.100);
        h.observe_perf(key(1), std::slice::from_ref(&frame), true);
        let first = &h.samples[0];
        let phases = first.native.unwrap();
        assert_eq!((phases[2], phases[7], first.wait_ms(phases.iter().sum()), first.stall_ms(phases.iter().sum())), (1., 1., 14.7, 83.3));
        h.record_time(0.116);
        frame.frame_total_us += 4000;
        frame.phases.gpu_upload_us = 4000;
        h.observe_perf(key(2), std::slice::from_ref(&frame), true);
        let first = &h.samples[0];
        let phases = first.native.unwrap();
        assert_eq!((phases[4], first.wait_ms(phases.iter().sum()), first.stall_ms(phases.iter().sum())), (4., 10.7, 83.3));
        assert!(h.samples[1].native.is_none(), "an idle display frame keeps its wall-time color");

        // A healthy 120 Hz or 60 Hz frame draws zero alarm red for vsync wait.
        let healthy = HudSample { dt_ms: 8.3, native: Some([0., 0., 1., 0., 0., 0., 0., 0.]) };
        assert!((healthy.wait_ms(1.0) - 7.3).abs() < 1e-10 && healthy.stall_ms(1.0) == 0.);

        frame.phases.html_parse_us = 7000;
        let next = PerfFrameSample { frame_seq: 11, frame_total_us: 500, ..Default::default() };
        h.record_time(0.132);
        h.observe_perf(key(3), &[frame, next.clone()], true);
        assert_eq!(h.samples[2].native.unwrap()[7], 0.5);
        let revised = h.samples[0].native.unwrap();
        assert!(revised[0] > 0. && (revised.iter().sum::<f64>() - 6.).abs() < 1e-10);
        h.record_time(0.148);
        h.observe_perf(Some((TabId(2), 3)), &[next], true);
        assert!(h.samples[3].native.is_none(), "switching tabs does not import old timings");
    }

    /// The app with its HUD shown over an about:blank tab, and a draw of the page and the HUD.
    fn app_with_hud(cx: &mut Cx, size: Vec2d) -> (crate::App, impl FnMut(&mut Cx, &DrawEvent)) {
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        app.with_webview(cx, |cx, w| {
            w.native = Some(crate::native_backend::NativeBackend::new_with_profile_dir(w.widget_uid(), false, None));
            w.new_tab(cx, "about:blank", true);
        }).unwrap();
        app.set_fps_hud(cx, true);
        let page = app.ui.view(cx, ids!(page_layer));
        let layer = app.ui.widget(cx, ids!(fps_layer));
        let pass = DrawPass::new(cx);
        let mut root = DrawList2d::new(cx);
        pass.set_size(cx, size);
        let draw = move |cx: &mut Cx, event: &DrawEvent| {
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(&pass, None);
            root.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_overlay());
            page.draw_all(&mut cx, &mut Scope::empty());
            layer.draw_all(&mut cx, &mut Scope::empty());
            cx.end_pass_sized_turtle();
            root.end(&mut cx);
            cx.end_pass(&pass);
        };
        (app, draw)
    }

    /// Ticks the HUD with a display frame at `time`.
    fn tick(cx: &mut Cx, app: &mut crate::App, hud: &WidgetRef, time: f64) {
        let mut h = hud.borrow_mut::<FpsHud>().unwrap();
        let frame = NextFrameEvent { time, set: [h.next_frame].into_iter().collect(), ..Default::default() };
        app.with_webview(cx, |cx, w| h.tick(cx, &frame, w)).unwrap();
    }

    #[test]
    fn hud_tick_records_only_its_own_draw_list() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let size = dvec2(640., 320.);
        let (mut app, mut draw) = app_with_hud(&mut cx, size);
        let page = app.ui.view(&cx, ids!(page_layer));
        let hud = app.ui.widget(&cx, ids!(fps_hud));
        draw(&mut cx, &DrawEvent::default());
        let page_id = page.borrow().unwrap().draw_list_id().unwrap();
        let hud_id = hud.borrow::<FpsHud>().unwrap().draw_list.as_ref().unwrap().id();
        let page_record = cx.draw_lists[page_id].recording_gen;
        let hud_record = cx.draw_lists[hud_id].recording_gen;
        let rect = hud.area().rect(&cx);
        assert_eq!(rect.pos, dvec2(size.x - 260., 8.), "graph sits inside the viewport's top right");
        assert!(cx.draw_lists[hud_id].input_transparent);
        cx.new_draw_event = DrawEvent::default();
        for time in [1., 1.016] {
            tick(&mut cx, &mut app, &hud, time);
        }
        let event = std::mem::take(&mut cx.new_draw_event);
        assert!(event.draw_list_will_redraw(&cx, hud_id));
        assert!(!event.draw_list_will_redraw(&cx, page_id));
        draw(&mut cx, &event);
        assert_ne!(cx.draw_lists[hud_id].recording_gen, hud_record);
        assert_eq!(cx.draw_lists[page_id].recording_gen, page_record, "the native page kept its recorded draw");
        cx.new_draw_event = DrawEvent::default();
        app.with_webview(&mut cx, |cx, w| w.redraw(cx)).unwrap();
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, page_id), "page changes still reach the retained list");
    }

    #[test]
    fn fps_hud_throttles_header_reformat_and_preserves_stats() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let (mut app, mut draw) = app_with_hud(&mut cx, dvec2(640., 320.));
        let hud = app.ui.widget(&cx, ids!(fps_hud));
        let heading = |hud: &WidgetRef| {
            let h = hud.borrow::<FpsHud>().unwrap();
            (h.heading.as_ref().unwrap().1.clone(), h.title.clone())
        };
        draw(&mut cx, &DrawEvent::default());
        cx.new_draw_event = DrawEvent::default();
        assert_eq!(heading(&hud).1, "FPS · waiting for a frame");
        let mut tick_and_draw = |cx: &mut Cx, time: f64| {
            tick(cx, &mut app, &hud, time);
            let event = std::mem::take(&mut cx.new_draw_event);
            draw(cx, &event);
        };
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let layout_cache_bytes = || fonts.borrow().memory_bytes().layout_cache_bytes;
        let cached = layout_cache_bytes();

        // A second at 120 Hz on a jittery clock: a new reading on nearly every frame.
        let (mut time, mut shown, mut layouts, mut last_layout_elapsed) = (1., heading(&hud).0, 0, 0.0f64);
        let mut elapsed_total = 0.0f64;
        for i in 0..120 {
            let dt = 1. / 120. + f64::from(i % 5) * 0.0004;
            time += dt;
            if i > 0 {
                elapsed_total += dt;
            }
            tick_and_draw(&mut cx, time);
            let now = heading(&hud).0;
            if !Rc::ptr_eq(&shown, &now) {
                if layouts > 0 {
                    assert!(elapsed_total - last_layout_elapsed >= HEADER_INTERVAL - 1e-12);
                }
                last_layout_elapsed = elapsed_total;
                layouts += 1;
            }
            shown = now;
        }
        assert!((4..=5).contains(&layouts), "the header was laid out {layouts} times in ~1.1 s");
        assert_eq!(layout_cache_bytes(), cached, "the readings stay out of the layout cache");

        // A clock rollback must not bypass the 250 ms header interval.
        let before_rollback = heading(&hud).0;
        tick_and_draw(&mut cx, 0.5);
        tick_and_draw(&mut cx, 0.51);
        assert!(Rc::ptr_eq(&before_rollback, &heading(&hud).0), "clock rollback did not force immediate reformat");

        // A hitch counts in the chart's range at once, and reaches the header within its interval.
        time = 0.51 + 0.1;
        tick_and_draw(&mut cx, time);
        let (_, peak, hitches) = hud.borrow::<FpsHud>().unwrap().history.stats();
        assert!((peak - 100.).abs() < 1e-6 && hitches == 1);
        for _ in 0..30 {
            time += 1. / 120.;
            tick_and_draw(&mut cx, time);
        }
        let title = heading(&hud).1;
        assert!(title.ends_with("max 100.0 ms (1)"), "the header shows the stats: {title}");
    }

    #[test]
    fn hud_reads_the_tabs_cached_perf_without_asking_its_site() {
        use makepad_web_runtime::{CommittedFrame, SiteEvent, SiteQuery};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let (mut app, _draw) = app_with_hud(&mut cx, dvec2(640., 320.));
        let hud = app.ui.widget(&cx, ids!(fps_hud));
        tick(&mut cx, &mut app, &hud, 1.);
        let mut commits = 0;
        app.with_webview(&mut cx, |cx, w| {
            commits = w.native_surface.compositor().commit_count;
            let id = w.active_id().unwrap();
            let native = w.native.as_mut().unwrap();
            let (key, wire) = (native.tabs[&id].site_key.clone(), native.tabs[&id].wire_id);
            // The site's thread ends: any question to it now fails, so the HUD must not ask.
            native.transports[&key].transport.terminate();
            let mut sample = PerfFrameSample { frame_seq: 7, frame_total_us: 3000, ..Default::default() };
            sample.phases.layout_total_us = 2000;
            let frame = CommittedFrame {
                tab_id: wire, nav_epoch: 1, viewport: makepad_web_renderer::wt::Size::new(640., 320.), dpi: 1.,
                content_size: makepad_web_renderer::wt::Size::new(640., 320.), perf: Some((sample, Default::default())),
                ..Default::default()
            };
            native.site_event(cx, &mut w.native_surface, &key, SiteEvent::Frame(frame));
            assert!(native.query_tab(id, SiteQuery::A11yPageState, std::time::Duration::from_millis(50)).is_err());
        }).unwrap();
        tick(&mut cx, &mut app, &hud, 1.016);
        let h = hud.borrow::<FpsHud>().unwrap();
        let bar = h.history.samples.back().unwrap();
        assert_eq!(bar.native.map(|phases| phases[2]), Some(2.), "the bar shows the frame's cached layout time");
        assert_eq!(h.page.map(|p| (p.commit_count, p.async_hits, p.fallback_hits)), Some((commits + 1, 0, 0)),
            "the page line reads the compositor's own count of the frame, also without its site");
    }

    #[test]
    fn hiding_the_hud_stops_ticks_and_reopening_starts_fresh() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        let widget = app.ui.widget(&cx, ids!(fps_hud));
        assert!(!widget.visible());
        app.set_fps_hud(&mut cx, true);
        let old_frame = {
            let mut hud = widget.borrow_mut::<FpsHud>().unwrap();
            assert!(hud.visible() && cx.next_frame_is_pending(hud.next_frame));
            hud.history.record_time(0.);
            hud.history.record_time(1.);
            hud.next_frame
        };
        app.set_fps_hud(&mut cx, false);
        let requests = cx.next_frame_id();
        app.with_webview(&mut cx, |cx, w| {
            let mut hud = widget.borrow_mut::<FpsHud>().unwrap();
            hud.tick(cx, &NextFrameEvent { time: 2., set: [old_frame].into_iter().collect(), ..Default::default() }, w);
            assert!(!hud.visible() && hud.history.samples.is_empty() && hud.history.last_time.is_none());
            assert_eq!(cx.next_frame_id(), requests);
        }).unwrap();
        app.set_fps_hud(&mut cx, true);
        let hud = widget.borrow::<FpsHud>().unwrap();
        assert_ne!(hud.next_frame, old_frame);
        assert!(hud.history.last_time.is_none());
    }
}
