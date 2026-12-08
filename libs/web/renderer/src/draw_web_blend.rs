//! A blended group's contribution to its owner's next segment (Compositing and Blending §10).
//! That segment already holds the owner's picture; `backdrop` is a copy of the part of it under
//! the group. Premultiplied source-over supplies the backdrop term of the composite, including
//! when either texture is translucent.

use crate::{draw_web_box::{clip_vectors, RoundedClip}, wt::BlendMode};
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*

    mod.draw.DrawWebBlend = set_type_default() do #(DrawWebBlend::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        backdrop: texture_2d(float)
        rrect: mod.draw.DrawWebBox.rrect

        lum: fn(c: vec3) -> float { return dot(c, vec3(0.3, 0.59, 0.11)) }
        sat: fn(c: vec3) -> float { return max(max(c.x, c.y), c.z) - min(min(c.x, c.y), c.z) }
        set_sat: fn(c: vec3, s: float) -> vec3 {
            let n = min(min(c.x, c.y), c.z)
            let range = self.sat(c)
            if range <= 0.0 { return vec3(0.0) }
            return (c - vec3(n)) * s / range
        }
        clip_color: fn(c: vec3) -> vec3 {
            let l = self.lum(c)
            let n = min(min(c.x, c.y), c.z)
            let x = max(max(c.x, c.y), c.z)
            var v = c
            if n < 0.0 { v = vec3(l) + (v - vec3(l)) * l / (l - n) }
            if x > 1.0 { v = vec3(l) + (v - vec3(l)) * (1.0 - l) / (x - l) }
            return v
        }
        set_lum: fn(c: vec3, l: float) -> vec3 {
            return self.clip_color(c + vec3(l - self.lum(c)))
        }
        hard_light: fn(b: float, s: float) -> float {
            if s <= 0.5 { return b * (2.0 * s) }
            let t = 2.0 * s - 1.0
            return b + t - b * t
        }
        soft_light: fn(b: float, s: float) -> float {
            if s <= 0.5 { return b - (1.0 - 2.0 * s) * b * (1.0 - b) }
            let d = if b <= 0.25 { ((16.0 * b - 12.0) * b + 4.0) * b } else { sqrt(b) }
            return b + (2.0 * s - 1.0) * (d - b)
        }
        dodge: fn(b: float, s: float) -> float {
            if b == 0.0 { return 0.0 }
            if s >= 1.0 { return 1.0 }
            return min(b / (1.0 - s), 1.0)
        }
        burn: fn(b: float, s: float) -> float {
            if b >= 1.0 { return 1.0 }
            if s <= 0.0 { return 0.0 }
            return 1.0 - min((1.0 - b) / s, 1.0)
        }
        blend: fn(b: vec3, s: vec3) -> vec3 {
            if self.mode == #(BlendMode::Multiply as u8 as f32) { return b * s }
            if self.mode == #(BlendMode::Screen as u8 as f32) { return b + s - b * s }
            if self.mode == #(BlendMode::Overlay as u8 as f32) {
                return vec3(self.hard_light(s.x, b.x), self.hard_light(s.y, b.y), self.hard_light(s.z, b.z))
            }
            if self.mode == #(BlendMode::Darken as u8 as f32) { return min(b, s) }
            if self.mode == #(BlendMode::Lighten as u8 as f32) { return max(b, s) }
            if self.mode == #(BlendMode::ColorDodge as u8 as f32) {
                return vec3(self.dodge(b.x, s.x), self.dodge(b.y, s.y), self.dodge(b.z, s.z))
            }
            if self.mode == #(BlendMode::ColorBurn as u8 as f32) {
                return vec3(self.burn(b.x, s.x), self.burn(b.y, s.y), self.burn(b.z, s.z))
            }
            if self.mode == #(BlendMode::HardLight as u8 as f32) {
                return vec3(self.hard_light(b.x, s.x), self.hard_light(b.y, s.y), self.hard_light(b.z, s.z))
            }
            if self.mode == #(BlendMode::SoftLight as u8 as f32) {
                return vec3(self.soft_light(b.x, s.x), self.soft_light(b.y, s.y), self.soft_light(b.z, s.z))
            }
            if self.mode == #(BlendMode::Difference as u8 as f32) { return abs(b - s) }
            if self.mode == #(BlendMode::Exclusion as u8 as f32) { return b + s - 2.0 * b * s }
            if self.mode == #(BlendMode::Hue as u8 as f32) { return self.set_lum(self.set_sat(s, self.sat(b)), self.lum(b)) }
            if self.mode == #(BlendMode::Saturation as u8 as f32) { return self.set_lum(self.set_sat(b, self.sat(s)), self.lum(b)) }
            if self.mode == #(BlendMode::Color as u8 as f32) { return self.set_lum(s, self.lum(b)) }
            if self.mode == #(BlendMode::Luminosity as u8 as f32) { return self.set_lum(b, self.lum(s)) }
            return s
        }
        pixel: fn() {
            let src = self.image.sample_lod(self.pos, 0.0)
            if src.w <= 0.0 { return vec4(0.0) }
            let world = self.pos * self.rect_size + self.rect_pos
            let dpi = max(self.draw_pass.dpi_factor, 0.0001)
            var cover = self.opacity
            if self.clip_rect.z > 0.0 {
                let half = self.clip_rect.zw * 0.5
                let d = self.rrect(world - self.clip_rect.xy - half, half, self.clip_radii)
                cover = cover * clamp(0.5 - d * dpi, 0.0, 1.0)
            }
            let below = self.backdrop.sample_lod((world - self.backdrop_pos) * dpi / self.backdrop.size(), 0.0)
            if below.w <= 0.0 { return src * cover }
            let cs = src.xyz / src.w
            let mixed = clamp(self.blend(below.xyz / below.w, cs), vec3(0.0), vec3(1.0))
            return vec4(mix(cs, mixed, below.w) * src.w, src.w) * cover
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebBlend {
    #[deref] pub draw_super: DrawQuad,
    #[live] pub mode: f32,
    #[live(1.0)] pub opacity: f32,
    #[live] pub clip_rect: Vec4f,
    #[live] pub clip_radii: Vec4f,
    /// Where the backdrop copy's first texel is, in the pass drawn into.
    #[live] pub backdrop_pos: Vec2f,
}

impl DrawWebBlend {
    /// Draws the group `src` over `rect`, blended with `below`: a copy of what is under it, a
    /// texel per device pixel, whose first texel is at the given position of the pass.
    pub(crate) fn draw_group(&mut self, cx: &mut Cx2d, src: &Texture, (below, at): (&Texture, Vec2d), rect: Rect,
        mode: BlendMode, opacity: f32, clip: Option<RoundedClip>) {
        self.backdrop_pos = vec2(at.x as f32, at.y as f32);
        self.mode = mode as u8 as f32;
        self.opacity = opacity;
        (self.clip_rect, self.clip_radii) = clip_vectors(clip);
        self.draw_vars.set_texture(0, src);
        self.draw_vars.set_texture(1, below);
        self.new_draw_call(cx);
        self.draw_abs(cx, rect);
    }
}
