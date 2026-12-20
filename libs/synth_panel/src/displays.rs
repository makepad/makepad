//! The synth's pictures for an editor panel, each bound to an instrument
//! node by name (`node: "mono"`) and drawn on a screen:
//!
//! - `SynthFilter`: the filter's response; drag sideways for the cutoff,
//!   up and down for the resonance. Hold Shift to fine-tune.
//! - `SynthWave`: the oscillator's cycle; a click steps through the waves.
//! - `SynthScope`: what the node sounds like now (its loops' output while
//!   the score plays) with its level.
//!
//! (An envelope is the panel widgets' `PanelEnvelope` over the node's
//! attack, decay, sustain and release paths.)
//!
//! Each field is `node.field` (`mono.cutoff`) unless the widget names
//! another path (`cutoff: "acid.cutoff"`). Every
//! drag is held live (the sound follows) and written once at the release,
//! one undo step; a click on any of them tells the score's agent what you
//! are looking at.

use crate::dsp::{self, Ballistics, ROW};
use crate::host as synth;
use crate::shaders::DrawScreen;
use crate::spec::{self, ParamSpec};
use makepad_value_pickers::panel::control::fit_text;
use makepad_value_pickers::panel::host::{self, Bound, BoundKind, PanelValue};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.SynthDisplayBase = #(SynthDisplay::register_widget(vm))
    /** An instrument's filter response (cutoff, resonance), dragged. */
    mod.widgets.SynthFilter = set_type_default() do mod.widgets.SynthDisplayBase{
        width: Fill height: 120 kind: 3
        draw_text +: {text_style: theme.font_bold{font_size: 7.5}}
        draw_small +: {text_style: theme.font_code{font_size: 7.5}}
    }
    /** An instrument's oscillator cycle; a click steps the wave. */
    mod.widgets.SynthWave = mod.widgets.SynthFilter{kind: 2 height: 90}
    /** What an instrument (or loop, or effect) sounds like now, and its level. */
    mod.widgets.SynthScope = mod.widgets.SynthFilter{kind: 1 height: 90}
}

fn color(value: u32, alpha: f32) -> Vec4f {
    let mut c = Vec4f::from_u32(value);
    c.w *= alpha;
    c
}

/// The fields each picture reads, in order.
const FILTER: [&str; 2] = ["cutoff", "res"];
const WAVE: [&str; 1] = ["osc"];

/// Leave a quarter of the input for the rising-edge trigger.
const SCOPE_N: usize = ROW * 4;
const SCOPE_STRIDE: usize = 3;

/// A picture's fields (up to four; unused ones stay at their default).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Fields<T: Copy + Default>([T; 4]);

impl<T: Copy + Default> std::ops::Index<usize> for Fields<T> {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        &self.0[i]
    }
}

impl<T: Copy + Default> std::ops::IndexMut<usize> for Fields<T> {
    fn index_mut(&mut self, i: usize) -> &mut T {
        &mut self.0[i]
    }
}

/// The anchor and values of the current coarse or fine drag.
#[derive(Clone, Copy, Debug)]
struct Drag {
    fine: bool,
    start: DVec2,
    from: Fields<f64>,
}

#[derive(Script, ScriptHook, Widget)]
pub struct SynthDisplay {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_screen: DrawScreen,
    #[live]
    draw_mark: DrawColor,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_small: DrawText,
    /// 1 scope, 2 wave, 3 filter.
    #[live]
    kind: f64,
    /// The instrument node (`mono`), a loop or an effect for a scope.
    #[live]
    node: String,
    #[live]
    label: String,
    /// Paths for the fields, when not `node.field`.
    #[live]
    cutoff: String,
    #[live]
    res: String,
    #[live]
    osc: String,
    #[rust]
    values: Fields<f64>,
    #[rust]
    readouts: [Option<makepad_value_pickers::panel::control::DisplayValue>; 2],
    /// In field order, refreshed with the bindings or the score revision.
    #[rust]
    specs: Vec<(String, ParamSpec)>,
    /// Whether a field came from the binding or from its display default.
    #[rust]
    written: Fields<bool>,
    #[rust]
    wave: String,
    #[rust]
    seen: u64,
    #[rust]
    drag: Option<Drag>,
    #[rust]
    hover: bool,
    #[rust]
    plot: Rect,
    #[rust]
    texture: Option<Texture>,
    #[rust]
    row: Vec<f32>,
    #[rust]
    scope: Vec<f32>,
    #[rust]
    scope_gain: f32,
    #[rust]
    level: Ballistics,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    last_time: f64,
}

impl SynthDisplay {
    /// A filter display may share either live axis with a control elsewhere.
    pub fn filter_paths(&self) -> Option<[String; 2]> {
        (self.kind.round() as i32 == 3).then(|| FILTER.map(|field| {
            let path = self.path_override(field);
            if path.is_empty() { format!("{}.{field}", self.node) } else { path.to_owned() }
        }))
    }

