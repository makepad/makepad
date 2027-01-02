//! The Performance panel's data: what each frame cost by engine phase, a rolling window of
//! the last frames with its percentiles, and deep recordings (layout time per formatting
//! context, the slowest boxes, the selectors matched most, scripts that force layouts).
//!
//! Cost: with monitoring and recording both off nothing here runs but a test of two flags
//! per phase: no clock is read and nothing is counted. Monitoring reads the clock twice per
//! phase and keeps 120 samples. Recording adds the layout profiler and the selector counters.
#![forbid(unsafe_code)]

use crate::js_host::WebHost;
use crate::tree_build::dom_node;
use crate::PageSession;
use makepad_web_css::{HotSelectorStat, StyleEngine};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::{LayoutContextKind, LayoutProfile};
use std::cmp::Reverse;
use std::collections::VecDeque;
use std::fmt::Write;
use std::time::Instant;

/// Frames in the rolling window.
pub(crate) const ROLLING_FRAMES: usize = 120;
/// Slowest boxes and hottest selectors a recording keeps.
const TOP_K: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FramePhaseTimings {
    pub html_parse_us: u32,
    pub dom_reconcile_us: u32,
    pub style_engine_us: u32,
    pub style_recalc_us: u32,
    pub style_parallel_threads: u8,
    pub layout_build_us: u32,
    pub layout_bfc_us: u32,
    pub layout_flex_us: u32,
    pub layout_grid_us: u32,
    pub layout_ifc_us: u32,
    pub layout_table_us: u32,
    pub layout_subframes_us: u32,
    pub layout_total_us: u32,
    pub paint_build_us: u32,
    pub raster_plan_us: u32,
    pub raster_draw_us: u32,
    pub gpu_upload_us: u32,
    pub js_exec_us: u32,
    pub js_timers_us: u32,
    pub js_raf_us: u32,
    pub js_microtasks_us: u32,
    pub js_gc_us: u32,
    pub net_wait_us: u32,
}

impl FramePhaseTimings {
    /// Engine time of the frame: every phase on the page's thread plus its raster. The parts
    /// of a layout (`layout_build_us`, the formatting contexts, `layout_subframes_us`) are
    /// inside `layout_total_us`, and a layout that script forced is inside the script's time too.
    pub fn total_engine_us(&self) -> u32 {
        [self.html_parse_us, self.dom_reconcile_us, self.style_engine_us, self.style_recalc_us, self.layout_total_us,
            self.paint_build_us, self.raster_plan_us, self.raster_draw_us, self.gpu_upload_us, self.js_exec_us,
            self.js_timers_us, self.js_raf_us, self.js_microtasks_us, self.js_gc_us]
            .iter().fold(0u32, |sum, &us| sum.saturating_add(us))
    }

