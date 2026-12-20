//! The voice pill: what the desktop hears, while it hears it.
//!
//! A frosted card over the desk, above the dock or taskbar and below the menu
//! bar: the live waveform, the words (confirmed crisp, the unsettled tail
//! muted), where they are going, and the confirmation card when a spoken
//! request wants to do something that cannot be undone. The window manager
//! owns the state ([`HudModel`]) and the clicks ([`ShellVoiceHud::hit`]).

use makepad_widgets::*;

use super::bar::{mic_dot, MIC_DOT_SLOT};
use super::ui::{rect, DrawShellFill, HAlign, ShellDraw};
use super::{alpha, rgb};
use crate::desk::WmState;
use crate::voice_ctrl::{VoiceMode, VoiceRing};
use std::sync::Arc;

const WIDTH: f64 = 600.0;
const HEIGHT: f64 = 84.0;
const CARD_HEIGHT: f64 = 124.0;
const PAD: f64 = 16.0;
const GAP: f64 = 8.0;
const ROW: f64 = 28.0;
const BARS: f64 = 16.0;
const BAR_PITCH: f64 = 5.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HudModel {
    pub mode: VoiceMode,
    /// The mic is open.
    pub listening: bool,
    /// Said instead of words while there are none: loading, sending, why not.
    pub status: String,
    pub confirmed: String,
    pub tentative: String,
    /// The app the words concern.
    pub target: String,
    pub latency_ms: Option<u32>,
    /// The confirmation asked for: (what asks to do what, with what).
    pub card: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudHit {
    Confirm,
    Cancel,
    Mode,
    /// Elsewhere on the pill: the press is its, and does nothing.
    Pill,
}

/// Where the pill goes on `screen`: centred, a margin above what the screen
/// keeps at the bottom (dock, taskbar), and never up into the menu bar.
pub fn pill_rect(screen: Rect, top: f64, bottom: f64, card: bool) -> Rect {
    let w = WIDTH.min(screen.size.x - PAD * 2.0).max(0.0);
    let h = if card { CARD_HEIGHT } else { HEIGHT };
    let x = (screen.pos.x + (screen.size.x - w) * 0.5).floor();
    let lowest = screen.pos.y + screen.size.y - bottom - PAD - h;
    let y = lowest.max(screen.pos.y + top + GAP).floor();
    rect(x, y, w, h)
}

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.ShellVoiceHudBase = #(ShellVoiceHud::register_widget(vm))
    mod.widgets.ShellVoiceHud = set_type_default() do mod.widgets.ShellVoiceHudBase {
        width: Fill
        height: Fill
        draw_bg +: {}
        d +: {}
        glass: Win11Flyout{
            draw_bg +: {
                corner_radius: 22.0
                rim_alpha: 0.45
                specular_strength: 0.12
                shadow_radius: 40.0
                shadow_sigma: 14.0
                shadow_offset: vec2(0.0, 10.0)
            }
        }
    }
}

/// What the surroundings say about the drawing.
#[derive(Clone, Default)]
pub struct HudLook {
    pub dark: bool,
    pub top: f64,
    pub bottom: f64,
}

#[derive(Script, ScriptHook, Widget)]
pub struct ShellVoiceHud {
    #[uid]
    uid: WidgetUid,
    #[source]
    source: ScriptObjectRef,
    #[walk]
    walk: Walk,
    #[layout]
    layout: Layout,
    #[redraw]
    #[live]
    draw_bg: DrawShellFill,
    #[live]
    d: ShellDraw,
    #[live]
    glass: WidgetRef,
    #[redraw]
    #[area]
    #[rust]
    area: Area,
    #[rust]
    model: Option<HudModel>,
    #[rust]
    ring: Option<Arc<VoiceRing>>,
    #[rust]
    look: HudLook,
    /// This frame's blur of the desk, as the dock samples it; `None` draws an
    /// opaque card (Reduce Transparency, or nothing to blur).
    #[rust]
    backdrop: Option<gauss_view::GaussBlurSnapshot>,
    #[rust]
    next_frame: NextFrame,
    #[rust]
    pill: Rect,
    #[rust]
    hits: Vec<(Rect, HudHit)>,
}

impl ShellVoiceHud {
    /// Shows `model`, or nothing; the waveform follows `ring` while listening.
    pub fn show(&mut self, cx: &mut Cx, model: Option<HudModel>, ring: Option<Arc<VoiceRing>>, look: HudLook) {
        if model.is_none() {
            self.hits.clear();
            self.pill = Rect::default();
        } else if model.as_ref().is_some_and(|m| m.listening) {
            self.next_frame = cx.new_next_frame();
        }
        self.model = model;
        self.ring = ring;
        self.look = look;
        self.redraw(cx);
    }