    pub fn set_display_value(&mut self, cx: &mut Cx, axis: usize, value: Option<makepad_value_pickers::panel::control::DisplayValue>) {
        if let Some(slot) = self.readouts.get_mut(axis) {
            if *slot != value { *slot = value; self.redraw(cx); }
        }
    }

    fn displayed(&self) -> Fields<f64> {
        let mut values = self.values;
        for (i, live) in self.readouts.iter().enumerate() {
            if let Some(live) = live { values[i] = live.value; }
        }
        values
    }

    fn fields(&self) -> &'static [&'static str] {
        match self.kind.round() as i32 {
            3 => &FILTER,
            2 => &WAVE,
            _ => &[],
        }
    }

    fn path_override(&self, field: &str) -> &str {
        match field {
            "cutoff" => &self.cutoff,
            "res" => &self.res,
            "osc" => &self.osc,
            _ => "",
        }
    }

    fn spec(&self, field: &str, path: &str) -> ParamSpec {
        let (node, key) = path.split_once('.').unwrap_or((&self.node, field));
        if let Some(spec) = synth::shader_param(node, key) {
            return spec;
        }
        let ty = synth::type_of(node).unwrap_or_else(|| "Synth".into());
        spec::spec(&ty, key).or_else(|| spec::spec("Synth", field)).unwrap_or_else(|| ParamSpec::generic(key, None))
    }

    /// The fields as written (held values while a gesture runs).
    fn read(&mut self) {
        self.specs.clear();
        for (i, field) in self.fields().iter().enumerate() {
            let given = self.path_override(field);
            let path = if given.is_empty() { format!("{}.{field}", self.node) } else { given.to_owned() };
            let spec = self.spec(field, &path);
            let value = match host::read(&path) {
                Some(PanelValue::Number(n)) => Some(n),
                Some(PanelValue::Code(code)) if spec.is_choice() => spec.parse(&code, spec.default).ok(),
                Some(PanelValue::Code(code)) => code.trim().parse().ok(),
                _ => None,
            };
            self.values[i] = value.map_or(spec.default, |v| spec.constrain(v));
            self.written[i] = value.is_some();
            if *field == "osc" {
                self.wave = spec.options.get(self.values[i] as usize).cloned().unwrap_or_default();
            }
            self.specs.push((path, spec));
        }
    }

    fn set(&mut self, i: usize, value: f64) {
        if self.values[i] == value { return; }
        if self.readouts.get(i).and_then(Option::as_ref).is_some_and(|v| v.read_only.is_some()) { return; }
        let (path, spec) = &self.specs[i];
        self.values[i] = value;
        self.written[i] = true;
        host::set(path, PanelValue::Code(spec.source_text(value)));
    }

    fn drag_to(&mut self, abs: DVec2, fine: bool) {
        let Some(drag) = &mut self.drag else { return };
        let [(_, cut), (_, res)] = self.specs.as_slice() else { return };
        if drag.fine != fine {
            *drag = Drag { start: abs, from: self.values, fine };
            return;
        }
        let rate = if fine { 0.1 } else { 1.0 };
        let dx = (abs.x - drag.start.x) * rate / self.plot.size.x.max(1.0);
        let dy = (drag.start.y - abs.y) * rate / self.plot.size.y.max(1.0);
        // Moving one axis leaves any inherited value on the other alone.
        let cutoff = if dx == 0.0 { drag.from[0] } else { cut.denorm(cut.norm(drag.from[0]) + dx) };
        let resonance = if dy == 0.0 { drag.from[1] } else { res.denorm(res.norm(drag.from[1]) + dy) };
        self.set(0, cutoff);
        self.set(1, resonance);
    }

    /// The trace for the screen, into `row`.
    fn trace(&mut self, cx: &mut Cx2d) {
        self.row.resize(ROW, 0.0);
        let v = self.displayed();
        match self.kind.round() as i32 {
            3 => {
                let mode = match host::read(&format!("{}.filter", self.node)).map(|v| v.code()) {
                    Some(code) => match code.trim().trim_start_matches('@') {
                        "bp" | "bandpass" => 2,
                        "hp" | "highpass" => 3,
                        "lp" | "lowpass" => 1,
                        "notch" => 4,
                        _ => 0,
                    },
                    None => 0,
                };
                dsp::filter_row(&mut self.row, mode, v[0] as f32, v[1] as f32);
                self.draw_screen.marks.x = dsp::freq_x(v[0] as f32);
            }
            2 => {
                let fm = host::read(&format!("{}.fm", self.node)).and_then(|v| v.number()).map(|(r, _)| {
                    let index = host::read(&format!("{}.index", self.node)).and_then(|v| v.number()).map_or(2.0, |(i, _)| i);
                    (r as f32, index as f32)
                });
                let width = host::read(&format!("{}.width", self.node)).and_then(|v| v.number()).map_or(0.5, |(w, _)| w) as f32;
                dsp::wave_row(&mut self.row, &self.wave, width, fm);
            }
            _ => {
                // The node's newest output, ranged as a bench scope's auto-set.
                self.scope.resize(SCOPE_N, 0.0);
                let live = synth::live();
                let now = cx.seconds_since_app_start();
                let dt = (now - self.last_time).clamp(0.0, 0.2) as f32;
                self.last_time = now;
                let heard = live.as_ref().is_some_and(|l| l.scope(&self.node, &mut self.scope));
                if heard {
                    let peak = self.scope.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                    let want = 0.85 / peak.max(0.04);
                    if self.scope_gain == 0.0 {
                        self.scope_gain = want;
                    }
                    let speed = if want < self.scope_gain { 40.0 } else { 3.0 };
                    self.scope_gain += (want - self.scope_gain) * (1.0 - (-speed * dt).exp());
                    dsp::scope_row(&mut self.row, &self.scope, SCOPE_STRIDE, self.scope_gain);
                } else {
                    self.row.fill(0.5);
                }
                let (peak, rms) = live.as_ref().and_then(|l| l.level(&self.node)).unwrap_or((0.0, 0.0));
                self.level.feed(peak, rms, dt);
            }
        }
    }

    fn upload(&mut self, cx: &mut Cx2d) {
        match &self.texture {
            Some(t) => {
                let mut old = t.take_vec_f32(cx);
                old.clear();
                old.extend_from_slice(&self.row);
                t.put_back_vec_f32(cx, old, None);
            }
            None => {
                self.texture = Some(Texture::new_with_format(cx, TextureFormat::VecRf32 { width: ROW, height: 1, data: Some(self.row.clone()), updated: TextureUpdated::Full }));
            }
        }
        if let (Some(t), Some(shader)) = (&self.texture, self.draw_screen.draw_vars.draw_shader_id) {
            if let Some(slot) = cx.draw_shaders[shader.index].mapping.textures.iter().position(|t| t.id == live_id!(data)) {
                self.draw_screen.draw_vars.set_texture(slot, t);
            }
        }
    }
}