    /// The phases as spans that follow each other on the page's thread, for the trace.
    fn spans(&self) -> [(&'static str, u32); 20] {
        let parts = [self.layout_build_us, self.layout_bfc_us, self.layout_flex_us, self.layout_grid_us,
            self.layout_ifc_us, self.layout_table_us, self.layout_subframes_us];
        let other = parts.iter().fold(self.layout_total_us, |left, &us| left.saturating_sub(us));
        [("html_parse", self.html_parse_us), ("dom_reconcile", self.dom_reconcile_us),
            ("style_engine", self.style_engine_us), ("style_recalc", self.style_recalc_us),
            ("layout_build", self.layout_build_us), ("layout_bfc", self.layout_bfc_us),
            ("layout_flex", self.layout_flex_us), ("layout_grid", self.layout_grid_us),
            ("layout_ifc", self.layout_ifc_us), ("layout_table", self.layout_table_us),
            ("layout_subframes", self.layout_subframes_us), ("layout_other", other),
            ("paint_build", self.paint_build_us), ("raster", self.raster_plan_us.saturating_add(self.raster_draw_us)),
            ("gpu_upload", self.gpu_upload_us), ("js_exec", self.js_exec_us), ("js_timers", self.js_timers_us),
            ("js_raf", self.js_raf_us), ("js_microtasks", self.js_microtasks_us), ("js_gc", self.js_gc_us)]
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerfFrameSample {
    pub frame_seq: u64,
    pub timestamp_ms: f64,
    pub frame_total_us: u32,
    pub phases: FramePhaseTimings,
    pub dom_nodes: u32,
    pub style_dirty_count: u32,
    pub layout_passes: u16,
    pub forced_sync_layouts: u16, // > 1 in one turn = layout thrash
    pub layout_boxes: u32,
    pub display_items: u32,
    pub js_heap_bytes: usize,
    pub js_gc_pauses: u32,
    pub inflight_network: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfSlowElement {
    pub node_id: u32,
    pub label: String, // e.g. "div#feed.grid"
    pub kind: &'static str,
    pub total_us: u32,
    pub self_us: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PerfThrashEvent {
    pub frame_seq: u64,
    pub timestamp_ms: f64,
    pub forced_layouts: u16,
    pub wasted_us: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfRollingStats {
    pub fps: f32,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub max_ms: f32,
    pub dom_nodes: usize,
    pub style_dirty_count: u32,
    pub layout_passes: usize,
    pub layout_boxes: usize,
    pub display_items: usize,
    pub culled_items: usize,
    pub layers: usize,
    pub glyph_cache_hit_pct: f32,
    pub image_cache_hit_pct: f32,
    pub svg_cache_hit_pct: f32,
    pub js_heap_bytes: usize,
    pub js_gc_runs: u64,
    pub total_thrash_events: u32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerfTrace {
    pub url: String,
    pub duration_ms: f64,
    pub frames: Vec<PerfFrameSample>,
    pub stats: PerfRollingStats,
    pub slowest_elements: Vec<PerfSlowElement>,
    pub hot_selectors: Vec<makepad_web_css::HotSelectorStat>,
    pub layout_thrash: Vec<PerfThrashEvent>,
}


fn json_str(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => { let _ = write!(out, "\\u{:04x}", c as u32); }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A number JSON can hold: three decimals, and zero for what is not finite.
fn json_num(value: f64) -> String {
    if value.is_finite() { format!("{value:.3}") } else { "0".into() }
}

/// One complete (`"ph":"X"`) trace event; times in microseconds.
fn trace_event(out: &mut String, name: &str, tid: u8, ts: f64, dur: u32, args: &str) {
    if !out.ends_with('[') { out.push(','); }
    let _ = write!(out, "{{\"name\":\"{name}\",\"cat\":\"makepad\",\"ph\":\"X\",\"ts\":{ts:.0},\"dur\":{dur},\"pid\":1,\"tid\":{tid}{args}}}");
}

/// A JSON array of `items`, each written by `item`.
fn json_list<T>(out: &mut String, key: &str, items: &[T], mut item: impl FnMut(&mut String, &T)) {
    let _ = write!(out, ",\"{key}\":[");
    for (i, it) in items.iter().enumerate() {
        if i > 0 { out.push(','); }
        item(out, it);
    }
    out.push(']');
}

impl PerfTrace {
    /// The recording in Chrome's Trace Event Format (`traceEvents`, loadable in Perfetto and
    /// `chrome://tracing`) with a `makepadSummary` of its statistics. Each frame is one span
    /// that ends at the frame's timestamp, with its phases inside it one after the other;
    /// the network wait runs beside them on thread 2. O(frames).
    pub fn to_chrome_trace_json(&self) -> String {
        let mut out = String::with_capacity(512 + self.frames.len() * 640);
        out.push_str("{\"traceEvents\":[");
        for frame in &self.frames {
            let start = (frame.timestamp_ms * 1000.0 - f64::from(frame.frame_total_us)).max(0.0);
            let args = format!(",\"args\":{{\"frame_seq\":{},\"dom_nodes\":{},\"layout_boxes\":{},\"display_items\":{},\"forced_sync_layouts\":{},\"js_heap_bytes\":{}}}",
                frame.frame_seq, frame.dom_nodes, frame.layout_boxes, frame.display_items, frame.forced_sync_layouts, frame.js_heap_bytes);
            trace_event(&mut out, "frame", 1, start, frame.frame_total_us.max(1), &args);
            let mut at = start;
            for (name, us) in frame.phases.spans() {
                if us == 0 { continue; }
                trace_event(&mut out, name, 1, at, us, "");
                at += f64::from(us);
            }
            if frame.phases.net_wait_us != 0 {
                trace_event(&mut out, "net_wait", 2, start, frame.phases.net_wait_us, "");
            }
        }
        out.push_str("],\"displayTimeUnit\":\"ms\",\"makepadSummary\":{\"url\":");
        json_str(&mut out, &self.url);
        let s = &self.stats;
        let _ = write!(out, ",\"duration_ms\":{},\"frames\":{},\"fps\":{},\"p50_ms\":{},\"p95_ms\":{},\"max_ms\":{},\"thrash_events\":{}",
            json_num(self.duration_ms), self.frames.len(), json_num(s.fps.into()), json_num(s.p50_ms.into()),
            json_num(s.p95_ms.into()), json_num(s.max_ms.into()), self.layout_thrash.len());
        json_list(&mut out, "slowest_elements", &self.slowest_elements, |out, e| {
            let _ = write!(out, "{{\"node_id\":{},\"kind\":\"{}\",\"total_us\":{},\"self_us\":{},\"label\":", e.node_id, e.kind, e.total_us, e.self_us);
            json_str(out, &e.label);
            out.push('}');
        });
        json_list(&mut out, "hot_selectors", &self.hot_selectors, |out, h| {
            let _ = write!(out, "{{\"candidates\":{},\"bloom_rejected\":{},\"full_checks\":{},\"matches\":{},\"selector\":",
                h.candidates, h.bloom_rejected, h.full_checks, h.matches);
            json_str(out, &h.selector);
            out.push_str(",\"source\":");
            json_str(out, &h.source);
            out.push('}');
        });
        json_list(&mut out, "layout_thrash", &self.layout_thrash, |out, t| {
            let _ = write!(out, "{{\"frame_seq\":{},\"timestamp_ms\":{},\"forced_layouts\":{},\"wasted_us\":{}}}",
                t.frame_seq, json_num(t.timestamp_ms), t.forced_layouts, t.wasted_us);
        });
        out.push_str("}}");
        out
    }
}

pub(crate) fn micros(start: Instant) -> u32 {
    u32::try_from(start.elapsed().as_micros()).unwrap_or(u32::MAX)
}

/// What the phases added up to since the last frame.
#[derive(Default)]
pub(crate) struct FrameAccum {
    pub phases: FramePhaseTimings,
    pub forced_sync_layouts: u16,
    /// Forced layout time already included in a timed JS phase.
    pub forced_layout_overlap_us: u32,
    pub layout_passes: u16,
    pub style_dirty_count: u32,
}

/// The document host's side of DevTools. It lives and dies with the realm, so `$0` and the
/// slowest boxes never name a node of an earlier document; `carry_over` keeps the rest.
#[derive(Default)]
pub(crate) struct DevToolsHostState {
    /// The Performance tab is showing: frames are timed.
    pub monitoring: bool,
    /// A deep capture is armed: layout is profiled and selectors are counted.
    pub recording: bool,
    pub frame_accum: FrameAccum,
    /// The phases of a document up to its first frame, which are timed whoever watches.
    pub first_frame: Option<FramePhaseTimings>,
    timed_js_depth: u16,
    /// Layouts script forced in the running turn, and the time of all but the first.
    turn: (u16, u32),
    /// The element `$0` names in the console.
    pub inspected: Option<NodeId>,
    /// Whether this realm's `$0` and `$_` are the console's, not the page's own globals.
    pub console_vars: [bool; 2],
    slowest: Vec<PerfSlowElement>,
    hot: Vec<HotSelectorStat>,
}

impl DevToolsHostState {
    #[inline]
    pub fn active(&self) -> bool { self.monitoring || self.recording }

    /// The start of a phase, or `None` (and no clock read) after the first frame while nothing is watching.
    #[inline]
    pub fn start(&self) -> Option<Instant> {
        (self.active() || self.first_frame.is_some()).then(Instant::now)
    }

    /// Adds the time since `start` to the phase `slot` picks; returns it.
    #[inline]
    pub fn lap(&mut self, start: Option<Instant>, slot: fn(&mut FramePhaseTimings) -> &mut u32) -> u32 {
        let Some(start) = start else { return 0 };
        let us = micros(start);
        for phases in std::iter::once(&mut self.frame_accum.phases).chain(&mut self.first_frame) {
            let slot = slot(phases);
            *slot = slot.saturating_add(us);
        }
        us
    }

    pub fn start_js(&mut self) -> Option<Instant> {
        let start = self.start()?;
        self.timed_js_depth += 1;
        Some(start)
    }

    pub fn end_js(&mut self, start: Option<Instant>, slot: fn(&mut FramePhaseTimings) -> &mut u32) {
        if start.is_some() {
            self.timed_js_depth -= 1;
            self.lap(start, slot);
        }
    }

    /// A layout script forced by reading geometry after a change, begun at `start`.
    pub fn forced_layout(&mut self, start: Option<Instant>) {
        let Some(start) = start else { return };
        let us = micros(start);
        self.frame_accum.forced_sync_layouts = self.frame_accum.forced_sync_layouts.saturating_add(1);
        if self.timed_js_depth > 0 {
            self.frame_accum.forced_layout_overlap_us = self.frame_accum.forced_layout_overlap_us.saturating_add(us);
        }
        if self.turn.0 > 0 { self.turn.1 = self.turn.1.saturating_add(us); }
        self.turn.0 = self.turn.0.saturating_add(1);
    }

    /// Folds the counters of `engine`, which is about to go, into the recording.
    fn harvest(&mut self, engine: &StyleEngine) {
        let Some(profile) = engine.selector_profile() else { return };
        for stat in engine.summarize_hot_selectors(&profile, TOP_K * 4) {
            match self.hot.iter_mut().find(|h| h.selector == stat.selector && h.source == stat.source) {
                Some(seen) => {
                    seen.candidates += stat.candidates;
                    seen.bloom_rejected += stat.bloom_rejected;
                    seen.full_checks += stat.full_checks;
                    seen.matches += stat.matches;
                }
                None => self.hot.push(stat),
            }
        }
    }

    /// The state the next document's host starts with: the flags, the frame in progress
    /// and the selectors counted so far, `engine` being the leaving document's.
    pub fn carry_over(&mut self, engine: &StyleEngine) -> Self {
        if self.recording { self.harvest(engine); }
        Self {
            monitoring: self.monitoring, recording: self.recording, turn: self.turn, timed_js_depth: self.timed_js_depth,
            frame_accum: std::mem::take(&mut self.frame_accum), hot: std::mem::take(&mut self.hot),
            ..Self::default()
        }
    }
}

fn kind_name(kind: LayoutContextKind) -> &'static str {
    match kind {
        LayoutContextKind::Block => "block",
        LayoutContextKind::Flex => "flex",
        LayoutContextKind::Grid => "grid",
        LayoutContextKind::Inline => "inline",
        LayoutContextKind::Table => "table",
        LayoutContextKind::Replaced => "replaced",
    }
}

/// `div#feed.grid`: the tag, the id and up to three classes.
pub(crate) fn element_label(dom: &Dom, node: NodeId) -> String {
    let Some(el) = dom.element_data(node) else { return String::new() };
    let mut label = el.tag.to_string();
    if let Some(id) = el.id().filter(|id| !id.is_empty()) {
        label.push('#');
        label.push_str(id);
    }
    for class in el.classes.iter().take(3) {
        label.push('.');
        label.push_str(class);
    }
    label
}

impl WebHost {
    /// A new engine replaces the document's: its sheets get their names, and an armed
    /// recording keeps the old engine's selector counters and arms the new one.
    pub(crate) fn devtools_engine_replaced(&mut self, engine: &mut StyleEngine) {
        crate::devtools_inspect::label_sheet_tail(engine, &self.page.sheets, &self.page.dom, 0);
        if self.sub.devtools.recording {
            self.sub.devtools.harvest(&self.engine);
            engine.set_selector_profiling(true);
        }
    }

    /// Takes one profiled layout pass into the frame: time per formatting context, and its
    /// slowest boxes as elements. O(16) per pass.
    pub(crate) fn devtools_layout_profiled(&mut self, profile: LayoutProfile) {
        let dt = &mut self.sub.devtools;
        let p = &mut dt.frame_accum.phases;
        for (slot, us) in [(&mut p.layout_build_us, profile.box_tree_us), (&mut p.layout_bfc_us, profile.bfc_us),
            (&mut p.layout_flex_us, profile.flex_us), (&mut p.layout_grid_us, profile.grid_us),
            (&mut p.layout_ifc_us, profile.ifc_us), (&mut p.layout_table_us, profile.table_us)] {
            *slot = slot.saturating_add(us);
        }
        let dom = &self.page.dom;
        for slow in &profile.slowest {
            // A text run or a generated box counts for the element it belongs to.
            let mut node = dom_node(slow.layout_id, &self.owners);
            while let Some(n) = node.filter(|&n| dom.element_data(n).is_none()) {
                node = dom.parent(n).or_else(|| dom.shadow_host(n));
            }
            let Some(node) = node else { continue };
            let (node_id, kind) = (node.0.get(), kind_name(slow.kind));
            match dt.slowest.iter_mut().find(|s| s.node_id == node_id && s.kind == kind) {
                Some(seen) if slow.total_us > seen.total_us => (seen.total_us, seen.self_us) = (slow.total_us, slow.self_us),
                Some(_) => {}
                None => dt.slowest.push(PerfSlowElement { node_id, label: element_label(dom, node), kind, total_us: slow.total_us, self_us: slow.self_us }),
            }
        }
        dt.slowest.sort_by_key(|s| Reverse(s.total_us));
        dt.slowest.truncate(TOP_K);
    }
}

/// What the renderer said about its last draw.
#[derive(Clone, Copy, Default, PartialEq)]
struct RenderCounters {
    culled_items: usize,
    layers: usize,
    hit_pct: [f32; 3],
}

struct Recording {
    started: Instant,
    frames: Vec<PerfFrameSample>,
    thrash: Vec<PerfThrashEvent>,
}

/// The session's side: the samples, which outlive the documents they were taken from.
#[derive(Default)]
pub(crate) struct DevToolsPerfProfiler {
    rolling: VecDeque<PerfFrameSample>,
    frame_seq: u64,
    revision: u64,
    /// When timing first went on; sample timestamps count from here.
    epoch: Option<Instant>,
    render: RenderCounters,
    gc_runs: u64,
    thrash_total: u32,
    /// A sample was taken in the running turn.
    turn_sampled: bool,
    recording: Option<Recording>,
    last_trace: Option<PerfTrace>,
}

/// Everything DevTools keeps on the session.
#[derive(Default)]
pub(crate) struct DevToolsSessionState {
    pub net: crate::devtools_net::DevToolsNetLog,
    pub perf: DevToolsPerfProfiler,
}

impl DevToolsPerfProfiler {
    fn now_ms(&self) -> f64 {
        self.epoch.map_or(0.0, |epoch| epoch.elapsed().as_secs_f64() * 1000.0)
    }

    /// Percentiles over `frames` by their sorted frame times: `p50 = sorted[n / 2]`,
    /// `p95 = sorted[n * 95 / 100]`; `fps` counts the frames of the newest second.
    fn stats(&self, frames: &[PerfFrameSample], thrash: u32) -> PerfRollingStats {
        let mut stats = PerfRollingStats {
            culled_items: self.render.culled_items, layers: self.render.layers,
            glyph_cache_hit_pct: self.render.hit_pct[0], image_cache_hit_pct: self.render.hit_pct[1],
            svg_cache_hit_pct: self.render.hit_pct[2], js_gc_runs: self.gc_runs, total_thrash_events: thrash,
            ..PerfRollingStats::default()
        };
        let Some(newest) = frames.last() else { return stats };
        let mut sorted: Vec<u32> = frames.iter().map(|f| f.frame_total_us).collect();
        sorted.sort_unstable();
        let (n, ms) = (sorted.len(), |us: u32| us as f32 / 1000.0);
        (stats.p50_ms, stats.p95_ms, stats.max_ms) = (ms(sorted[n / 2]), ms(sorted[n * 95 / 100]), ms(sorted[n - 1]));
        stats.fps = frames.iter().filter(|f| f.timestamp_ms > newest.timestamp_ms - 1000.0).count() as f32;
        stats.dom_nodes = newest.dom_nodes as usize;
        stats.style_dirty_count = newest.style_dirty_count;
        stats.layout_passes = usize::from(newest.layout_passes);
        stats.layout_boxes = newest.layout_boxes as usize;
        stats.display_items = newest.display_items as usize;
        stats.js_heap_bytes = newest.js_heap_bytes;
        stats
    }
}

impl PageSession {
    /// Timing goes on: the frame in progress starts empty and garbage collections count from now.
    fn devtools_perf_activate(&mut self) {
        if !self.host.sub.devtools.active() {
            self.host.sub.devtools.frame_accum = FrameAccum::default();
            self.devtools.perf.gc_runs = self.js_heap_stats().map_or(0, |heap| heap.gc_runs);
        }
        self.devtools.perf.epoch.get_or_insert_with(Instant::now);
        self.devtools.perf.revision += 1;
    }

    /// Times every frame into the rolling window while the Performance tab shows; off, the
    /// window keeps what it has and the engine reads no clock.
    pub fn devtools_set_perf_monitoring(&mut self, enabled: bool) {
        if enabled == self.host.sub.devtools.monitoring { return; }
        if enabled { self.devtools_perf_activate(); }
        self.host.sub.devtools.monitoring = enabled;
    }

    /// Arms a deep capture: every frame from now on, layout time per formatting context, the
    /// slowest boxes, selector counters and scripts that force layouts, until it is stopped.
    pub fn devtools_start_perf_recording(&mut self) {
        if self.devtools.perf.recording.is_some() { return; }
        self.devtools_perf_activate();
        let dt = &mut self.host.sub.devtools;
        dt.recording = true;
        dt.slowest.clear();
        dt.hot.clear();
        self.host.engine.set_selector_profiling(true);
        self.devtools.perf.recording = Some(Recording { started: Instant::now(), frames: Vec::new(), thrash: Vec::new() });
    }

    /// Ends the capture and returns it; `devtools_perf_last_trace` keeps a copy.
    pub fn devtools_stop_perf_recording(&mut self) -> PerfTrace {
        let Some(recording) = self.devtools.perf.recording.take() else { return PerfTrace::default() };
        self.host.sub.devtools.recording = false;
        self.host.sub.devtools.harvest(&self.host.engine);
        self.host.engine.set_selector_profiling(false);
        let mut hot_selectors = std::mem::take(&mut self.host.sub.devtools.hot);
        hot_selectors.sort_by_key(|h| (Reverse(h.full_checks), Reverse(h.full_checks.saturating_sub(h.matches)), Reverse(h.candidates)));
        hot_selectors.truncate(TOP_K);
        let perf = &mut self.devtools.perf;
        let trace = PerfTrace {
            url: self.url.clone(),
            duration_ms: recording.started.elapsed().as_secs_f64() * 1000.0,
            stats: perf.stats(&recording.frames, recording.thrash.len() as u32),
            frames: recording.frames,
            slowest_elements: std::mem::take(&mut self.host.sub.devtools.slowest),
            hot_selectors,
            layout_thrash: recording.thrash,
        };
        perf.last_trace = Some(trace.clone());
        perf.revision += 1;
        trace
    }

    pub fn devtools_is_perf_recording(&self) -> bool {
        self.devtools.perf.recording.is_some()
    }

    /// A frame went out: what the phases added up to since the last one becomes its sample.
    pub(crate) fn devtools_frame_sample(&mut self) {
        if !self.host.sub.devtools.active() { return; }
        let accum = std::mem::take(&mut self.host.sub.devtools.frame_accum);
        let heap = self.js_heap_stats();
        let gc_runs = heap.map_or(0, |heap| heap.gc_runs);
        let perf = &mut self.devtools.perf;
        perf.frame_seq += 1;
        let sample = PerfFrameSample {
            frame_seq: perf.frame_seq,
            timestamp_ms: perf.now_ms(),
            frame_total_us: accum.phases.total_engine_us().saturating_sub(accum.forced_layout_overlap_us),
            phases: accum.phases,
            dom_nodes: self.stats.dom_nodes as u32,
            style_dirty_count: accum.style_dirty_count,
            layout_passes: accum.layout_passes,
            forced_sync_layouts: accum.forced_sync_layouts,
            layout_boxes: self.stats.layout_boxes as u32,
            display_items: self.stats.display_items as u32,
            js_heap_bytes: heap.map_or(0, |heap| heap.allocated_bytes),
            js_gc_pauses: gc_runs.saturating_sub(perf.gc_runs) as u32,
            inflight_network: self.outstanding.min(usize::from(u16::MAX)) as u16,
        };
        perf.gc_runs = gc_runs;
        perf.turn_sampled = true;
        perf.revision += 1;
        if let Some(recording) = &mut perf.recording { recording.frames.push(sample.clone()); }
        if self.host.sub.devtools.monitoring {
            if perf.rolling.len() == ROLLING_FRAMES { perf.rolling.pop_front(); }
            perf.rolling.push_back(sample);
            // Kept in one piece so the window can be lent as a slice.
            perf.rolling.make_contiguous();
        }
    }

    /// A turn ended: two or more forced layouts in it are layout thrash.
    pub(crate) fn devtools_end_turn(&mut self) {
        let (forced, wasted_us) = std::mem::take(&mut self.host.sub.devtools.turn);
        let perf = &mut self.devtools.perf;
        let sampled = std::mem::take(&mut perf.turn_sampled);
        if forced < 2 { return; }
        perf.thrash_total += 1;
        perf.revision += 1;
        // The forced layouts are in the frame this turn sent, or in the next one.
        let (frame_seq, timestamp_ms) = (perf.frame_seq + u64::from(!sampled), perf.now_ms());
        if let Some(recording) = &mut perf.recording {
            recording.thrash.push(PerfThrashEvent { frame_seq, timestamp_ms, forced_layouts: forced, wasted_us });
        }
    }

    /// What the renderer measured drawing the newest frame: its raster and upload time join
    /// that frame's sample, the cache hit rates and counts the rolling statistics. Ignored
    /// while nothing is being timed.
    pub fn devtools_record_render_profile(
        &mut self,
        raster_plan_us: u32,
        raster_draw_us: u32,
        gpu_upload_us: u32,
        glyph_hit_pct: f32,
        image_hit_pct: f32,
        svg_hit_pct: f32,
        culled_items: usize,
        layers: usize,
    ) {
        if !self.host.sub.devtools.active() { return; }
        let perf = &mut self.devtools.perf;
        let render = RenderCounters { culled_items, layers, hit_pct: [glyph_hit_pct, image_hit_pct, svg_hit_pct] };
        let mut changed = render != perf.render;
        perf.render = render;
        // The same frame drawn again replaces its raster time; it does not add up.
        let recorded = perf.recording.as_mut().and_then(|r| r.frames.last_mut());
        for sample in perf.rolling.back_mut().into_iter().chain(recorded) {
            if sample.frame_seq != perf.frame_seq { continue; }
            let p = &mut sample.phases;
            if (p.raster_plan_us, p.raster_draw_us, p.gpu_upload_us) == (raster_plan_us, raster_draw_us, gpu_upload_us) { continue; }
            changed = true;
            let before = p.raster_plan_us.saturating_add(p.raster_draw_us).saturating_add(p.gpu_upload_us);
            (p.raster_plan_us, p.raster_draw_us, p.gpu_upload_us) = (raster_plan_us, raster_draw_us, gpu_upload_us);
            let after = raster_plan_us.saturating_add(raster_draw_us).saturating_add(gpu_upload_us);
            sample.frame_total_us = sample.frame_total_us.saturating_sub(before).saturating_add(after);
        }
        if changed { perf.revision += 1; }
    }

    /// The rolling window, oldest frame first, and its statistics. O(n log n), n <= 120.
    pub fn devtools_perf_rolling(&self) -> (&[PerfFrameSample], PerfRollingStats) {
        let perf = &self.devtools.perf;
        let frames = perf.rolling.as_slices().0;
        (frames, perf.stats(frames, perf.thrash_total))
    }

    pub fn devtools_perf_last_trace(&self) -> Option<&PerfTrace> {
        self.devtools.perf.last_trace.as_ref()
    }

    /// Empties the rolling window and forgets the last trace; a capture in progress goes on.
    pub fn devtools_perf_clear(&mut self) {
        let perf = &mut self.devtools.perf;
        perf.rolling.clear();
        perf.last_trace = None;
        perf.thrash_total = 0;
        perf.revision += 1;
    }

    /// Changes whenever a sample, a trace or the renderer's counters did.
    pub fn devtools_perf_revision(&self) -> u64 {
        self.devtools.perf.revision
    }
}
