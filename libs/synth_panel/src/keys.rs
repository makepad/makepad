//! `SynthKeys{node: "mono"}`: a keyboard that plays the instrument as it is
//! now (its held values too), to hear a change without the whole score.
//! A press plays the note until it is let go; dragging across plays each
//! key it reaches. What it plays goes where the desk sends previews (the
//! cue or, when asked, the main output), never into the score.

use crate::host as synth;
use makepad_value_pickers::panel::control::DrawPanelShape;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*

    mod.widgets.SynthKeysBase = #(SynthKeys::register_widget(vm))
    /** A keyboard playing an instrument as it is now. */
    mod.widgets.SynthKeys = set_type_default() do mod.widgets.SynthKeysBase{
        width: Fill height: 64 octave: 3 octaves: 2
        draw_bg +: {color: #x00000000}
        draw_text +: {text_style: theme.font_regular{font_size: 7}}
    }
}

fn color(value: u32, alpha: f32) -> Vec4f {
    let mut c = Vec4f::from_u32(value);
    c.w *= alpha;
    c
}

/// Which of the twelve are black, and where a black key sits between its
/// white neighbours (in white-key widths from the octave's left edge).
const BLACK: [Option<f64>; 12] = [None, Some(0.65), None, Some(1.75), None, None, Some(3.6), None, Some(4.7), None, Some(5.75), None];

#[derive(Script, ScriptHook, Widget)]
pub struct SynthKeys {
    #[uid]
    uid: WidgetUid,
    #[walk]
    walk: Walk,
    #[redraw]
    #[live]
    draw_bg: DrawColor,
    #[live]
    draw_key: DrawPanelShape,
    #[live]
    draw_text: DrawText,
    #[live]
    node: String,
    /// The lowest octave (C3 is MIDI 48).
    #[live]
    octave: f64,
    #[live]
    octaves: f64,
    /// Keys in paint order. Hit-testing runs backwards, black keys first.
    #[rust]
    keys: Vec<(f32, Rect)>,
    #[rust]
    down: Option<f32>,
    #[rust]
    hover: Option<f32>,
}

impl SynthKeys {
    fn note_at(&self, abs: DVec2) -> Option<f32> {
        self.keys.iter().rev().find(|(_, r)| r.contains(abs)).map(|(n, _)| *n)
    }

    fn press(&mut self, cx: &mut Cx, note: Option<f32>) {
        if note == self.down {
            return;
        }
        if let Some(old) = self.down.take() {
            synth::key(&self.node, old, false);
        }
        if let Some(note) = note {
            synth::key(&self.node, note, true);
            self.down = Some(note);
        }
        self.redraw(cx);
    }
}

impl Widget for SynthKeys {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, _scope: &mut Scope) {
        match event.hits(cx, self.draw_bg.area()) {
            Hit::FingerHoverIn(fe) | Hit::FingerHoverOver(fe) => {
                cx.set_cursor(MouseCursor::Hand);
                let note = self.note_at(fe.abs);
                if self.hover != note {
                    self.hover = note;
                    self.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.hover = None;
                self.redraw(cx);
            }
            Hit::FingerDown(fe) if fe.is_primary_hit() => {
                self.hover = None;
                synth::select(&self.node);
                let note = self.note_at(fe.abs);
                self.press(cx, note);
            }
            Hit::FingerMove(fe) if self.down.is_some() => {
                let note = self.note_at(fe.abs).or(self.down);
                self.press(cx, note);
            }
            Hit::FingerUp(_) => self.press(cx, None),
            _ => {}
        }
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, _scope: &mut Scope, walk: Walk) -> DrawStep {
        let p = makepad_look::palette::get(cx);
        let rect = cx.walk_turtle(walk);
        self.draw_bg.color = color(p.glass, 1.0);
        self.draw_bg.draw_abs(cx, rect);
        let octaves = self.octaves.round().clamp(1.0, 6.0) as usize;
        let base = 12.0 * (self.octave.round().clamp(0.0, 8.0) as f32 + 1.0);
        let whites = octaves * 7 + 1;
        let w = rect.size.x / whites as f64;
        self.keys.clear();
        // A key's seam is visual only, so a glissando has no dead spots.
        for black in [false, true] {
            let mut k = 0;
            for step in 0..=octaves * 12 {
                let at = BLACK[step % 12];
                if at.is_some() != black { continue; }
                let note = base + step as f32;
                let (x, width, h) = if let Some(at) = at {
                    ((step / 12) as f64 * 7.0 + at, w * 0.6, rect.size.y * 0.6)
                } else {
                    k += 1;
                    ((k - 1) as f64, w, rect.size.y)
                };
                let pos = rect.pos + dvec2(x * w, 0.0);
                self.keys.push((note, Rect { pos, size: dvec2(width, h) }));
                let down = self.down == Some(note);
                let hover = self.hover == Some(note);
                let face = match (black, down, hover) {
                    (_, true, _) => p.glass_accent,
                    (true, _, true) => p.glass_ink_dim,
                    (true, _, _) => p.glass_dead,
                    (false, _, true) => p.glass_accent_tint,
                    _ => p.glass_ink,
                };
                let width = if black { width } else { (width - 1.0).max(0.0) };
                let body = Rect { pos, size: dvec2(width, h) };
                let lip = if down { 1.0 } else { 3.0 };
                self.draw_key.fill_round(cx, body, color(if black { p.glass_deep } else { p.glass_ink_muted }, 1.0), 2.5);
                self.draw_key.fill_round(cx, Rect { pos, size: dvec2(width, (h - lip).max(0.0)) }, color(face, 1.0), 2.0);
                if !black && (step % 12 == 0 || down || hover) && h >= 40.0 {
                    let label = makepad_score_live::theory::note_name(note).to_uppercase();
                    let tw = makepad_widgets::badge::advance(&self.draw_text, cx, &label);
                    if tw + 2.0 <= width {
                        self.draw_text.color = color(p.glass, 0.9);
                        self.draw_text.draw_abs(cx, pos + dvec2((width - tw) * 0.5, h - lip - 12.0), &label);
                    }
                }
            }
        }
        DrawStep::done()
    }
}