impl Widget for SynthDisplay {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() {
            self.redraw(cx);
        }
        let kind = self.kind.round() as i32;
        match event.hits(cx, self.draw_screen.area()) {
            Hit::FingerHoverOver(_) | Hit::FingerHoverIn(_) => {
                cx.set_cursor(if kind == 3 { MouseCursor::Move } else { MouseCursor::Hand });
                if !self.hover {
                    self.hover = true;
                    self.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = false;
                self.redraw(cx);
            }
            Hit::FingerDown(fe) if fe.is_primary_hit() => {
                synth::select(&self.node);
                if kind == 3 {
                    self.drag = Some(Drag { fine: fe.modifiers.shift, start: fe.abs, from: self.values });
                    self.redraw(cx);
                }
            }
            Hit::FingerMove(fe) if self.drag.is_some() => {
                self.drag_to(fe.abs, fe.modifiers.shift);
                self.redraw(cx);
            }
            Hit::FingerUp(fe) => {
                if self.drag.take().is_none() && kind == 2 && fe.is_over && fe.was_tap() {
                    if let Some((_, spec)) = self.specs.first().filter(|(_, s)| s.is_choice()) {
                        let next = (self.values[0] as usize + 1) % spec.options.len();
                        self.wave = spec.options[next].clone();
                        self.set(0, next as f64);
                    }
                }
                self.redraw(cx);
            }
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let rev = host::revision();
        let fields = self.fields();
        let rebound = fields.len() != self.specs.len() || fields.iter().zip(&self.specs).any(|(&field, (path, _))| {
            let given = self.path_override(field);
            if given.is_empty() { path.split_once('.') != Some((self.node.as_str(), field)) } else { given != path }
        });
        if rebound || (self.seen != rev && self.drag.is_none()) {
            if rebound {
                self.drag = None;
            }
            self.seen = rev;
            self.read();
        }
        // What a module's presets, morph and dice move.
        for (path, spec) in &self.specs {
            let kind = if spec.is_choice() {
                BoundKind::Choice(spec.options.iter().map(|o| makepad_score_live::model::shader_choice(o)).collect())
            } else {
                BoundKind::Numbers { lo: spec.min, hi: spec.max, step: spec.step() }
            };
            host::register(Bound { path: path.clone(), kind });
        }
        let p = makepad_look::palette::get(cx);
        let rect = cx.walk_turtle(walk);
        let kind = self.kind.round() as i32;
        self.trace(cx);
        self.upload(cx);
        // The plot: the screen's inner area below its caption band.
        let band = 18.0;
        self.plot = Rect { pos: rect.pos + dvec2(3.0, 3.0 + band), size: dvec2((rect.size.x - 6.0).max(0.0), (rect.size.y - 10.0 - band).max(0.0)) };
        let d = &mut self.draw_screen;
        d.face = color(p.panel, 1.0);
        d.screen = color(p.glass_scope, 1.0);
        d.ink = color(if kind == 1 { p.glass_wave } else { p.glass_accent }, 1.0);
        d.kind = kind as f32;
        d.row = 0.5;
        d.count = 48.0;
        d.scale = 1.0;
        d.band = band as f32;
        d.glow = 0.35;
        d.bezel = 1.0;
        d.under = -1.0;
        d.hover = if self.hover || self.drag.is_some() { 1.0 } else { 0.0 };
        d.draw_abs(cx, rect);
        // A fast body with a separate peak mark on the same dB scale.
        let peak_ink = if self.level.peak >= 1.0 { p.glass_fail } else if self.level.peak >= 0.5 { p.glass_found } else { p.glass_core };
        if kind == 1 && self.plot.size.y >= 2.0 {
            let h = self.plot.size.y;
            let at = self.plot.pos + dvec2(self.plot.size.x - 7.0, 0.0);
            let body = Ballistics::height(self.level.rms) as f64 * h;
            let peak = Ballistics::height(self.level.peak) as f64 * h;
            self.draw_mark.color = color(p.glass_dead, 1.0);
            self.draw_mark.draw_abs(cx, Rect { pos: at, size: dvec2(5.0, h) });
            if body > 0.0 {
                self.draw_mark.color = color(p.glass_wave, 1.0);
                self.draw_mark.draw_abs(cx, Rect { pos: at + dvec2(0.0, h - body), size: dvec2(5.0, body) });
            }
            if peak > 0.0 {
                self.draw_mark.color = color(peak_ink, 1.0);
                self.draw_mark.draw_abs(cx, Rect { pos: at + dvec2(0.0, (h - peak).min(h - 2.0)), size: dvec2(5.0, 2.0) });
            }
        }
        // The caption: what it is and its values.
        let caption = if self.label.is_empty() {
            match kind {
                3 => "FILTER",
                2 => "WAVE",
                _ => "SOUND",
            }
            .to_string()
        } else {
            self.label.to_uppercase()
        };
        let v = self.displayed();
        let fallback = |i: usize| !self.written[i] && self.readouts[i].is_none();
        let value = |i: usize| self.specs[i].1.display(v[i]);
        let values = match kind {
            3 => match (fallback(0), fallback(1)) {
                (true, true) => format!("Defaults  {}  Q {}", value(0), value(1)),
                (true, false) => format!("{} (default)  Q {}", value(0), value(1)),
                (false, true) => format!("{}  Q {} (default)", value(0), value(1)),
                _ => format!("{}  Q {}", value(0), value(1)),
            },
            2 if fallback(0) => format!("{} (default)", value(0)),
            2 => value(0),
            _ if self.level.peak > 0.0 => format!("PK {:.1} dB", 20.0 * self.level.peak.log10()),
            _ => "PK –∞ dB".into(),
        };
        let room = rect.size.x - 18.0;
        let (values, _) = fit_text(&self.draw_small, cx, &values, room);
        let w = makepad_widgets::badge::advance(&self.draw_small, cx, &values);
        let y = rect.pos.y + 3.0 + band * 0.5 - 5.5;
        if room - w >= 22.0 {
            let (title, _) = fit_text(&self.draw_text, cx, &format!("{caption}  {}", self.node), room - w - 8.0);
            self.draw_text.color = color(p.glass_ink_soft, 1.0);
            self.draw_text.draw_abs(cx, dvec2(rect.pos.x + 9.0, y), &title);
        }
        self.draw_small.color = color(if kind == 1 { peak_ink } else if self.hover || self.drag.is_some() { p.glass_accent_tint } else { p.glass_ink }, 1.0);
        self.draw_small.draw_abs(cx, dvec2(rect.pos.x + rect.size.x - 9.0 - w, y), &values);
        if kind == 1 {
            self.next_frame = cx.new_next_frame();
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_trigger_leaves_room_for_the_trace() {
        let mut row = [0.0; ROW];
        let tone: Vec<f32> = (0..SCOPE_N).map(|i| (i as f32 * std::f32::consts::TAU / 64.0).sin()).collect();
        dsp::scope_row(&mut row, &tone, SCOPE_STRIDE, 1.0);
        assert!(row[0] > 0.5 && row[1] > row[0]);
        assert!(row.iter().any(|&v| v < 0.1) && row.iter().any(|&v| v > 0.9));
    }
}
