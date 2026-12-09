#![forbid(unsafe_code)]

use crate::{devtools_backend::export_trace, tabs::TabId, WebView};
use makepad_web_runtime::{FramePhaseTimings, PerfFrameSample, PerfRollingStats, PerfTrace};
use makepad_widgets::makepad_platform::thread::Class;
use makepad_widgets::*;
use std::sync::Arc;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    // The frame graph sits in a rounded well; 60 Hz and 30 Hz budgets are
    // dashed guides in the ok/warn inks, the inspected frame a soft column.
    let FrameGraph = set_type_default() do #(FrameGraphWidget::register_widget(vm)){
        width: Fill height: 92 margin: Inset{left: 8 right: 8 top: 8 bottom: 2}
        draw_text +: {text_style: theme.font_code{font_size: 8} color: mod.browser_theme.tab_text_inactive}
        ground: mod.browser_theme.dt_surface_subtle
        select_color: mod.browser_theme.dt_row_selected accent_color: mod.browser_theme.dt_accent
        fast_color: mod.browser_theme.dt_ok slow_color: mod.browser_theme.dt_warn
        over_color: mod.browser_theme.dt_error
        well +: {
            line: uniform(mod.browser_theme.dt_hairline)
            pixel: fn() {
                let sdf = Sdf2d.viewport(self.pos * self.rect_size)
                sdf.box(0.5, 0.5, self.rect_size.x - 1.0, self.rect_size.y - 1.0, 2.5)
                sdf.fill_keep(self.color)
                sdf.stroke(self.line, 0.5)
                return sdf.result
            }
        }
        guide +: {
            pixel: fn() {
                if fract(self.pos.x * self.rect_size.x / 6.0) > 0.55 {return vec4(0.0, 0.0, 0.0, 0.0)}
                return Pal.premul(self.color)
            }
        }
    }
    let Legend = View{width: Fit height: Fill flow: Right align: Align{y: 0.5} spacing: 5 padding: Inset{right: 8}}
    let Dot = RoundedView{width: 8 height: 8 draw_bg +: {border_radius: 2.0}}
    let Key = DtMuted{width: Fit draw_text +: {text_style: theme.font_code{font_size: 8.5}}}
    mod.widgets.DtPerformance = set_type_default() do #(PerformancePane::register_widget(vm)){
        width: Fill height: Fill flow: Down
        DtBar{
            record := DtDangerButton{text: "● Record"}
            stop := DtDangerButton{text: "■ Stop" visible: false
                draw_bg +: {color: mod.browser_theme.dt_danger_hover color_focus: mod.browser_theme.dt_danger_hover}}
            export := DtButton{text: "Export JSON"}
            older := DtButton{text: "‹" a11y_name: "Earlier frames" visible: false}
            newer := DtButton{text: "›" a11y_name: "Later frames" visible: false}
            status := DtMuted{max_lines: 1 text_overflow: TextOverflow.Ellipsis margin: Inset{left: 6}}
        }
        graph := FrameGraph{}
        ScrollXView{width: Fill height: 24 flow: Right align: Align{y: 0.5} padding: Inset{left: 10 right: 8}
            Legend{Dot{draw_bg +: {color: #xb57d4f}} Key{text: "HTML"}}
            Legend{Dot{draw_bg +: {color: #xb785e9}} Key{text: "Style"}}
            Legend{Dot{draw_bg +: {color: #x6795ef}} Key{text: "Layout"}}
            Legend{Dot{draw_bg +: {color: #x7bb65f}} Key{text: "Paint"}}
            Legend{Dot{draw_bg +: {color: #x44b7b2}} Key{text: "Raster/GPU"}}
            Legend{Dot{draw_bg +: {color: #xe9ae4f}} Key{text: "JS/GC"}}
            Legend{Dot{draw_bg +: {color: #x8c939b}} Key{text: "Net"}}
        }
        DtHairline{}
        diagnostics := PortalList{width: Fill height: Fill flow: Down
            Head := DtCode{height: Fit margin: Inset{left: 10 top: 10 bottom: 3}
                draw_text +: {text_style: theme.font_bold{font_size: 9}}}
            Line := DtCode{height: Fit margin: Inset{left: 10 top: 3 bottom: 3}}
            Slow := DtButton{width: Fill align: Align{x: 0.0 y: 0.5} padding: Inset{left: 10 right: 8}
                draw_text +: {
                    color: mod.browser_theme.dt_accent_text color_hover: mod.browser_theme.dt_accent_text
                    color_down: mod.browser_theme.dt_accent_text color_focus: mod.browser_theme.dt_accent_text
                    text_style: theme.font_code{font_size: 9}
                }
            }
        }
    }
}

const COLORS: [u32; 8] =
    [0xb57d4fff, 0xb785e9ff, 0x6795efff, 0x7bb65fff, 0x44b7b2ff, 0xe9ae4fff, 0x8c939bff, 0x57616bff];
const BUDGETS: [f64; 2] = [16_600., 33_300.];
const PHASES: [&str; 8] = ["HTML / DOM", "Style", "Layout", "Paint", "Raster / GPU", "JS / GC", "Network", "Other"];
const WINDOW: usize = 120;
/// The graph's inset inside its well, and the room its budget labels take.
const PAD: f64 = 6.;
const LABELS: f64 = 56.;

/// Paint wall time once. Detailed subdivisions of layout and JS are shown in
/// the table. Overlapping phase measurements share the available bar height.
fn stack(p: &FramePhaseTimings, total: u32) -> [f64; 8] {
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
    let total = us(total);
    if sum > total {
        for g in &mut groups {
            *g *= total / sum;
        }
    } else {
        groups[7] = total - sum;
    }
    groups
}

fn graph_range(frames: &[PerfFrameSample]) -> f64 {
    // At most two 30-Hz budgets. Mark clipped spikes, keeping regular frames and both guides readable.
    frames.iter().map(|f| f64::from(f.frame_total_us)).fold(BUDGETS[1] * 1.15, f64::max).min(BUDGETS[1] * 2.)
}
fn bar_at(x: f64, width: f64, count: usize) -> Option<usize> {
    if count == 0 || width <= 0. || !(0. ..width).contains(&x) {
        return None;
    }
    Some(((x / width * count as f64) as usize).min(count - 1))
}

#[derive(Clone, Debug, Default)]
enum FrameAction {
    #[default]
    None,
    Inspect(u64),
}

#[derive(Script, ScriptHook, Widget)]
struct FrameGraphWidget {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[redraw]
    #[rust]
    area: Area,
    #[live]
    ink: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    ground: Vec4f,
    #[live]
    well: DrawColor,
    #[live]
    guide: DrawColor,
    #[live]
    select_color: Vec4f,
    #[live]
    accent_color: Vec4f,
    #[live]
    fast_color: Vec4f,
    #[live]
    slow_color: Vec4f,
    #[live]
    over_color: Vec4f,
    #[rust]
    frames: Vec<PerfFrameSample>,
    #[rust]
    selected: Option<u64>,
}

impl Widget for FrameGraphWidget {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _: &mut Scope) {
        if let Hit::FingerUp(e) = event.hits(cx, self.area) {
            let r = e.rect;
            if e.is_over {
                if let Some(i) = bar_at(e.abs.x - r.pos.x - PAD, r.size.x - LABELS - PAD, self.frames.len()) {
                    cx.widget_action(self.uid, FrameAction::Inspect(self.frames[i].frame_seq));
                }
            }
        }
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, _: &mut Scope, walk: Walk) -> DrawStep {
        let r = cx.walk_turtle_with_area(&mut self.area, walk);
        self.well.color = self.ground;
        self.well.draw_abs(cx, r);
        let plot = Rect {
            pos: r.pos + dvec2(PAD, PAD),
            size: dvec2((r.size.x - LABELS - PAD).max(0.), (r.size.y - 2. * PAD).max(0.)),
        };
        let dx = plot.size.x / (self.frames.len().max(1) as f64);
        let scale = graph_range(&self.frames);
        let bottom = plot.pos.y + plot.size.y;
        for (i, f) in self.frames.iter().enumerate() {
            let x = plot.pos.x + dx * i as f64;
            if self.selected == Some(f.frame_seq) {
                self.ink.color = self.select_color;
                self.ink.draw_abs(cx, Rect { pos: dvec2(x - 1., plot.pos.y), size: dvec2(dx + 1., plot.size.y) });
                self.ink.color = self.accent_color;
                self.ink.draw_abs(cx, Rect { pos: dvec2(x - 1., plot.pos.y - 3.), size: dvec2(dx + 1., 2.) });
            }
            let mut y = bottom;
            for (us, color) in stack(&f.phases, f.frame_total_us).into_iter().zip(COLORS) {
                let h = plot.size.y * us / scale.max(f64::from(f.frame_total_us));
                y -= h;
                if h > 0. {
                    self.ink.color = Vec4f::from_u32(color);
                    self.ink.draw_abs(cx, Rect { pos: dvec2(x, y), size: dvec2((dx - 1.).max(dx * 0.6), h) });
                }
            }
            if f64::from(f.frame_total_us) > scale {
                self.ink.color = self.over_color;
                self.ink.draw_abs(cx, Rect { pos: dvec2(x, plot.pos.y), size: dvec2(dx, 2.) });
            }
        }
        let ink = self.draw_text.color;
        for (us, color) in BUDGETS.into_iter().zip([self.fast_color, self.slow_color]) {
            let y = (plot.pos.y + plot.size.y * (1. - us / scale)).round();
            self.guide.color = vec4(color.x, color.y, color.z, color.w * 0.85);
            self.guide.draw_abs(cx, Rect { pos: dvec2(plot.pos.x, y), size: dvec2(plot.size.x, 1.) });
            self.draw_text.color = color;
            self.draw_text.draw_abs(
                cx,
                dvec2(plot.pos.x + plot.size.x + 6., (y - 6.).max(r.pos.y + 2.)),
                &format!("{:.1} ms", us / 1000.),
            );
        }
        self.draw_text.color = ink;
        DrawStep::done()
    }
}

#[derive(Clone)]
enum Diagnostic {
    Head(String),
    Text(String),
    Slow(u32, String),
}
#[derive(Clone, Debug, Default)]
pub(crate) enum PerfAction {
    #[default]
    None,
    Reveal(u32),
}
#[derive(Debug)]
struct Exported(Result<String, String>);
pub(crate) fn is_export_result(action: &Action) -> bool {
    action.is::<Exported>()
}

#[derive(Script, ScriptHook, Widget)]
pub struct PerformancePane {
    #[source]
    source: ScriptObjectRef,
    #[deref]
    view: View,
    #[rust]
    revision: Option<(TabId, u64, u64)>,
    #[rust]
    recording_documents: std::collections::HashMap<TabId, u64>,
    #[rust]
    frames_from_end: usize,
    #[rust]
    trace: Option<Arc<PerfTrace>>,
    #[rust]
    pending_export: Option<Arc<PerfTrace>>,
    #[rust]
    selected: Option<u64>,
    #[rust]
    rows: Vec<Diagnostic>,
}

impl PerformancePane {
    pub fn refresh(&mut self, cx: &mut Cx, w: &WebView) -> Option<()> {
        let doc = w.devtools_dom_snapshot(0)?.doc_id;
        let rolling = w.devtools_perf_rolling()?;
        let key = (w.active_id()?, doc, rolling.revision);
        let recording = rolling.recording;
        let same_recording =
            self.trace.is_some() && !recording && self.revision.is_some_and(|r| (r.0, r.1) == (key.0, key.1));
        if self.revision == Some(key) || same_recording {
            return None;
        }
        if self.revision.is_some_and(|r| r.0 != key.0) {
            self.trace = None;
            self.selected = None;
        }
        self.revision = Some(key);
        self.view.button(cx, ids!(record)).set_visible(cx, !recording);
        self.view.button(cx, ids!(stop)).set_visible(cx, recording);
        if !recording && self.trace.is_none() {
            self.trace = w.devtools_perf_last_trace();
        }
        let trace = if recording { None } else { self.trace.as_deref() };
        let (frames, stats) =
            trace.map(|t| (t.frames.as_slice(), t.stats)).unwrap_or((rolling.frames.as_slice(), rolling.stats));
        let offset = self.frames_from_end.min(frames.len().saturating_sub(WINDOW));
        let end = frames.len() - offset;
        self.view.button(cx, ids!(older)).set_visible(cx, trace.is_some() && end > WINDOW);
        self.view.button(cx, ids!(newer)).set_visible(cx, trace.is_some() && offset > 0);
        let frames = &frames[end.saturating_sub(WINDOW)..end];
        let frame = self.selected.and_then(|seq| frames.iter().find(|f| f.frame_seq == seq)).or_else(|| frames.last());
        self.view.label(cx, ids!(status)).set_text(
            cx,
            &format!(
                "{} · {:.1} FPS",
                if recording {
                    "Recording"
                } else if trace.is_some() {
                    "Recorded"
                } else {
                    "Live"
                },
                stats.fps
            ),
        );
        self.rows.clear();
        self.rows.push(Diagnostic::Text(counters(stats)));
        if let Some(f) = frame {
            self.rows.push(Diagnostic::Text(breakdown(f)));
        } else {
            self.rows.push(Diagnostic::Text("Waiting for a frame".into()));
        }
        if let Some(t) = trace {
            self.rows.push(Diagnostic::Head(format!("Slowest Elements ({})", t.slowest_elements.len())));
            self.rows.extend(t.slowest_elements.iter().map(|e| {
                let label = format!(
                    "{} · {}   {:.2} ms total / {:.2} ms self",
                    e.label,
                    e.kind,
                    e.total_us as f64 / 1000.,
                    e.self_us as f64 / 1000.
                );
                if self.recording_documents.get(&key.0) == Some(&key.1) {
                    Diagnostic::Slow(e.node_id, label)
                } else {
                    Diagnostic::Text(label)
                }
            }));
            self.rows.push(Diagnostic::Head(format!("Hot Selectors ({})", t.hot_selectors.len())));
            self.rows.extend(t.hot_selectors.iter().map(|s| {
                Diagnostic::Text(format!(
                    "{}   {} checks · {} matches · {} bloom rejects   {}",
                    s.selector, s.full_checks, s.matches, s.bloom_rejected, s.source
                ))
            }));
            self.rows.push(Diagnostic::Head(format!("Layout Thrash ({})", t.layout_thrash.len())));
            self.rows.extend(t.layout_thrash.iter().map(|e| {
                Diagnostic::Text(format!(
                    "Frame {}   {} forced layouts   {:.2} ms wasted",
                    e.frame_seq,
                    e.forced_layouts,
                    f64::from(e.wasted_us) / 1000.
                ))
            }));
        }
        self.view.button(cx, ids!(export)).set_visible(cx, trace.is_some());
        if let Some(mut g) = self.view.widget(cx, ids!(graph)).borrow_mut::<FrameGraphWidget>() {
            g.frames.clear();
            g.frames.extend_from_slice(frames);
            g.selected = self.selected;
        }
        self.redraw(cx);
        Some(())
    }
    pub fn actions(&mut self, cx: &mut Cx, a: &Actions, w: &mut WebView, clear: bool) -> Option<()> {
        if self.view.button(cx, ids!(record)).clicked(a) {
            let id = w.active_id()?;
            self.recording_documents.insert(id, w.devtools_dom_snapshot(0)?.doc_id);
            self.frames_from_end = 0;
            w.devtools_start_perf_recording(cx)?;
            self.trace = None;
            self.selected = None;
            self.revision = None;
        }
        if self.view.button(cx, ids!(stop)).clicked(a) {
            self.trace = Some(w.devtools_stop_perf_recording(cx)?);
            self.revision = None;
        }
        if clear {
            w.devtools_edit(cx, makepad_web_runtime::SiteQuery::PerfClear)?;
            self.trace = None;
            self.selected = None;
            self.revision = None;
        }
        if let Some(trace) = &self.trace {
            if self.view.button(cx, ids!(older)).clicked(a) {
                self.frames_from_end =
                    self.frames_from_end.saturating_add(WINDOW).min(trace.frames.len().saturating_sub(WINDOW));
                self.selected = None;
                self.revision = None;
            }
            if self.view.button(cx, ids!(newer)).clicked(a) {
                self.frames_from_end = self.frames_from_end.saturating_sub(WINDOW);
                self.selected = None;
                self.revision = None;
            }
        }
        if self.view.button(cx, ids!(export)).clicked(a) {
            if let Some(t) = &self.trace {
                self.pending_export = Some(t.clone());
                cx.open_save_file_dialog(
                    FileDialog::new().set_id(id!(browser_perf_trace)).set_filename("browser-trace.json".into()),
                );
            }
        }
        let graph = self.view.widget(cx, ids!(graph));
        for action in a.filter_widget_actions_cast::<FrameAction>(graph.widget_uid()) {
            if let FrameAction::Inspect(seq) = action {
                self.selected = Some(seq);
                self.revision = None;
            }
        }
        for (i, item) in self.view.portal_list(cx, ids!(diagnostics)).items_with_actions(a) {
            if item.as_button().clicked(a) {
                if let Some(Diagnostic::Slow(n, _)) = self.rows.get(i) {
                    cx.widget_action(self.widget_uid(), PerfAction::Reveal(*n));
                }
            }
        }
        None
    }
    pub fn finish_export(&mut self, cx: &mut Cx, actions: &Actions) {
        for a in actions {
            if let Some(result) = a.downcast_ref::<Exported>() {
                let msg = match &result.0 {
                    Ok(path) => format!("Saved {path}"),
                    Err(e) => format!("Export failed: {e}"),
                };
                self.view.label(cx, ids!(status)).set_text(cx, &msg);
            }
            let Some(answer) = a.downcast_ref::<FileDialogAction>().filter(|d| d.id() == id!(browser_perf_trace))
            else {
                continue;
            };
            let Some(trace) = self.pending_export.take() else { continue };
            if let FileDialogAction::SaveFileSelected { path, .. } = answer {
                let path = path.clone();
                let job = cx.task_pool().submit(Class::Background, move || {
                    let result =
                        export_trace(&path, &trace).map(|_| path.display().to_string()).map_err(|e| e.to_string());
                    Cx::post_action(Exported(result));
                });
                match job {
                    Ok(h) => h.detach(),
                    Err(e) => self.view.label(cx, ids!(status)).set_text(cx, &format!("Export failed: {e:?}")),
                }
            }
        }
    }
}

fn counters(s: PerfRollingStats) -> String {
    format!("p50 {:.2} ms   p95 {:.2} ms   max {:.2} ms\nDOM {}   dirty styles {}   layout boxes {}   display items {}   culled {}   layers {}\nCache hits   glyph {:.0}%   image {:.0}%   SVG {:.0}%   JS heap {} B   GC {}",
        s.p50_ms,s.p95_ms,s.max_ms,s.dom_nodes,s.style_dirty_count,s.layout_boxes,s.display_items,s.culled_items,s.layers,
        s.glyph_cache_hit_pct,s.image_cache_hit_pct,s.svg_cache_hit_pct,s.js_heap_bytes,s.js_gc_runs)
}

fn breakdown(f: &PerfFrameSample) -> String {
    let p = &f.phases;
    let mut text = format!("Frame {} · {:.2} ms\n", f.frame_seq, f64::from(f.frame_total_us) / 1000.);
    for (name, us) in PHASES.into_iter().zip(stack(p, f.frame_total_us)) {
        text.push_str(&format!("{name:<14} {:>7.3} ms\n", us / 1000.));
    }
    text.push_str(&format!("Layout (µs)   build {}   BFC {}   flex {}   grid {}   inline {}   table {}   subframes {}\nJS (µs)   timers {}   rAF {}   microtasks {}   GC {}\nRaster (µs)   plan {}   draw {}   GPU upload {}",
        p.layout_build_us,p.layout_bfc_us,p.layout_flex_us,p.layout_grid_us,p.layout_ifc_us,p.layout_table_us,p.layout_subframes_us,
        p.js_timers_us,p.js_raf_us,p.js_microtasks_us,p.js_gc_us,p.raster_plan_us,p.raster_draw_us,p.gpu_upload_us));
    text
}

impl Widget for PerformancePane {
    fn handle_event(&mut self, cx: &mut Cx, e: &Event, s: &mut Scope) {
        self.view.handle_event(cx, e, s);
    }
    fn draw_walk(&mut self, cx: &mut Cx2d, s: &mut Scope, w: Walk) -> DrawStep {
        while let Some(step) = self.view.draw_walk(cx, s, w).step() {
            if let Some(mut list) = step.as_portal_list().borrow_mut() {
                list.set_item_range(cx, 0, self.rows.len());
                while let Some(i) = list.next_visible_item(cx) {
                    let Some(row) = self.rows.get(i) else { continue };
                    let (kind, text) = match row {
                        Diagnostic::Slow(_, t) => (id!(Slow), t),
                        Diagnostic::Head(t) => (id!(Head), t),
                        Diagnostic::Text(t) => (id!(Line), t),
                    };
                    let item = list.item(cx, i, kind);
                    item.set_text(cx, text);
                    item.draw_all(cx, s);
                }
            }
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frame_graph_stacks_all_engine_phases_and_budget_lines() {
        let phases = FramePhaseTimings {
            html_parse_us: 100,
            style_recalc_us: 100,
            layout_total_us: 100,
            paint_build_us: 100,
            raster_plan_us: 80,
            gpu_upload_us: 20,
            js_exec_us: 80,
            js_gc_us: 20,
            net_wait_us: 100,
            ..Default::default()
        };
        assert_eq!(stack(&phases, 700), [100., 100., 100., 100., 100., 100., 100., 0.]);
        for total in [0, 10, 1_000_000] {
            assert!((stack(&phases, total).iter().sum::<f64>() - f64::from(total)).abs() < 1e-8);
        }
        assert_eq!(BUDGETS, [16600., 33300.]);
        assert_eq!(
            graph_range(&[PerfFrameSample { frame_total_us: 1_000_000, ..Default::default() }]),
            2. * BUDGETS[1]
        );
        assert_eq!(bar_at(17., 20., 10), Some(8));
        assert_eq!(bar_at(20., 20., 10), None);
    }
    #[test]
    fn perf_slowest_element_click_routes_jump_to_elements() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        let mut app = cx.with_vm(|vm| crate::App::from_script_mod(vm, <crate::App as AppMain>::script_mod));
        let id = app
            .with_webview(&mut cx, |cx, w| {
                w.native =
                    Some(crate::native_backend::NativeBackend::new_with_profile_dir(w.widget_uid(), false, None));
                let id = w.new_tab(cx, "about:blank", true);
                w.native.as_mut().unwrap().command(
                    cx,
                    &mut w.native_surface,
                    id,
                    makepad_web_renderer::wt::PageCommand::LoadHtml {
                        base_url: "https://example.test/".into(),
                        html: "<section><p id='slow'>Slow</p></section>".into(),
                    },
                );
                w.devtools_dom_snapshot(32).unwrap().nodes.iter().find(|n| n.id_attr == "slow").unwrap().node_id
            })
            .unwrap();
        app.set_devtools(&mut cx, Some(crate::devtools::DevToolsTab::Performance));
        let uid = app.ui.widget(&cx, ids!(perf_pane)).widget_uid();
        let actions = cx.capture_actions(|cx| cx.widget_action(uid, PerfAction::Reveal(id)));
        app.handle_actions(&mut cx, &actions);
        assert_eq!(app.devtools_tab, crate::devtools::DevToolsTab::Elements);
        let pane = app.ui.widget(&cx, ids!(elements_pane));
        assert_eq!(pane.borrow::<crate::devtools_dom::ElementsPane>().unwrap().selected_node(), Some(id));
    }
    #[test]
    fn perf_export_json_writes_valid_chrome_trace() {
        let path = std::env::temp_dir().join(format!("browser-trace-test-{}.json", std::process::id()));
        export_trace(&path, &PerfTrace::default()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let json = makepad_strict_json::parse(&bytes).unwrap();
        assert!(json.get("traceEvents").is_some() && json.get("makepadSummary").is_some());
    }
}
