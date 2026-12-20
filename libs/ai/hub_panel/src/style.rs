//! Shared surfaces and controls for the hub. Geometry is in logical pixels.
use makepad_shell_kit::ui::{rect, HAlign, ShellDraw};
use makepad_shell_kit::{alpha, darker, ShellTokens};
use makepad_widgets::*;

pub const CARD_GAP: f64 = 10.0;
pub const INSET: f64 = 14.0;
pub const SWITCH_W: f64 = 36.0;

pub fn muted_text(tok: &ShellTokens) -> Vec4f {
    alpha(tok.popups.text, if tok.is_dark > 0.5 { 0.62 } else { 0.68 })
}

pub fn subtle_text(tok: &ShellTokens) -> Vec4f {
    alpha(tok.popups.text, 0.46)
}

pub fn accent(tok: &ShellTokens) -> Vec4f {
    tok.controls.selected_color
}

fn paper(tok: &ShellTokens) -> Vec4f {
    let light = if tok.is_dark > 0.5 { tok.popups.text } else { tok.popups.background };
    let gain = 1.0 / light.x.max(light.y).max(light.z).max(0.01);
    alpha(light * gain, 1.0)
}

fn shadow(tok: &ShellTokens) -> Vec4f {
    if tok.is_dark > 0.5 { alpha(darker(tok.popups.background, 2.0), 0.50) }
    else { alpha(tok.popups.text, 0.065) }
}

pub fn card_bg(tok: &ShellTokens) -> Vec4f {
    if tok.is_dark > 0.5 { tok.popups.background * 0.935 + tok.popups.text * 0.065 }
    else { paper(tok) }
}

pub fn card_border(tok: &ShellTokens) -> Vec4f {
    alpha(tok.popups.text, if tok.is_dark > 0.5 { 0.10 } else { 0.115 })
}

pub fn well_bg(tok: &ShellTokens) -> Vec4f {
    if tok.is_dark > 0.5 { darker(tok.popups.background, 1.22) }
    else { alpha(tok.popups.text, 0.065) }
}

pub fn card(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect) {
    d.rounded(cx, rect(r.pos.x, r.pos.y + 1.0, r.size.x, r.size.y), shadow(tok), 10.0);
    let border = card_border(tok);
    d.bordered(cx, r, card_bg(tok), border, border, 0.0, 1.0);
}

pub fn divider(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect) {
    d.separator(cx, rect(r.pos.x, r.pos.y, r.size.x, 1.0), tok.popups.text, 0.085);
}

pub fn heading(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, title: &str) {
    d.label_elided(cx, r, true, 13.0, tok.popups.text, HAlign::Left, title);
}

#[derive(Clone, Copy)]
pub enum Button {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

pub fn button(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, label: &str, kind: Button, hot: bool) {
    let fg = tok.popups.text;
    let (fill, ink) = match kind {
        Button::Primary => {
            let c = accent(tok);
            // Pale accent palettes need dark lettering. Deepen the system blue under light ink.
            if c.x * 0.21 + c.y * 0.72 + c.z * 0.07 > 0.60 {
                let dark_ink = if tok.is_dark > 0.5 { tok.popups.background } else { tok.popups.text };
                (darker(c, if hot { 1.08 } else { 1.0 }), dark_ink)
            } else {
                (darker(c, if hot { 1.32 } else { 1.18 }), paper(tok))
            }
        }
        Button::Secondary => (alpha(fg, if hot { 0.16 } else { 0.085 }), fg),
        Button::Ghost => (alpha(accent(tok), if hot { 0.13 } else { 0.0 }), tok.status_text().req),
        Button::Danger => (alpha(tok.status_colors().err, if hot { 0.17 } else { 0.0 }), tok.status_text().err),
    };
    d.rounded(cx, r, fill, r.size.y as f32 * 0.5);
    d.label_elided(cx, r, true, 11.0, ink, HAlign::Center, label);
}

pub fn badge(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, label: &str, color: Vec4f, dot: bool) {
    d.rounded(cx, r, alpha(color, if tok.is_dark > 0.5 { 0.135 } else { 0.10 }), r.size.y as f32 * 0.5);
    let lead = if dot && r.size.x >= 24.0 {
        d.rounded(cx, rect(r.pos.x + 7.0, r.pos.y + (r.size.y - 6.0) * 0.5, 6.0, 6.0), color, 3.0);
        10.0
    } else { 0.0 };
    let text = rect(r.pos.x + lead + 5.0, r.pos.y, r.size.x - lead - 10.0, r.size.y);
    d.label_elided(cx, text, true, 10.5, color, HAlign::Center, label);
}

pub fn segment_surface(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, radius: f32, selected: bool, hot: bool) {
    if selected {
        let fill = if tok.is_dark > 0.5 { card_bg(tok) * 0.87 + tok.popups.text * 0.13 } else { card_bg(tok) };
        d.rounded(cx, rect(r.pos.x, r.pos.y + 1.0, r.size.x, r.size.y), shadow(tok), radius);
        d.rounded(cx, r, fill, radius);
    } else if hot {
        d.rounded(cx, r, alpha(tok.popups.text, 0.075), radius);
    }
}

pub fn segment(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, label: &str, selected: bool, hot: bool) {
    segment_surface(cx, d, tok, r, r.size.y as f32 * 0.5, selected, hot);
    let ink = if selected || hot { tok.popups.text } else { muted_text(tok) };
    d.label_elided(cx, r, true, 11.0, ink, HAlign::Center, label);
}

pub fn switch(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, row: Rect, on: bool, hot: bool) -> Rect {
    let r = rect(row.pos.x + row.size.x - SWITCH_W, row.pos.y + (row.size.y - 21.0) * 0.5, SWITCH_W, 21.0);
    let fill = if on { accent(tok) } else { alpha(tok.popups.text, 0.22) };
    d.rounded(cx, r, fill, 10.5);
    if hot {
        d.rounded(cx, r, alpha(tok.popups.text, 0.10), 10.5);
    }
    let x = r.pos.x + if on { SWITCH_W - 19.0 } else { 2.0 };
    d.rounded(cx, rect(x - 0.5, r.pos.y + 2.0, 18.0, 18.0), shadow(tok), 9.0);
    d.rounded(cx, rect(x, r.pos.y + 2.0, 17.0, 17.0), paper(tok), 8.5);
    r
}

pub fn bar(cx: &mut Cx2d, d: &mut ShellDraw, tok: &ShellTokens, r: Rect, fraction: f64, color: Vec4f) {
    let radius = r.size.y as f32 * 0.5;
    d.rounded(cx, r, alpha(tok.popups.text, 0.105), radius);
    d.rounded(cx, rect(r.pos.x, r.pos.y, r.size.x * fraction.clamp(0.0, 1.0), r.size.y), color, radius);
}
