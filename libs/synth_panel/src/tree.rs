//! `ScoreTree{}`: the top of every synth panel, the score as a tree. Each
//! voice (a loop) is a row: its name, what it plays as a small roll, a
//! meter, mute and solo, level and pan (dragged: heard at once, written at
//! the release). Under it, its instrument: its name and what it is, with
//! the instrument switch.
//!
//! The tree unfolds in place, right under the voice: a click on a voice or
//! its instrument opens the instrument switch (a compact list: resting on
//! a row plays it, a click switches, one undo step, and the list closes)
//! and the instrument's tweaks (the panel's `SynthTweaks` for it, drawn
//! here); "variations" opens the voice's timeline and melody variants (the
//! panel's `SynthTrack`, drawn here). The same click again folds it.

use crate::browser::Browser;
use crate::host::{self as synth, Inline, Track};
use makepad_value_pickers::panel::control::{fit_text, DrawPanelShape, R_CARD, R_CONTROL};
use makepad_value_pickers::panel::host::{self, PanelValue};
use makepad_widgets::badge::advance;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.ScoreTreeBase = #(ScoreTree::register_widget(vm))
    /** The score's voices and their instruments: mute, solo, level, pan, the instrument switch; unfolds a voice's controls or variants under it. */
    mod.widgets.ScoreTree = set_type_default() do mod.widgets.ScoreTreeBase{
        width: Fill height: Fit margin: Inset{left: 6 right: 6}
        draw_text +: {text_style: theme.font_regular{font_size: 8.5}}
        draw_bold +: {text_style: theme.font_bold{font_size: 8.5}}
        draw_small +: {text_style: theme.font_regular{font_size: 7.5}}
    }
}

fn color(value: u32, alpha: f32) -> Vec4f {
    let mut c = Vec4f::from_u32(value);
    c.w *= alpha;
    c
}

/// What an instrument is, in words, from its label as the score writes it
/// (`Instrument @soundfont @harp`): its program when that is not its name,
/// and where it comes from (`pizzicato · soundfont`, `soundfont`, `synth`).
fn instrument_words(name: &str, label: &str) -> String {
    let mut words = label.split_whitespace();
    let kind = words.next().unwrap_or("").to_lowercase();
    let fields: Vec<String> = words.map(|w| w.trim_start_matches('@').replace('_', " ")).collect();
    let same = |f: &str| f.eq_ignore_ascii_case(name) || f.replace(' ', "_").eq_ignore_ascii_case(name);
    match fields.as_slice() {
        [] => kind,
        [only] if same(only) => "built in".to_string(),
        [only] => only.clone(),
        [source, .., program] if same(program) => source.clone(),
        [source, .., program] => format!("{program} · {source}"),
    }
}

const HEAD: f64 = 26.0;
const VOICE: f64 = 28.0;
const INST: f64 = 24.0;
/// The instrument browser's height under a voice.
const LIST: f64 = 400.0;
/// The unfolded part's indent (under the instrument's name).
const INDENT: f64 = 20.0;

#[derive(Clone, Debug, PartialEq)]
enum Hot {
    Voice(String),
    Vary(String),
    /// A voice's instrument row: (voice, instrument).
    Instrument(String, String),
    Switch(String, String),
    Mute(String, bool),
    Solo(String, bool),
    Level(Slider),
}

#[derive(Clone, Debug, PartialEq)]
struct Slider {
    voice: String,
    field: &'static str,
    x: f64,
    width: f64,
    min: f64,
    max: f64,
    value: f64,
}

