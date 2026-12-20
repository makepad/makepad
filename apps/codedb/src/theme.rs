//! Every colour codedb paints itself, derived from the installed system theme.

use makepad_widgets::theme_tokens::{self, ink_for, mix_rgb};
use makepad_widgets::*;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Palette {
    pub bg: Vec4f,
    pub panel: Vec4f,
    pub border: Vec4f,
    pub text: Vec4f,
    pub dim: Vec4f,
    pub accent: Vec4f,
    pub select: Vec4f,
    pub hover: Vec4f,
    pub ok: Vec4f,
    pub error: Vec4f,
    pub warning: Vec4f,
    pub info: Vec4f,
    pub tertiary: Vec4f,
}

/// `color` (0xrrggbbaa) composited over an opaque `ground`.
fn opaque(color: u32, ground: u32) -> u32 {
    mix_rgb(ground, color | 0xff, (color & 0xff) as f64 / 255.0)
}

impl Palette {
    pub fn for_vm(vm: &mut ScriptVm) -> Self {
        let mut role = |name: &str, fallback: u32| theme_tokens::color(vm, name).map_or(fallback, |c| c.to_u32());
        let bg = opaque(role("color_bg_app", 0xffffffff), 0xffffffff);
        let c = Vec4f::from_u32(bg);
        let dark = 0.2126 * c.x + 0.7152 * c.y + 0.0722 * c.z < 0.5;
        let base = if dark { 0xffffffff } else { 0x000000ff };
        let text = opaque(role("color_text", base), bg);
        let ink = |color: u32, need: f64| Vec4f::from_u32(ink_for(bg, opaque(color, bg), need));
        let tint = |color: u32, amount: f64| Vec4f::from_u32(mix_rgb(bg, opaque(color, bg), amount));
        let focus = opaque(role("color_focus", 0x3478f6ff), bg);
        Self {
            bg: c,
            panel: tint(base, if dark { 0.055 } else { 0.028 }),
            border: tint(base, 0.16),
            text: ink(text, 7.0),
            dim: ink(mix_rgb(bg, text, 0.66), 4.0),
            accent: ink(focus, 4.5),
            select: tint(focus, if dark { 0.34 } else { 0.18 }),
            hover: tint(base, if dark { 0.09 } else { 0.055 }),
            ok: ink(role("color_success", 0x2e9d57ff), 3.5),
            error: ink(role("color_error", 0xd64541ff), 3.5),
            warning: ink(role("color_warning", 0xc98a12ff), 3.5),
            info: ink(role("color_info", 0x2f86c9ff), 4.0),
            tertiary: ink(role("color_tertiary", 0x8a63d2ff), 4.0),
        }
    }
}