    pub fn hit(&self, p: Vec2d) -> Option<HudHit> {
        self.model.as_ref()?;
        self.hits
            .iter()
            .find(|(r, _)| r.contains(p))
            .map(|(_, hit)| *hit)
            .or_else(|| self.pill.contains(p).then_some(HudHit::Pill))
    }

    fn sheet(&mut self, cx: &mut Cx2d, r: Rect) {
        let dark = self.look.dark;
        let tint = if dark { rgb(34, 34, 40) } else { rgb(236, 236, 240) };
        if let (Some(snapshot), Some(mut glass)) =
            (self.backdrop.clone(), self.glass.borrow_mut::<gauss_view::GaussRoundedView>())
        {
            let edge = if dark { 1.0 } else { 0.0 };
            let vars = &mut glass.draw_bg.draw_vars;
            vars.set_dyn_instance(cx, live_id!(tint_color), &[tint.x, tint.y, tint.z, 1.0]);
            vars.set_dyn_instance(cx, live_id!(fallback_color), &[tint.x, tint.y, tint.z, 1.0]);
            vars.set_dyn_instance(cx, live_id!(border_color), &[edge, edge, edge, 1.0]);
            vars.set_dyn_instance(cx, live_id!(border_alpha), &[if dark { 0.14 } else { 0.12 }]);
            vars.set_uniform(cx, live_id!(tint_alpha), &[if dark { 0.78 } else { 0.76 }]);
            glass.draw_surface_with_backdrop(cx, r, Some(snapshot), 1.0);
            return;
        }
        self.d.rounded(cx, rect(r.pos.x, r.pos.y + 5.0, r.size.x, r.size.y), alpha(rgb(0, 0, 0), 0.18), 24.0);
        let rim = if dark { rgb(78, 78, 84) } else { rgb(200, 200, 206) };
        self.d.rounded(cx, rect(r.pos.x - 0.5, r.pos.y - 0.5, r.size.x + 1.0, r.size.y + 1.0), rim, 22.5);
        self.d.rounded(cx, r, tint, 22.0);
    }

    /// A rounded label `ROW` tall from `x`; returns its rect.
    fn chip(&mut self, cx: &mut Cx2d, x: f64, y: f64, text: &str, fill: Vec4f, ink: Vec4f) -> Rect {
        let w = self.d.measure(cx, true, 12.0, text) + 22.0;
        let r = rect(x, y, w, ROW);
        self.d.rounded(cx, r, fill, (ROW * 0.5) as f32);
        self.d.label(cx, r, true, 12.0, ink, HAlign::Center, text);
        r
    }