impl Slider {
    /// A click jumps to the pointer, Shift starts at the current value.
    /// Following deltas keep the thumb in place when Shift changes.
    fn slide(&mut self, x: f64, fine: bool) {
        let scale = if fine { 0.1 } else { 1.0 };
        self.value = (self.value + (x - self.x) / self.width * (self.max - self.min) * scale).clamp(self.min, self.max);
        self.x = x;
        host::set(&format!("{}.{}", self.voice, self.field), PanelValue::Code(makepad_edit_values::number::fmt_num(self.value, 2)));
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct ScoreTree {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawPanelShape,
    #[live]
    draw_cell: DrawPanelShape,
    #[live]
    draw_text: DrawText,
    #[live]
    draw_bold: DrawText,
    #[live]
    draw_small: DrawText,
    #[rust]
    hots: Vec<(Rect, Hot)>,
    /// The voice unfolded by a click here (its own or its instrument's).
    #[rust]
    unfold: Option<String>,
    /// The instrument switch open under a voice: (voice, instrument).
    #[rust]
    open: Option<(String, String)>,
    #[live]
    browser: Browser,
    #[rust]
    drag: Option<Slider>,
    #[rust]
    hover: Option<Rect>,
    /// What was last brought into view (a voice unfolded, and how).
    #[rust]
    shown: Option<(String, bool)>,
    #[rust]
    next_frame: NextFrame,
}

impl ScoreTree {
    /// The voice unfolded now and whether for its variations: the one
    /// clicked here while the selection is still its own, else the voice
    /// selected elsewhere (or the first that plays the instrument selected).
    fn unfolded(&self, tracks: &[Track]) -> Option<(String, bool)> {
        let selected = synth::selected()?;
        let variations = synth::selected_for_variations();
        if let Some(voice) = &self.unfold {
            if let Some(t) = tracks.iter().find(|t| t.name == *voice) {
                if selected == t.name || t.instrument.as_deref() == Some(selected.as_str()) {
                    return Some((voice.clone(), variations));
                }
            }
        }
        tracks.iter().find(|t| t.name == selected).or_else(|| tracks.iter().find(|t| t.instrument.as_deref() == Some(selected.as_str()))).map(|t| (t.name.clone(), variations))
    }

    fn open_list(&mut self, cx: &mut Cx, voice: &str, inst: &str) {
        self.browser.inline = true;
        self.browser.open(inst);
        self.open = Some((voice.to_string(), inst.to_string()));
        cx.set_key_focus(self.draw_bg.area());
        synth::set_searching(true);
    }

    fn close_list(&mut self, cx: &mut Cx) {
        if self.open.take().is_some() {
            self.browser.close();
            // The keys were the search's: its text input goes, and the
            // page's keys (Space plays) come back.
            if cx.has_key_focus(self.draw_bg.area()) {
                cx.hide_text_ime();
                cx.set_key_focus(Area::Empty);
            }
        }
        synth::set_searching(false);
    }

    /// A voice (or its instrument, `node`) unfolded for its controls, or
    /// folded when that is what shows.
    fn toggle_controls(&mut self, cx: &mut Cx, voice: &str, node: &str, inst: Option<&str>) {
        let tracks = synth::tracks();
        let showing = self.unfolded(&tracks).is_some_and(|(v, vars)| v == voice && !vars) && synth::selected().as_deref() == Some(node);
        if showing {
            self.fold(cx);
            return;
        }
        synth::select(node);
        self.unfold = Some(voice.to_string());
        match inst {
            Some(inst) => self.open_list(cx, voice, inst),
            None => self.close_list(cx),
        }
    }

    fn fold(&mut self, cx: &mut Cx) {
        self.close_list(cx);
        self.unfold = None;
        synth::unselect();
    }

    fn handle_hit(&mut self, cx: &mut Cx, hit: Hit) {
        let hot_at = |abs: DVec2, hots: &[(Rect, Hot)]| hots.iter().find(|(r, _)| r.contains(abs)).map(|(_, h)| h.clone());
        match hit {
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                let over = self.hots.iter().find(|(r, _)| r.contains(fe.abs));
                cx.set_cursor(if matches!(over, Some((_, Hot::Level(_)))) { MouseCursor::EwResize } else { MouseCursor::Hand });
                let hover = over.map(|(r, _)| *r);
                if self.hover != hover {
                    self.hover = hover;
                    self.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = None;
                self.redraw(cx);
            }
            Hit::KeyFocus(_) => synth::set_searching(self.open.is_some()),
            Hit::KeyFocusLost(_) => {
                if self.open.is_some() {
                    cx.hide_text_ime();
                }
                synth::set_searching(false);
            }
            Hit::FingerDown(fe) if fe.is_primary_hit() => {
                if let Some(Hot::Level(mut slider)) = hot_at(fe.abs, &self.hots) {
                    if fe.modifiers.shift {
                        slider.x = fe.abs.x;
                    } else {
                        slider.slide(fe.abs.x, false);
                    }
                    self.drag = Some(slider);
                    self.redraw(cx);
                }
            }
            Hit::FingerMove(fe) => {
                if let Some(slider) = &mut self.drag {
                    slider.slide(fe.abs.x, fe.modifiers.shift);
                    self.redraw(cx);
                }
            }
            Hit::FingerUp(fe) => {
                if self.drag.take().is_some() {
                    self.hover = None;
                    self.redraw(cx);
                    return;
                }
                if !(fe.is_over && fe.was_tap()) {
                    return;
                }
                let tracks = synth::tracks();
                let inst_of = |v: &str| tracks.iter().find(|t| t.name == v).and_then(|t| t.instrument.clone());
                match hot_at(fe.abs, &self.hots) {
                    Some(Hot::Voice(v)) => {
                        let inst = inst_of(&v);
                        self.toggle_controls(cx, &v, &v, inst.as_deref());
                    }
                    Some(Hot::Instrument(v, i)) => self.toggle_controls(cx, &v, &i, Some(&i)),
                    Some(Hot::Vary(v)) => {
                        if self.unfolded(&tracks).is_some_and(|(u, vars)| u == v && vars) {
                            self.fold(cx);
                        } else {
                            self.close_list(cx);
                            synth::select_variations(&v);
                            self.unfold = Some(v);
                        }
                    }
                    Some(Hot::Switch(v, i)) => {
                        if self.open.as_ref().is_some_and(|(ov, oi)| *ov == v && *oi == i) {
                            self.close_list(cx);
                        } else {
                            // Under its voice, with the instrument's tweaks.
                            if self.unfolded(&tracks).is_none_or(|(u, vars)| u != v || vars) {
                                synth::select(&i);
                                self.unfold = Some(v.clone());
                            }
                            self.open_list(cx, &v, &i);
                        }
                    }
                    Some(Hot::Mute(v, on)) => host::set(&format!("{v}.mute"), PanelValue::Code((!on).to_string())),
                    Some(Hot::Solo(v, on)) => host::set(&format!("{v}.solo"), PanelValue::Code((!on).to_string())),
                    _ => {}
                }
                self.redraw(cx);
            }
            _ => {}
        }
    }

    /// Draw the panel's widgets registered for the voice in its unfolded
    /// part: its variants, or the tweaks of its instrument (and its own).
    fn draw_inline(&mut self, cx: &mut Cx2d, scope: &mut Scope, voice: &Track, variations: bool) -> usize {
        let mut drawn = 0;
        for (what, uid) in synth::inline_widgets() {
            let wanted = match &what {
                Inline::Track => variations,
                Inline::Tweaks(node) => !variations && (*node == voice.name || voice.instrument.as_deref() == Some(node.as_str())),
            };
            if !wanted {
                continue;
            }
            let widget = cx.widget_tree().widget(uid);
            if widget.is_empty() {
                // Gone with a panel mounted before this one.
                synth::forget_inline(uid);
                continue;
            }
            synth::set_drawing_inline(true);
            widget.draw_all(cx, scope);
            synth::set_drawing_inline(false);
            drawn += 1;
        }
        drawn
    }
}

impl Widget for ScoreTree {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() {
            if self.browser.tick() {
                self.next_frame = cx.new_next_frame();
            }
            self.redraw(cx);
        }
        // The open browser has its own events (the keys while the tree
        // has them).
        if self.browser.is_open() {
            let keys = matches!(event, Event::KeyDown(_) | Event::KeyUp(_) | Event::TextInput(_));
            if !keys || cx.has_key_focus(self.draw_bg.area()) {
                let out = self.browser.handle_event(cx, event);
                if out.close {
                    self.close_list(cx);
                }
                if out.redraw {
                    self.redraw(cx);
                    self.next_frame = cx.new_next_frame();
                }
                if out.consumed {
                    if matches!(event, Event::MouseDown(_)) {
                        // The press is the tree's: held here, so the window
                        // around it does not take the keys from the search.
                        let _ = event.hits(cx, self.draw_bg.area());
                        cx.set_key_focus_from_user(self.draw_bg.area());
                    }
                    return;
                }
            }
        }
        // The unfolded parts belong to their own controls.
        let hit = event.hits_with_test(cx, self.draw_bg.area(), |abs, rect, _| {
            rect.contains(abs) && self.hots.iter().any(|(r, _)| r.contains(abs))
        });
        self.handle_hit(cx, hit);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let tracks: Vec<Track> = synth::tracks();
        let p = makepad_look::palette::get(cx);
        let selected = synth::selected();
        let unfolded = self.unfolded(&tracks);
        // The switch belongs to the voice unfolded.
        if self.open.as_ref().is_some_and(|(v, _)| unfolded.as_ref().is_none_or(|(u, vars)| u != v || *vars)) {
            self.close_list(cx);
        }
        // The tree is one rounded card; each voice a compact row, its
        // instrument a quiet line under it.
        self.draw_bg.shape = 0.0;
        self.draw_bg.radius = R_CARD;
        self.draw_bg.stroke = 1.0;
        self.draw_bg.fill = color(p.row, 1.0);
        self.draw_bg.edge = color(p.separator, 1.0);
        self.draw_bg.begin(cx, walk, Layout { padding: Inset { bottom: 6.0, ..Inset::default() }, ..Layout::flow_down() });
        self.hots.clear();
        let row_walk = |h: f64| Walk { width: Size::fill(), height: Size::Fixed(h), ..Walk::default() };
        let head = cx.walk_turtle(row_walk(HEAD));
        let x0 = head.pos.x;
        let x1 = x0 + head.size.x;
        // The mixer runs in aligned columns. The name and miniature roll
        // share what remains, with the two actions on the instrument row.
        let amp_w = (head.size.x * 0.16).clamp(38.0, 72.0);
        let pan_w = (head.size.x * 0.12).clamp(30.0, 56.0);
        let pan_x = x1 - 12.0 - pan_w;
        let amp_x = pan_x - 12.0 - amp_w;
        let solo_x = amp_x - 30.0;
        let mute_x = solo_x - 24.0;
        let vary_w = advance(&self.draw_small, cx, "Variations") + 14.0;
        let vary_x = x1 - 10.0 - vary_w;
        let switch_w = advance(&self.draw_small, cx, "Switch") + 26.0;
        let switch_x = vary_x - 6.0 - switch_w;
        let name_w = ((mute_x - x0 - 26.0) * 0.48).clamp(38.0, 100.0);
        let cy = head.center().y;
        self.draw_small.color = color(p.secondary, 1.0);
        self.draw_small.draw_abs(cx, dvec2(x0 + 10.0, cy - 5.0), &format!("VOICES   {}", tracks.len()));
        for (x, w, label) in [(amp_x, amp_w, "LEVEL"), (pan_x, pan_w, "PAN")] {
            let tw = advance(&self.draw_small, cx, label);
            self.draw_small.draw_abs(cx, dvec2(x + (w - tw) * 0.5, cy - 5.0), label);
        }
        let live = synth::live();
        let mut bring_into_view = None;
        for t in &tracks {
            // The voice row.
            let row = cx.walk_turtle(row_walk(VOICE));
            let y = row.pos.y;
            let cy = row.center().y;
            self.draw_cell.fill_round(cx, Rect { pos: row.pos + dvec2(8.0, 0.0), size: dvec2(row.size.x - 16.0, 1.0) }, color(p.separator, 1.0), 0.0);
            let open_here = unfolded.as_ref().is_some_and(|(u, _)| *u == t.name);
            let is_selected = selected.as_deref() == Some(t.name.as_str());
            if is_selected || open_here {
                let wash = Rect { pos: dvec2(x0 + 4.0, y + 1.0), size: dvec2(row.size.x - 8.0, VOICE - 2.0) };
                self.draw_cell.fill_round(cx, wash, color(p.accent_wash, if is_selected { 1.0 } else { 0.55 }), R_CONTROL);
            }
            let dim = if t.mute { 0.45 } else { 1.0 };
            self.draw_bold.color = color(p.text_hi, dim);
            let (name, _) = fit_text(&self.draw_bold, cx, &t.name, name_w);
            self.draw_bold.draw_abs(cx, dvec2(x0 + 10.0, cy - 6.0), &name);
            let roll_x = x0 + 16.0 + name_w;
            let roll = Rect { pos: dvec2(roll_x, y + 5.0), size: dvec2((mute_x - 14.0 - roll_x).max(0.0), VOICE - 10.0) };
            self.draw_cell.fill_round(cx, roll, color(p.well, 1.0), 3.0);
            let (lo, hi) = t.notes.iter().filter(|n| !n.4).fold((f32::MAX, f32::MIN), |(a, b), n| (a.min(n.1), b.max(n.1)));
            let span = if hi > lo { (hi - lo) as f64 } else { 12.0 };
            for n in &t.notes {
                let nx = roll.pos.x + 2.0 + n.0 / t.beats.max(1.0) * (roll.size.x - 4.0);
                if nx > roll.pos.x + roll.size.x - 3.0 {
                    continue;
                }
                let nw = (n.2 as f64 / t.beats.max(1.0) * (roll.size.x - 4.0)).max(2.0).min(roll.pos.x + roll.size.x - 2.0 - nx);
                let ny = if n.4 { roll.pos.y + roll.size.y * 0.5 - 1.0 } else { roll.pos.y + roll.size.y - 3.0 - ((n.1 - lo) as f64 / span) * (roll.size.y - 6.0) };
                self.draw_cell.fill_round(cx, Rect { pos: dvec2(nx, ny), size: dvec2(nw, 2.0) }, color(p.accent, 0.4 + 0.6 * n.3.clamp(0.0, 1.0) * dim), 1.0);
            }
            self.hots.push((Rect { pos: row.pos, size: dvec2(mute_x - 3.0 - x0, VOICE) }, Hot::Voice(t.name.clone())));
            // A slim, logarithmic peak meter beside the roll.
            let level = live.as_ref().and_then(|l| l.level(&t.name)).map_or(0.0, |(peak, _)| peak);
            let mh = crate::dsp::Ballistics::height(level) as f64 * roll.size.y;
            let meter = Rect { pos: dvec2(mute_x - 10.0, roll.pos.y), size: dvec2(4.0, roll.size.y) };
            self.draw_cell.fill_round(cx, meter, color(p.well, 1.0), 1.5);
            if mh > 0.5 {
                let ink = if level >= 1.0 { p.hot } else if level >= 0.5 { p.amber } else { p.teal };
                self.draw_cell.fill_round(cx, Rect { pos: meter.pos + dvec2(0.0, meter.size.y - mh), size: dvec2(4.0, mh) }, color(ink, 1.0), 1.5);
            }
            for (label, on, hot, x, lit) in [("M", t.mute, Hot::Mute(t.name.clone(), t.mute), mute_x, p.amber), ("S", t.solo, Hot::Solo(t.name.clone(), t.solo), solo_x, p.accent)] {
                let r = Rect { pos: dvec2(x, cy - 10.0), size: dvec2(20.0, 20.0) };
                let hit = r.add_margin(dvec2(2.0, 3.0));
                if on {
                    self.draw_cell.fill_round(cx, r, color(lit, 1.0), R_CONTROL);
                } else {
                    let fill = if self.hover == Some(hit) { p.control_hover } else { p.raised };
                    self.draw_cell.edged_round(cx, r, color(fill, 1.0), color(p.line, 1.0), 1.0, R_CONTROL);
                }
                self.draw_small.color = color(if on { p.on_accent } else { p.label }, 1.0);
                let lw = advance(&self.draw_small, cx, label);
                self.draw_small.draw_abs(cx, dvec2(r.center().x - lw * 0.5, cy - 5.0), label);
                self.hots.push((hit, hot));
            }
            for (field, x, w, lo, hi, v) in [("amp", amp_x, amp_w, 0.0, 2.0, t.amp), ("pan", pan_x, pan_w, -1.0, 1.0, t.pan)] {
                let hit = Rect { pos: dvec2(x - 4.0, y + 2.0), size: dvec2(w + 8.0, VOICE - 4.0) };
                let dragging = self.drag.as_ref().filter(|drag| drag.voice == t.name && drag.field == field);
                let hot = dragging.is_some() || (self.drag.is_none() && self.hover == Some(hit));
                let value = dragging.map_or(v, |drag| drag.value);
                let track = Rect { pos: dvec2(x, cy - 2.0), size: dvec2(w, 4.0) };
                self.draw_cell.fill_round(cx, track, color(p.track, 1.0), 2.0);
                let thumb = x + w * ((value - lo) / (hi - lo)).clamp(0.0, 1.0);
                let start = if field == "pan" { track.center().x } else { x };
                self.draw_cell.fill_round(cx, Rect { pos: dvec2(start.min(thumb), cy - 2.0), size: dvec2((thumb - start).abs(), 4.0) }, color(p.accent, dim), 2.0);
                self.draw_cell.fill_round(cx, Rect { pos: dvec2(track.center().x - 0.5, cy - 5.0), size: dvec2(1.0, 10.0) }, color(p.secondary, 0.8), 0.5);
                let radius = if hot { 6.0 } else { 5.0 };
                self.draw_cell.edged_round(cx, Rect { pos: dvec2(thumb - radius, cy - radius), size: dvec2(2.0 * radius, 2.0 * radius) }, color(if hot { p.accent_soft } else { p.text_bright }, 1.0), color(p.row, 1.0), 1.0, radius as f32);
                if hot {
                    let text = if field == "amp" {
                        format!("{:.0}%", value * 100.0)
                    } else if value.abs() < 0.005 {
                        "C".to_string()
                    } else {
                        format!("{}{:.0}", if value < 0.0 { "L" } else { "R" }, value.abs() * 100.0)
                    };
                    let tw = advance(&self.draw_small, cx, &text);
                    let readout = Rect { pos: dvec2(mute_x - 14.0 - roll.size.x.max(tw + 8.0), roll.pos.y), size: dvec2(roll.size.x.max(tw + 8.0), roll.size.y) };
                    self.draw_cell.fill_round(cx, readout, color(p.well, 1.0), 3.0);
                    self.draw_small.color = color(p.accent_soft, 1.0);
                    self.draw_small.draw_abs(cx, dvec2(readout.center().x - tw * 0.5, cy - 5.0), &text);
                }
                self.hots.push((hit, Hot::Level(Slider { voice: t.name.clone(), field, x: thumb, width: w, min: lo, max: hi, value })));
            }
            if open_here && self.shown != unfolded {
                bring_into_view = Some(row);
            }
            // Its instrument: a thin elbow from the voice, the instrument's
            // name, what it is (dimmed), and one small switch.
            let inst = t.instrument.clone().unwrap_or_default();
            let row = cx.walk_turtle(row_walk(INST));
            let y = row.pos.y;
            let cy = y + INST * 0.5;
            if !inst.is_empty() && selected.as_deref() == Some(inst.as_str()) && open_here {
                let wash = Rect { pos: dvec2(x0 + 26.0, y + 1.0), size: dvec2(row.size.x - 30.0, INST - 2.0) };
                self.draw_cell.fill_round(cx, wash, color(p.accent_wash, 0.7), R_CONTROL);
            }
            self.draw_cell.fill_round(cx, Rect { pos: dvec2(x0 + 16.0, y - 3.0), size: dvec2(1.0, cy - y + 3.0) }, color(p.line_soft, 1.0), 0.5);
            self.draw_cell.fill_round(cx, Rect { pos: dvec2(x0 + 16.0, cy), size: dvec2(8.0, 1.0) }, color(p.line_soft, 1.0), 0.5);
            let picking = self.open.as_ref().is_some_and(|(v, i)| *v == t.name && *i == inst);
            let room = (if inst.is_empty() { vary_x } else { switch_x }) - x0 - 36.0;
            if inst.is_empty() {
                self.draw_small.color = color(p.muted, dim);
                let (empty, _) = fit_text(&self.draw_small, cx, "No instrument", room);
                self.draw_small.draw_abs(cx, dvec2(x0 + 30.0, cy - 5.0), &empty);
            } else {
                self.draw_text.color = color(p.text, dim);
                let (name, _) = fit_text(&self.draw_text, cx, &inst, room);
                self.draw_text.draw_abs(cx, dvec2(x0 + 30.0, cy - 6.0), &name);
                let nw = advance(&self.draw_text, cx, &name);
                let what = instrument_words(&inst, &t.inst_label);
                if !what.is_empty() && room - nw > 30.0 {
                    let (what, _) = fit_text(&self.draw_small, cx, &what, room - nw - 10.0);
                    self.draw_small.color = color(p.muted, dim);
                    self.draw_small.draw_abs(cx, dvec2(x0 + 30.0 + nw + 8.0, cy - 5.0), &what);
                }
            }
            if !inst.is_empty() {
                self.hots.push((Rect { pos: dvec2(x0 + 26.0, y), size: dvec2(room + 8.0, INST) }, Hot::Instrument(t.name.clone(), inst.clone())));
                let label = if picking { "Close" } else { "Switch" };
                let r = Rect { pos: dvec2(switch_x, cy - 10.0), size: dvec2(switch_w, 20.0) };
                let face = p.pick(picking, self.hover == Some(r), p.raised);
                self.draw_cell.edged_round(cx, r, color(face.fill, 1.0), color(face.edge, 1.0), 1.0, R_CONTROL);
                self.draw_small.color = color(face.ink, 1.0);
                self.draw_small.draw_abs(cx, dvec2(r.pos.x + 8.0, cy - 5.0), label);
                self.draw_cell.chevron(cx, Rect { pos: dvec2(r.pos.x + r.size.x - 17.0, cy - 6.0), size: dvec2(12.0, 12.0) }, color(if picking { p.text_hi } else { p.muted }, 1.0), picking);
                self.hots.push((r, Hot::Switch(t.name.clone(), inst.clone())));
            }
            let varying = unfolded.as_ref().is_some_and(|(u, vars)| *u == t.name && *vars);
            let r = Rect { pos: dvec2(vary_x, cy - 10.0), size: dvec2(vary_w, 20.0) };
            let face = p.pick(varying, self.hover == Some(r), p.raised);
            self.draw_cell.edged_round(cx, r, color(face.fill, 1.0), color(face.edge, 1.0), 1.0, R_CONTROL);
            self.draw_small.color = color(face.ink, 1.0);
            self.draw_small.draw_abs(cx, dvec2(r.pos.x + 7.0, cy - 5.0), "Variations");
            self.hots.push((r, Hot::Vary(t.name.clone())));
            if !open_here {
                continue;
            }
            // Unfolded: the switch's list, then the voice's controls or
            // variants, indented under the instrument, a rule beside them.
            cx.begin_turtle(Walk::fill_fit(), Layout { padding: Inset { left: INDENT, right: 6.0, top: 2.0, bottom: 8.0 }, spacing: 6.0, ..Layout::flow_down() });
            if picking {
                let list = cx.walk_turtle(row_walk(LIST));
                if self.browser.draw(cx, list) {
                    self.next_frame = cx.new_next_frame();
                }
            }
            let variations = unfolded.as_ref().is_some_and(|(_, vars)| *vars);
            if self.draw_inline(cx, scope, t, variations) == 0 && !picking {
                let line = cx.walk_turtle(row_walk(18.0));
                self.draw_small.color = color(p.muted, 1.0);
                let words = if inst.is_empty() { "No instrument assigned" } else { "Generate a panel to add controls" };
                let (words, _) = fit_text(&self.draw_small, cx, words, line.size.x - 12.0);
                self.draw_small.draw_abs(cx, line.pos + dvec2(6.0, 4.0), &words);
            }
            let part = cx.end_turtle();
            self.draw_cell.fill_round(cx, Rect { pos: dvec2(part.pos.x + 12.0, part.pos.y + 2.0), size: dvec2(2.0, (part.size.y - 10.0).max(0.0)) }, color(p.accent, 0.5), 1.0);
        }
        self.draw_bg.end(cx);
        self.browser.raise_text_input(cx, self.draw_bg.area());
        // Just unfolded: the voice comes into view when it is low in the
        // panel, its unfolded part under it.
        if let Some(row) = bring_into_view {
            makepad_value_pickers::panel::host::scroll_to(row);
        }
        if unfolded.is_none() || bring_into_view.is_some() {
            self.shown = unfolded;
        }
        if live.as_ref().is_some_and(|l| l.playing()) {
            self.next_frame = cx.new_next_frame();
        }
        DrawStep::done()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_fine_drag_is_relative_to_the_last_position() {
        let mut slider = Slider { voice: "part".into(), field: "pan", x: 50.0, width: 100.0, min: -1.0, max: 1.0, value: 0.0 };
        slider.slide(75.0, false);
        assert_eq!(slider.value, 0.5);
        slider.slide(65.0, true);
        assert!((slider.value - 0.48).abs() < 1e-8);
        slider.slide(65.0, false);
        assert!((slider.value - 0.48).abs() < 1e-8);
        slider.slide(-10.0, false);
        assert_eq!(slider.value, -1.0);
    }
}
