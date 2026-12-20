//! Zero-copy NV12 / biplanar GPU / external video shader for `<video>` elements.
//!
//! Composes `DrawWebBox`'s CSS 2D affine placement, viewport clipping, and antialiased
//! rounded-rectangle clip, `DrawWebTexture`'s CSS `filter` color matrix, and
//! `mod.draw.VideoColor.display_rgb` (ITU-T H.273 matrix/range/primaries + HDR tone mapping)
//! in a single GPU fragment pass with zero CPU pixel conversion.

use crate::affine::{Affine, ColorMatrix};
use crate::draw_web_box::RoundedClip;
use crate::draw_web_calls::place_quad;
use crate::wt;
use makepad_widgets::makepad_platform::video_file::VideoColor;
use makepad_widgets::*;

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.draw

    mod.draw.DrawWebNv12 = set_type_default() do #(DrawWebNv12::script_shader(vm)){
        ..mod.draw.DrawQuad
        nv12: texture_2d(float)
        nv12_uv: texture_2d(float)
        ext_video: texture_video()
        world_px: varying(vec2f)
        plane_x: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        plane_y: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        plane_w: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        plane_on: uniform(float(0.0))
        plane_px: varying(vec3f)
        plane_point: mod.draw.DrawWebBox.plane_point
        place_world: mod.draw.DrawWebBox.place_world

        place_quad: mod.draw.DrawWebBox.place_quad
        outside_clip: mod.draw.DrawWebBox.outside_clip
        rrect: mod.draw.DrawWebBox.rrect
        edge_cover: mod.draw.DrawWebBox.edge_cover
        cover: mod.draw.DrawWebBox.cover
        tile_cover: mod.draw.DrawWebBox.tile_cover
        rounded_cover: mod.draw.DrawWebBox.rounded_cover
        filter_color: mod.draw.DrawWebTexture.filter_color

        vertex: fn() {
            self.vertex_pos = self.place_quad(self.xf_txty_op.xy)
        }

        nv12_taps: fn(p: vec2) -> vec4 {
            let rows = self.nv12_size.y
            let w = self.nv12_size.x
            let h = floor(rows / 1.5 + 0.5)
            let px = clamp(p.x, 0.0, w - 1.0)
            let py = clamp(p.y, 0.0, h - 1.0)
            let cu = floor(px * 0.5) * 2.0
            let cv = h + floor(py * 0.5)
            return vec4((px + 0.5) / w, (py + 0.5) / rows, (cu + 0.5) / w, (cv + 0.5) / rows)
        }

        planar_bytes: fn(p: vec2) -> vec3 {
            let w = self.nv12_size.x
            let h = self.nv12_size.y
            let px = clamp(p.x, 0.0, w - 1.0)
            let py = clamp(p.y, 0.0, h - 1.0)
            let sub = mix(0.5, 1.0, self.chroma_full)
            let cw = floor(w * sub + 0.5)
            let ch = floor(h * sub + 0.5)
            let yb = floor(self.nv12.sample(vec2((px + 0.5) / w, (py + 0.5) / h)).x * 255.0 + 0.5)
            let c = self.nv12_uv.sample(vec2((floor(px * sub) + 0.5) / cw, (floor(py * sub) + 0.5) / ch))
            return vec3(yb, floor(c.x * 255.0 + 0.5), floor(c.y * 255.0 + 0.5))
        }

        nv12_bytes: fn(p: vec2) -> vec3 {
            if self.planar > 0.5 {
                return self.planar_bytes(p)
            }
            let t = self.nv12_taps(p)
            let du = 1.0 / self.nv12_size.x
            let yb = floor(self.nv12.sample(t.xy).x * 255.0 + 0.5)
            let ub = floor(self.nv12.sample(t.zw).x * 255.0 + 0.5)
            let vb = floor(self.nv12.sample(vec2(t.z + du, t.w)).x * 255.0 + 0.5)
            return vec3(yb, ub, vb)
        }

        nv12_color: fn(b: vec3) -> vec3 {
            return draw.VideoColor.display_rgb(
                b, self.yuv_r, self.yuv_g, self.yuv_b,
                self.transfer, self.gamut_r, self.gamut_g, self.gamut_b
            )
        }

        pixel: fn() {
            if self.outside_clip(self.world_px) { discard() }
            let q = self.pos * self.rect_size - self.box_rect.xy
            let inside = self.tile_cover(q, self.box_rect.zw, vec4(0.0))
            let uv = clamp(q / max(self.box_rect.zw, vec2(0.0001, 0.0001)), vec2(0.0, 0.0), vec2(1.0, 1.0))
            var yuv = vec3(0.0, 0.0, 0.0)
            if self.planar > 1.5 {
                let s = self.ext_video.sample_video(uv)
                yuv = vec3(floor(s.y * 255.0 + 0.5), floor(s.z * 255.0 + 0.5), floor(s.x * 255.0 + 0.5))
            } else {
                let src_h = if self.planar > 0.5 { self.nv12_size.y } else { floor(self.nv12_size.y / 1.5 + 0.5) }
                let s = uv * vec2(self.nv12_size.x, src_h) - vec2(0.5, 0.5)
                let f = s - floor(s)
                let p = floor(s)
                let top = mix(self.nv12_bytes(p), self.nv12_bytes(p + vec2(1.0, 0.0)), f.x)
                let bottom = mix(self.nv12_bytes(p + vec2(0.0, 1.0)), self.nv12_bytes(p + vec2(1.0, 1.0)), f.x)
                yuv = mix(top, bottom, f.y)
            }
            let rgb = self.nv12_color(yuv)
            let out = Pal.premul(self.filter_color(vec4(rgb, 1.0)))
            return out * self.xf_txty_op.z * inside * self.rounded_cover(self.world_px - self.rect_pos)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebNv12 {
    #[deref]
    pub draw_super: DrawQuad,
    #[live] pub xf_abcd: Vec4f,
    #[live] pub xf_txty_op: Vec4f,
    #[live] pub box_rect: Vec4f,
    #[live] pub clip_rect: Vec4f,
    #[live] pub clip_radii: Vec4f,
    #[live] pub filter_enabled: f32,
    #[live] pub filter_r: Vec4f,
    #[live] pub filter_g: Vec4f,
    #[live] pub filter_b: Vec4f,
    #[live] pub filter_a: Vec4f,
    #[live] pub filter_bias: Vec4f,
    #[live] pub nv12_size: Vec2f,
    /// `0.0` = tight NV12 `VecRu8`, `1.0` = biplanar GPU R8+RG8 (or P010), `2.0` = external video texture.
    #[live] pub planar: f32,
    #[live] pub chroma_full: f32,
    #[live] pub yuv_r: Vec4f,
    #[live] pub yuv_g: Vec4f,
    #[live] pub yuv_b: Vec4f,
    #[live] pub transfer: f32,
    #[live] pub gamut_r: Vec3f,
    #[live] pub gamut_g: Vec3f,
    #[live] pub gamut_b: Vec3f,
    #[live] pub pad_nv12: f32,
}

impl DrawWebNv12 {
    pub(crate) fn set_filter(&mut self, matrix: Option<&ColorMatrix>) {
        self.filter_enabled = if matrix.is_some() { 1.0 } else { 0.0 };
        if let Some(matrix) = matrix {
            [self.filter_r, self.filter_g, self.filter_b, self.filter_a, self.filter_bias] = matrix.shader_rows();
        }
    }

    pub fn set_color(&mut self, color: VideoColor) {
        let u = color.draw_uniforms();
        self.yuv_r = Vec4f { x: u.yuv_r[0], y: u.yuv_r[1], z: u.yuv_r[2], w: u.yuv_r[3] };
        self.yuv_g = Vec4f { x: u.yuv_g[0], y: u.yuv_g[1], z: u.yuv_g[2], w: u.yuv_g[3] };
        self.yuv_b = Vec4f { x: u.yuv_b[0], y: u.yuv_b[1], z: u.yuv_b[2], w: u.yuv_b[3] };
        self.transfer = u.transfer;
        self.gamut_r = Vec3f { x: u.gamut_r[0], y: u.gamut_r[1], z: u.gamut_r[2] };
        self.gamut_g = Vec3f { x: u.gamut_g[0], y: u.gamut_g[1], z: u.gamut_g[2] };
        self.gamut_b = Vec3f { x: u.gamut_b[0], y: u.gamut_b[1], z: u.gamut_b[2] };
    }

    pub fn set_nv12(&mut self, texture: &Texture, width: u32, height: u32, color: VideoColor) {
        self.set_color(color);
        self.draw_vars.set_texture(0, texture);
        self.draw_vars.set_texture(1, texture);
        self.draw_vars.empty_texture(2);
        self.planar = 0.0;
        self.chroma_full = 0.0;
        self.nv12_size = vec2(width as f32, Texture::nv12_rows(height) as f32);
    }

    pub fn set_planes(&mut self, luma: &Texture, chroma: &Texture, width: u32, height: u32, color: VideoColor, full_chroma: bool) {
        self.set_color(color);
        self.draw_vars.set_texture(0, luma);
        self.draw_vars.set_texture(1, chroma);
        self.draw_vars.empty_texture(2);
        self.planar = 1.0;
        self.chroma_full = if full_chroma { 1.0 } else { 0.0 };
        self.nv12_size = vec2(width as f32, height as f32);
    }

    pub fn set_external(&mut self, texture: &Texture, width: u32, height: u32, color: VideoColor) {
        self.set_color(color);
        self.draw_vars.empty_texture(0);
        self.draw_vars.empty_texture(1);
        self.draw_vars.set_texture(2, texture);
        self.planar = 2.0;
        self.chroma_full = 0.0;
        self.nv12_size = vec2(width as f32, height as f32);
    }

    pub fn draw_video(&mut self, cx: &mut Cx2d, xf: Affine, rect: wt::Rect, opacity: f32, clip: Option<RoundedClip>) {
        let pad = if xf.is_axis_aligned() {
            0.0
        } else {
            let (sx, sy) = xf.scale_axes();
            let det = (xf.a * xf.d - xf.b * xf.c).abs();
            if det > 1e-6 { sx.max(sy) / (det * cx.current_dpi_factor() as f32) } else { 0.0 }
        };
        let quad = wt::Rect::new(rect.x - pad, rect.y - pad, rect.width + pad * 2.0, rect.height + pad * 2.0);
        self.xf_abcd = vec4(xf.a, xf.b, xf.c, xf.d);
        self.xf_txty_op = vec4(xf.tx, xf.ty, opacity, pad);
        self.box_rect = vec4(pad, pad, rect.width, rect.height);
        let placed;
        (placed, self.clip_rect, self.clip_radii) = place_quad(xf, quad, clip);
        self.draw_abs(cx, placed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

    #[test]
    fn draw_web_nv12_compiles_on_all_four_shader_backends() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            cx.with_vm(|vm| {
                for (backend, value) in [
                    ("metal", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWebNv12, "metal", false)})),
                    ("hlsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWebNv12, "hlsl", false)})),
                    ("glsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWebNv12, "glsl", false)})),
                    ("wgsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawWebNv12, "wgsl", false)})),
                ] {
                    let text = vm
                        .heap()
                        .string_with(value, |_heap, text| text.to_string())
                        .expect("shader compiler answers with source");
                    assert!(!text.starts_with("ERRORS"), "{backend} failed to compile DrawWebNv12: {text}");
                    for sym in ["display_rgb", "filter_color", "rounded_cover", "planar_bytes"] {
                        assert!(text.contains(&format!("{sym}(")), "{backend}: missing {sym} in {text}");
                    }
                }
            });
        });
    }
}