    /// The end of the words that fits `width`: the newest are the ones to see.
    fn tail(&mut self, cx: &mut Cx2d, text: &str, width: f64) -> String {
        if self.d.measure(cx, false, 15.0, text) <= width {
            return text.to_string();
        }
        let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        // the first start whose tail fits; the tails only get shorter
        let (mut lo, mut hi) = (0, starts.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.d.measure(cx, false, 15.0, &format!("…{}", &text[starts[mid]..])) <= width {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        starts.get(lo).map_or_else(String::new, |&at| format!("…{}", &text[at..]))
    }

    fn draw_model(&mut self, cx: &mut Cx2d, model: &HudModel, pill: Rect) {
        let dark = self.look.dark;
        let fg = if dark { rgb(255, 255, 255) } else { rgb(29, 29, 31) };
        let muted = alpha(fg, 0.55);
        let soft = alpha(fg, 0.10);
        let accent = rgb(10, 132, 255);
        self.sheet(cx, pill);
        let x = pill.pos.x + PAD;
        let right = pill.pos.x + pill.size.x - PAD;
        let top = pill.pos.y + 12.0;

        // the waveform, then the words
        let bands = self.ring.as_ref().filter(|_| model.listening).map(|r| r.bands()).unwrap_or_default();
        for (i, energy) in bands.iter().enumerate() {
            let h = 4.0 + f64::from(energy.max(0.0).sqrt() * 500.0).min(22.0);
            let bar = rect(x + i as f64 * BAR_PITCH, top + (ROW - h) * 0.5, 3.0, h);
            self.d.rounded(cx, bar, if model.listening { accent } else { soft }, 1.5);
        }
        let mut words_x = x + BARS * BAR_PITCH + GAP * 1.5;
        // here too: the bar may be away (fullscreen) while the mic is open
        if model.listening {
            mic_dot(cx, &mut self.d, rect(words_x - 4.0, top, MIC_DOT_SLOT, ROW));
            words_x += MIC_DOT_SLOT;
        }
        let room = (right - words_x).max(0.0);
        let row = |x: f64, w: f64| rect(x, top, w, ROW);
        if let Some((title, detail)) = &model.card {
            self.d.label_elided(cx, row(words_x, room), true, 15.0, fg, HAlign::Left, title);
            let detail_row = rect(x, top + ROW + 4.0, right - x, ROW);
            self.d.label_elided(cx, detail_row, false, 13.0, muted, HAlign::Left, detail);
        } else if model.confirmed.is_empty() && model.tentative.is_empty() {
            self.d.label_elided(cx, row(words_x, room), false, 15.0, muted, HAlign::Left, &model.status);
        } else {
            let all = format!("{}{}", model.confirmed, model.tentative);
            let shown = self.tail(cx, &all, room);
            // how much of what is shown is still unsettled
            let unsettled = model.tentative.len().min(shown.len());
            let mut split = shown.len() - unsettled;
            while !shown.is_char_boundary(split) {
                split -= 1;
            }
            let (settled, open) = shown.split_at(split);
            let w = self.d.measure(cx, false, 15.0, settled);
            self.d.label(cx, row(words_x, w), false, 15.0, fg, HAlign::Left, settled);
            self.d.label(cx, row(words_x + w, room - w), false, 15.0, muted, HAlign::Left, open);
        }

        // where the words go, or the card's buttons
        let y = pill.pos.y + pill.size.y - ROW - 10.0;
        if model.card.is_some() {
            self.d.label(cx, rect(x, y, 200.0, ROW), false, 12.0, muted, HAlign::Left, "or say Confirm / Cancel");
            let w = self.d.measure(cx, true, 12.0, "Confirm (Enter)") + 22.0;
            let confirm = self.chip(cx, right - w, y, "Confirm (Enter)", accent, rgb(255, 255, 255));
            let w = self.d.measure(cx, true, 12.0, "Cancel (Esc)") + 22.0;
            let cancel = self.chip(cx, confirm.pos.x - GAP - w, y, "Cancel (Esc)", soft, fg);
            self.hits.push((confirm, HudHit::Confirm));
            self.hits.push((cancel, HudHit::Cancel));
            return;
        }
        let mode = match model.mode {
            VoiceMode::AiCommand => "AI Command",
            VoiceMode::Dictation => "Dictation",
        };
        let mode_chip = self.chip(cx, x, y, mode, alpha(accent, 0.18), accent);
        self.hits.push((mode_chip, HudHit::Mode));
        if !model.target.is_empty() {
            self.chip(cx, mode_chip.pos.x + mode_chip.size.x + GAP, y, &model.target, soft, fg);
        }
        let mut hint = String::from("Tab mode · Enter send · Esc");
        if let Some(ms) = model.latency_ms {
            hint = format!("{ms} ms · {hint}");
        }
        let hint_w = self.d.measure(cx, false, 11.0, &hint);
        self.d.label(cx, rect(right - hint_w, y, hint_w, ROW), false, 11.0, muted, HAlign::Left, &hint);
    }
}

impl Widget for ShellVoiceHud {
    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        self.backdrop = scope
            .data
            .get_mut::<WmState>()
            .filter(|s| !s.accessibility.reduce_transparency)
            .and_then(|s| s.dock_backdrop.clone());
        cx.begin_turtle(walk, self.layout);
        let screen = cx.turtle().rect();
        self.hits.clear();
        if let Some(model) = self.model.clone() {
            self.pill = pill_rect(screen, self.look.top, self.look.bottom, model.card.is_some());
            self.draw_model(cx, &model, self.pill);
        }
        cx.end_turtle_with_area(&mut self.area);
        DrawStep::done()
    }

    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        if self.next_frame.is_event(event).is_some() && self.model.as_ref().is_some_and(|m| m.listening) {
            self.redraw(cx);
            self.next_frame = cx.new_next_frame();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pill_clears_the_menu_bar_and_the_taskbar() {
        let screen = rect(0.0, 0.0, 1280.0, 800.0);
        for card in [false, true] {
            // macOS: the menu bar above, the dock below; Windows 11: the taskbar
            for (top, bottom) in [(26.0, 80.0), (0.0, 48.0)] {
                let r = pill_rect(screen, top, bottom, card);
                assert!(r.pos.y >= top, "{r:?}");
                assert!(r.pos.y + r.size.y <= 800.0 - bottom, "{r:?}");
                assert_eq!(r.pos.x + r.size.x * 0.5, 640.0);
            }
        }
        // a short screen keeps the menu bar clear first, and a narrow one fits
        let small = pill_rect(rect(0.0, 0.0, 400.0, 150.0), 26.0, 80.0, false);
        assert!(small.pos.y >= 26.0 && small.size.x <= 400.0);
    }
}
