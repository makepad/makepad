//! Drawing the renderstack virtual keyboard: its shaders, its theme defaults, and the paint of
//! one frame (backdrop, suggestion strip, keys or emoji panel, key preview bubble and flick
//! wheel). Every colour comes from the theme's tokens, so every Makepad theme dresses it.
//!
//! The panel is drawn in window coordinates: `top` is where the panel's (animated) top edge is,
//! and the engine's panel-local `KeyRect`s are moved down by it.

use super::emoji::EMOJI_CATEGORIES;
use super::engine::{PanelMode, ShiftState};
use super::layout::{FlickDir, KeyKind, KeyRect, PanelRect};
use super::VirtualKeyboard;
use crate::makepad_draw::*;
use crate::makepad_platform::ime::InputMode;

script_mod! {
    use mod.prelude.widgets_internal.*

    set_type_default() do #(DrawKeyboardBackdrop::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: theme.color_bg_app
        divider_color: theme.color_bevel
        pixel: fn() {
            // The dock, with a crisp 1 px hairline along its top edge.
            let y = self.pos.y * self.rect_size.y
            let line = 1.0 - step(1.0, y)
            let c = mix(self.color, vec4(self.divider_color.rgb, 1.0), self.divider_color.a * line)
            return Pal.premul(c)
        }
    }

    set_type_default() do #(DrawVirtualKeyboardKey::script_shader(vm)) {
        ..mod.draw.DrawQuad
        color: theme.color_inset
        border_color: theme.color_bevel_outset_1
        radius: 6.0
        border_width: 0.0
        shadow_alpha: 0.0
        pixel: fn() {
            // A floating surface (shadow_alpha > 0) is drawn into a rect grown by the
            // shadow's pad on every side; a plain key fills its rect.
            let size = self.rect_size
            let p = self.pos * size
            let pad = step(0.001, self.shadow_alpha) * 10.0
            let w = max(size.x - pad * 2.0, 1.0)
            let h = max(size.y - pad * 2.0, 1.0)
            let r = clamp(self.radius, 0.0, min(w, h) * 0.5)
            let sdf = Sdf2d.viewport(p)
            let shadow = GaussShadow.rounded_box_shadow(
                vec2(pad, pad + 3.0)
                vec2(pad + w, pad + h + 3.0)
                p
                5.0
                r
            )
            sdf.clear(vec4(0.0, 0.0, 0.0, clamp(shadow, 0.0, 1.0) * self.shadow_alpha))
            let bw = self.border_width
            if bw > 0.001 {
                sdf.box_all(pad, pad, w, h, r * 0.5, r * 0.5, r * 0.5, r * 0.5)
                sdf.fill(self.border_color)
            }
            let ri = max(r - bw, 0.0) * 0.5
            sdf.box_all(pad + bw, pad + bw, w - bw * 2.0, h - bw * 2.0, ri, ri, ri, ri)
            sdf.fill(self.color)
            return sdf.result
        }
    }

    mod.widgets.VirtualKeyboardBase = #(VirtualKeyboard::script_component(vm))
    mod.widgets.VirtualKeyboard = set_type_default() do mod.widgets.VirtualKeyboardBase{
        draw_backdrop +: {
            color: theme.color_bg_app
            divider_color: theme.color_bevel
        }
        draw_key +: {
            border_color: theme.color_bevel_outset_1
        }
        draw_key_label +: {
            color: theme.color_label_inner
            text_style: theme.font_regular{font_size: 19}
        }
        draw_key_bold +: {
            color: theme.color_label_inner
            text_style: theme.font_bold{font_size: 15}
        }
        draw_key_hint +: {
            color: theme.color_label_inner_disabled
            text_style: theme.font_regular{font_size: 9}
        }
        color_surface: theme.color_fg_app
        color_key: theme.color_inset
        color_key_lit: theme.color_bg_highlight
        color_modifier: theme.color_outset
        color_primary: theme.color_primary
        color_on_primary: theme.color_on_primary
        color_teal: mix(theme.color_outset, #x2bb3a3ff, 0.35)
        color_teal_border: #x2bb3a3cc
        color_border: theme.color_bevel_outset_1
        color_label: theme.color_label_inner
        color_hint: theme.color_label_inner_disabled
    }
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawKeyboardBackdrop {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub divider_color: Vec4f,
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawVirtualKeyboardKey {
    #[deref]
    pub draw_super: DrawQuad,
    #[live]
    pub color: Vec4f,
    #[live]
    pub border_color: Vec4f,
    #[live]
    pub radius: f32,
    #[live]
    pub border_width: f32,
    #[live]
    pub shadow_alpha: f32,
}

/// The pad a floating surface's quad grows by for its drop shadow (the shader's `pad`).
const SHADOW_PAD: f64 = 10.0;
/// The key preview bubble's width; it stays inside `[2, viewport.x - 50]`.
const BUBBLE_W: f64 = 48.0;
/// The flick wheel's side; it stays inside `[4, viewport.x - 130]`.
const WHEEL: f64 = 126.0;
const WHEEL_CELL: f64 = 40.0;
const KEY_RADIUS: f64 = 6.0;

/// Which of the three text shaders a label uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Font {
    Regular,
    Bold,
    Hint,
}

fn with_alpha(c: Vec4f, alpha: f32) -> Vec4f {
    Vec4f { x: c.x, y: c.y, z: c.z, w: c.w * alpha }
}

fn abs_rect(k: &KeyRect, top: f64) -> Rect {
    Rect { pos: dvec2(k.x, top + k.y), size: dvec2(k.w, k.h) }
}

fn panel_rect(p: &PanelRect, top: f64) -> Rect {
    Rect { pos: dvec2(p.x, top + p.y), size: dvec2(p.w, p.h) }
}

/// Whether a key shows as pressed: a finger is on it, or a flick or long press started on it.
fn is_lit(keyboard: &VirtualKeyboard, k: &KeyRect) -> bool {
    keyboard.engine.press_views().any(|p| {
        p.at.is_some_and(|at| at.same_key(k)) || (p.origin.same_key(k) && (p.flicked || p.tracking))
    })
}

impl VirtualKeyboard {
    fn text_shader(&mut self, font: Font) -> &mut DrawText {
        match font {
            Font::Regular => &mut self.draw_key_label,
            Font::Bold => &mut self.draw_key_bold,
            Font::Hint => &mut self.draw_key_hint,
        }
    }

    fn measure(&mut self, cx: &mut Cx2d, font: Font, size: f32, text: &str) -> Vec2d {
        let draw = self.text_shader(font);
        draw.text_style.font_size = size;
        let laid = draw.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
        dvec2(laid.size_in_lpxs.width as f64, laid.size_in_lpxs.height as f64)
    }

    /// Draws `text` centred on `center`.
    fn label(&mut self, cx: &mut Cx2d, font: Font, size: f32, color: Vec4f, center: Vec2d, text: &str) {
        if text.is_empty() {
            return;
        }
        let measured = self.measure(cx, font, size, text);
        let draw = self.text_shader(font);
        draw.color = color;
        draw.draw_abs(cx, center - measured * 0.5, text);
    }

    fn key_face(&mut self, cx: &mut Cx2d, rect: Rect, color: Vec4f, border: Option<Vec4f>, radius: f64) {
        self.draw_key.color = color;
        self.draw_key.border_width = if border.is_some() { 1.0 } else { 0.0 };
        if let Some(border) = border {
            self.draw_key.border_color = border;
        }
        self.draw_key.radius = radius as f32;
        self.draw_key.shadow_alpha = 0.0;
        self.draw_key.draw_abs(cx, rect);
    }

    /// A floating surface (preview bubble, flick wheel): opaque, bordered, with a soft drop
    /// shadow, drawn in a call of its own so it paints over the keys and their labels.
    fn floating_surface(&mut self, cx: &mut Cx2d, rect: Rect, radius: f64) {
        self.draw_key.new_draw_call(cx);
        self.draw_key.color = self.color_surface;
        self.draw_key.border_color = self.color_border;
        self.draw_key.border_width = 1.0;
        self.draw_key.radius = radius as f32;
        self.draw_key.shadow_alpha = 0.35;
        let grown = Rect {
            pos: rect.pos - dvec2(SHADOW_PAD, SHADOW_PAD),
            size: rect.size + dvec2(SHADOW_PAD * 2.0, SHADOW_PAD * 2.0),
        };
        self.draw_key.draw_abs(cx, grown);
        self.draw_key.shadow_alpha = 0.0;
        self.draw_key_label.new_draw_call(cx);
        self.draw_key_bold.new_draw_call(cx);
    }

    /// Paints one frame of the keyboard, its panel's top edge at `top`.
    pub(super) fn paint(&mut self, cx: &mut Cx2d, top: f64, viewport: Vec2d) {
        let metrics = *self.engine.metrics();
        self.draw_backdrop.draw_abs(
            cx,
            Rect { pos: dvec2(0.0, top), size: dvec2(viewport.x, metrics.total_height.max(viewport.y - top)) },
        );
        self.chips.clear();
        match self.engine.panel() {
            PanelMode::Keys => {
                if metrics.suggestion_height > 0.0 {
                    self.paint_suggestions(cx, top);
                }
                self.paint_keys(cx, top);
            }
            PanelMode::Emoji { category, scroll_y } => self.paint_emoji(cx, top, category, scroll_y as f64),
        }
        self.paint_presses(cx, top, viewport);
    }

    fn paint_suggestions(&mut self, cx: &mut Cx2d, top: f64) {
        let metrics = *self.engine.metrics();
        let Some(offer) = self.engine.inline_offer() else { return };
        let mut words: Vec<(String, String, bool)> = Vec::new();
        match offer.kind {
            Some(super::predict::InlineKind::Ghost) => words.push((format!("{} \u{21e5}", offer.first), offer.first.clone(), true)),
            Some(super::predict::InlineKind::Fix) => words.push((offer.first.clone(), offer.first.clone(), true)),
            None => {}
        }
        for other in offer.others.iter().take(2) {
            words.push((other.clone(), other.clone(), false));
        }
        let h = (metrics.suggestion_height - 6.0).max(12.0);
        let y = top + metrics.strip_top() + 3.0;
        let mut x = metrics.origin_x + metrics.pad_x;
        let right = metrics.origin_x + metrics.keyboard_width - metrics.pad_x;
        let size = 14.0;
        for (shown, word, primary) in words {
            let font = if primary { Font::Bold } else { Font::Regular };
            let w = self.measure(cx, font, size, &shown).x + 22.0;
            if x + w > right {
                break;
            }
            let rect = Rect { pos: dvec2(x, y), size: dvec2(w, h) };
            let (face, border) = if primary { (self.color_key_lit, self.color_primary) } else { (self.color_modifier, self.color_border) };
            self.key_face(cx, rect, face, Some(border), h * 0.5);
            let color = if primary { self.color_primary } else { self.color_label };
            self.label(cx, font, size, color, rect.center(), &shown);
            self.chips.push((rect, word));
            x += w + 6.0;
        }
    }

    fn paint_keys(&mut self, cx: &mut Cx2d, top: f64) {
        let keys: Vec<KeyRect> = self.engine.keys().to_vec();
        let alpha = self.engine.label_alpha();
        let shift = self.engine.shift();
        let numeric_pad = matches!(
            self.engine.config().soft_keyboard.input_mode,
            InputMode::Numeric | InputMode::Tel | InputMode::Decimal
        );
        let label = with_alpha(self.color_label, alpha);
        let hint = with_alpha(self.color_hint, alpha);
        for k in &keys {
            let rect = abs_rect(k, top);
            let lit = is_lit(self, k);
            let center = rect.center();
            match k.kind {
                KeyKind::Char { value, alt } => {
                    let face = if lit { self.color_key_lit } else { self.color_key };
                    self.key_face(cx, rect, face, None, KEY_RADIUS);
                    let text = if shift == ShiftState::Off { value.to_string() } else { value.to_uppercase() };
                    let size = if numeric_pad { 22.0 } else if text.chars().count() > 1 { 15.0 } else { 20.0 };
                    self.label(cx, Font::Regular, size, label, center, &text);
                    if let Some(alt) = alt {
                        let at = dvec2(rect.pos.x + rect.size.x - 7.0, rect.pos.y + 8.0);
                        self.label(cx, Font::Hint, 9.0, hint, at, alt);
                    }
                }
                KeyKind::Space => {
                    let face = if lit { self.color_key_lit } else { self.color_key };
                    self.key_face(cx, rect, face, None, KEY_RADIUS);
                    self.label(cx, Font::Regular, 13.0, hint, center, "space");
                }
                KeyKind::Shift => {
                    let on = shift != ShiftState::Off;
                    let face = if lit || on { self.color_key_lit } else { self.color_modifier };
                    self.key_face(cx, rect, face, None, KEY_RADIUS);
                    let (glyph, font) = match shift {
                        ShiftState::Caps => ("\u{21ea}", Font::Bold),
                        ShiftState::Once => ("\u{21e7}", Font::Bold),
                        ShiftState::Off => ("\u{21e7}", Font::Regular),
                    };
                    self.label(cx, font, 18.0, label, center, glyph);
                }
                KeyKind::Backspace => {
                    let face = if lit { self.color_key_lit } else { self.color_modifier };
                    self.key_face(cx, rect, face, None, KEY_RADIUS);
                    self.label(cx, Font::Regular, 18.0, label, center, "\u{232b}");
                }
                KeyKind::Layer { label: text, .. } => {
                    let face = if lit { self.color_key_lit } else { self.color_modifier };
                    self.key_face(cx, rect, face, None, KEY_RADIUS);
                    self.label(cx, Font::Regular, 15.0, label, center, text);
                }
                KeyKind::Flick { label: text, hint: flick_hint, teal, .. } => {
                    if teal {
                        let face = if lit { self.color_key_lit } else { self.color_teal };
                        let border = self.color_teal_border;
                        self.key_face(cx, rect, face, Some(border), KEY_RADIUS);
                        self.label(cx, Font::Bold, 19.0, label, center - dvec2(0.0, 3.0), text);
                    } else {
                        let face = if lit { self.color_key_lit } else { self.color_modifier };
                        self.key_face(cx, rect, face, None, KEY_RADIUS);
                        self.label(cx, Font::Regular, 15.0, label, center - dvec2(0.0, 3.0), text);
                    }
                    let at = dvec2(center.x, rect.pos.y + rect.size.y - 8.0);
                    self.label(cx, Font::Hint, 9.0, hint, at, flick_hint);
                }
                KeyKind::Return => {
                    let text = self.engine.return_key_label();
                    if self.engine.returns_newline() {
                        let face = if lit { self.color_key_lit } else { self.color_modifier };
                        self.key_face(cx, rect, face, None, KEY_RADIUS);
                        let color = with_alpha(self.color_primary, alpha);
                        self.label(cx, Font::Bold, 18.0, color, center, text);
                    } else {
                        let face = if lit { self.color_key_lit } else { self.color_primary };
                        self.key_face(cx, rect, face, None, KEY_RADIUS);
                        let color = with_alpha(self.color_on_primary, alpha);
                        self.label(cx, Font::Bold, 15.0, color, center, text);
                    }
                }
            }
        }
    }

    fn paint_emoji(&mut self, cx: &mut Cx2d, top: f64, category: usize, scroll_y: f64) {
        let layout = self.engine.emoji_layout();
        let label = self.color_label;
        for (i, tab) in layout.tabs.iter().enumerate() {
            let rect = panel_rect(tab, top);
            let face = if i == category { self.color_key_lit } else { self.color_modifier };
            self.key_face(cx, rect, face, None, KEY_RADIUS);
            let icon = EMOJI_CATEGORIES.get(i).map_or("", |c| c.icon);
            self.label(cx, Font::Regular, 17.0, label, rect.center(), icon);
        }
        let grid = panel_rect(&layout.grid, top);
        let emojis = EMOJI_CATEGORIES.get(category).map_or(&[][..], |c| c.emojis);
        // The grid scrolls under a clip of its own, so a half row never paints over the tabs.
        cx.begin_turtle(Walk::abs_rect(grid), Layout::default());
        for (i, emoji) in emojis.iter().enumerate() {
            let cell = panel_rect(&layout.cell_rect(i, scroll_y), top);
            if cell.pos.y + cell.size.y <= grid.pos.y || cell.pos.y >= grid.pos.y + grid.size.y {
                continue;
            }
            let size = (cell.size.y * 0.55).clamp(18.0, 30.0) as f32;
            self.label(cx, Font::Regular, size, label, cell.center(), emoji);
        }
        cx.end_turtle();
        let abc = panel_rect(&layout.abc, top);
        self.key_face(cx, abc, self.color_modifier, None, KEY_RADIUS);
        self.label(cx, Font::Bold, 15.0, label, abc.center(), "ABC");
        let back = panel_rect(&layout.backspace, top);
        self.key_face(cx, back, self.color_modifier, None, KEY_RADIUS);
        self.label(cx, Font::Regular, 18.0, label, back.center(), "\u{232b}");
    }

    /// The key preview bubble over a pressed letter and the 5-way wheel over a pressed flick key.
    fn paint_presses(&mut self, cx: &mut Cx2d, top: f64, viewport: Vec2d) {
        let views: Vec<_> = self.engine.press_views().filter(|p| !p.tracking).collect();
        let shift = self.engine.shift();
        for p in views {
            if let KeyKind::Flick { .. } = p.origin.kind {
                self.paint_wheel(cx, top, viewport, &p.origin, p.dir);
                continue;
            }
            let Some(at) = p.at else { continue };
            let KeyKind::Char { value, alt } = at.kind else { continue };
            let text = match alt {
                Some(alt) if p.alt || p.flicked => alt.to_string(),
                _ if shift == ShiftState::Off => value.to_string(),
                _ => value.to_uppercase(),
            };
            let key = abs_rect(&at, top);
            let h = key.size.y + 18.0;
            let x = (key.center().x - BUBBLE_W * 0.5).clamp(2.0, (viewport.x - 50.0).max(2.0));
            let rect = Rect { pos: dvec2(x, key.pos.y - h - 4.0), size: dvec2(BUBBLE_W, h) };
            self.floating_surface(cx, rect, 10.0);
            self.label(cx, Font::Bold, 26.0, self.color_label, rect.center(), &text);
        }
    }

    fn paint_wheel(&mut self, cx: &mut Cx2d, top: f64, viewport: Vec2d, key: &KeyRect, dir: FlickDir) {
        let center = abs_rect(key, top).center();
        let x = (center.x - WHEEL * 0.5).clamp(4.0, (viewport.x - 130.0).max(4.0));
        let y = center.y - WHEEL * 0.5;
        let rect = Rect { pos: dvec2(x, y), size: dvec2(WHEEL, WHEEL) };
        self.floating_surface(cx, rect, WHEEL * 0.5);
        let cells = [
            (FlickDir::Center, dvec2(0.5, 0.5)),
            (FlickDir::Left, dvec2(1.0 / 6.0, 0.5)),
            (FlickDir::Up, dvec2(0.5, 1.0 / 6.0)),
            (FlickDir::Right, dvec2(5.0 / 6.0, 0.5)),
            (FlickDir::Down, dvec2(0.5, 5.0 / 6.0)),
        ];
        // The lit cell's disc first, in this surface's call, so every label paints over it.
        let lit = cells.iter().find(|(d, _)| *d == dir).map(|(_, at)| rect.pos + *at * WHEEL);
        if let Some(at) = lit {
            if key.kind.flick_slot(dir).is_some() {
                self.draw_key.new_draw_call(cx);
                let half = WHEEL_CELL * 0.5;
                let disc = Rect { pos: at - dvec2(half, half), size: dvec2(WHEEL_CELL, WHEEL_CELL) };
                self.key_face(cx, disc, self.color_primary, None, half);
                self.draw_key_label.new_draw_call(cx);
                self.draw_key_bold.new_draw_call(cx);
            }
        }
        for (d, at) in cells {
            let Some(action) = key.kind.flick_slot(d) else { continue };
            let at = rect.pos + at * WHEEL;
            let size = if d == FlickDir::Center { 18.0 } else { 12.0 };
            if d == dir {
                self.label(cx, Font::Bold, size, self.color_on_primary, at, action.label());
            } else {
                self.label(cx, Font::Regular, size, self.color_label, at, action.label());
            }
        }
    }
}
