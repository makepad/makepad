#![forbid(unsafe_code)]
//! `DrawWebBox`: the CSS box in one instanced quad.
//!
//! One shader draws a filled rounded rectangle, a tiled CSS gradient, a border with per-side widths,
//! colours and styles, and an outer or inset box shadow. Which of these an instance draws is its
//! `mode`; all of them are evaluated analytically per pixel, so nothing is rasterised on the CPU
//! and a page of boxes is one draw call of instances.
//!
//! Colours reach the shader premultiplied, with any group opacity already folded in. Lengths are
//! in the quad's own layout pixels, measured from its top-left corner.
//!
//! Cost per pixel: one rounded-rect distance for a fill or gradient, two for a border, and the
//! four-tap Gaussian integral of `GaussShadow` for a shadow.

pub(crate) use crate::draw_web_calls::clip_vectors;
pub use crate::draw_web_calls::{fit_radii, premultiplied};
use crate::wt;
use makepad_widgets::*;

/// What the active GPU changes in `DrawWebText`. One that prefers SDF text draws no outlines: every
/// run, transformed or not, samples the glyph atlas, and the outline code is left out of its program.
/// A `..` leaves a key that is already there alone: this one comes before `DrawText`'s.
pub(crate) mod device_override {
    use makepad_widgets::*;

    mod outlines {
        use makepad_widgets::*;
        script_mod! {
            mod.draw._WebTextDevice = {
                force_slug: true
                vertex: fn() { self.outline_vertex() }
                pixel: fn() { return self.outline_pixel() }
            }
        }
    }

    mod atlas_only {
        use makepad_widgets::*;
        script_mod! {
            use mod.prelude.widgets_internal.*

            mod.draw._WebTextDevice = {
                force_slug: false

                vertex: fn() {
                    let anchor = self.rect_pos - self.run_offset
                    var glyph = vec3(self.rect_pos, 0.0)
                    // Only an upright run lies on the device grid.
                    if self.texture_index < -1.5 && self.plane_on < 0.5 && self.xf_abcd.y == 0.0 && self.xf_abcd.z == 0.0 {
                        glyph = self.glyph_position(max(self.draw_pass.dpi_factor, 0.0001))
                    }
                    let p = glyph.xy - anchor + self.geom.pos * self.rect_size
                    self.pos = self.geom.pos
                    self.set_phase_uvs(self.geom.pos.xy, glyph.z)
                    self.run_px = p
                    self.world_px = self.xf_abcd.xy * p.x + self.xf_abcd.zw * p.y + anchor
                    self.vertex_pos = self.place_world(self.world_px, self.glyph_depth + self.draw_call.zbias)
                }

                pixel: fn() {
                    if self.outside_clip(self.world_px) { discard() }
                    if self.run_clip.z >= self.run_clip.x {
                        if self.run_px.x < self.run_clip.x || self.run_px.x >= self.run_clip.z ||
                            self.run_px.y < self.run_clip.y || self.run_px.y >= self.run_clip.w { discard() }
                    }
                    var ink = vec4(0.0)
                    if self.texture_index > 0.5 && self.texture_index < 1.5 {
                        let half_texel = vec2(0.5) / self.color_texture.size()
                        let c = self.filter_color(self.color_texture.sample(clamp(self.t.xy, self.t_min + half_texel, self.t_max - half_texel)))
                        ink = vec4(c.rgb * c.a, c.a) * self.bitmap_opacity
                    } else {
                        ink = self.sample_text_pixel()
                    }
                    if self.clip_rect.z <= 0.0 { return ink }
                    return ink * self.rounded_cover(self.world_px - (self.rect_pos - self.run_offset))
                }
            }
        }
    }

    pub fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        if vm.cx().prefers_sdf_text() {
            atlas_only::script_mod(vm)
        } else {
            outlines::script_mod(vm)
        }
    }
}

script_mod! {
    use mod.prelude.widgets_internal.*

    mod.draw.DrawWebBox = set_type_default() do #(DrawWebBox::script_shader(vm)){
        ..mod.draw.DrawQuad
        box_rect: vec4(0.0, 0.0, 0.0, 0.0)
        aux_rect: vec4(0.0, 0.0, 0.0, 0.0)
        radii: vec4(0.0, 0.0, 0.0, 0.0)
        color0: vec4(0.0, 0.0, 0.0, 0.0)
        color1: vec4(0.0, 0.0, 0.0, 0.0)
        color2: vec4(0.0, 0.0, 0.0, 0.0)
        color3: vec4(0.0, 0.0, 0.0, 0.0)
        vec_a: vec4(0.0, 0.0, 0.0, 0.0)
        vec_b: vec4(0.0, 0.0, 0.0, 0.0)
        params: vec4(0.0, 0.0, 0.0, 0.0)
        clip_rect: vec4(0.0, 0.0, 0.0, 0.0)
        clip_radii: vec4(0.0, 0.0, 0.0, 0.0)
        gradient_tile: vec4(0.0, 0.0, 0.0, 0.0)

        xf_abcd: vec4(1.0, 0.0, 0.0, 1.0)
        xf_txty_aa: vec4(0.0, 0.0, 0.0, 0.0)
        world_px: varying(vec2f)

        // A 3D plane's homography, row by row: `world_px` is then in the plane's own space, and
        // (x w, y w, w) of the pass is `plane_x`, `plane_y` and `plane_w` dotted with
        // (x, y, 1). The identity keeps flat draws exactly where they were.
        plane_x: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        plane_y: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        plane_w: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        plane_on: uniform(float(0.0))
        plane_px: varying(vec3f)

        plane_point: fn(p: vec2) -> vec3 {
            let q = vec3(p.x, p.y, 1.0)
            return vec3(dot(self.plane_x.xyz, q), dot(self.plane_y.xyz, q), dot(self.plane_w.xyz, q))
        }

        // The clip position of `p` at depth `z`, divided by w per pixel, so what the quad
        // carries is interpolated in the plane's perspective.
        place_world: fn(p: vec2, z: float) -> vec4 {
            let h = self.plane_point(p)
            self.plane_px = h
            let shifted = h.xy + self.draw_list.view_shift * h.z
            self.world = self.draw_list.view_transform * vec4(shifted.x, shifted.y, z * h.z, h.z)
            return self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }

        place_quad: fn(translation: vec2) -> vec4 {
            let p = self.geom.pos * self.rect_size
            self.pos = self.geom.pos
            self.world_px = self.rect_pos + self.xf_abcd.xy * p.x + self.xf_abcd.zw * p.y + translation
            return self.place_world(self.world_px, self.draw_depth + self.draw_call.zbias)
        }

        // The part of an upright box, in `world_px`, that no edge, corner or clip touches: a
        // pixel there is covered whole, and that is nearly all of a page's backgrounds.
        core: varying(vec4f)
        solid_core: fn(translation: vec2) -> vec4 {
            let m = self.xf_abcd
            if self.plane_on > 0.5 || m.y != 0.0 || m.z != 0.0 || m.x <= 0.0 || m.w <= 0.0 { return vec4(1.0, 1.0, 0.0, 0.0) }
            let r = max(max(self.radii.x, self.radii.y), max(self.radii.z, self.radii.w))
            let origin = self.rect_pos + translation
            var lo = max(origin + (self.box_rect.xy + r) * m.xw, max(self.draw_clip.xy, self.draw_list.view_clip.xy - self.draw_list.view_shift))
            var hi = min(origin + (self.box_rect.xy + self.box_rect.zw - r) * m.xw, min(self.draw_clip.zw, self.draw_list.view_clip.zw - self.draw_list.view_shift))
            if self.clip_rect.z > 0.0 {
                let cr = max(max(self.clip_radii.x, self.clip_radii.y), max(self.clip_radii.z, self.clip_radii.w))
                lo = max(lo, self.rect_pos + self.clip_rect.xy + cr)
                hi = min(hi, self.rect_pos + self.clip_rect.xy + self.clip_rect.zw - cr)
            }
            let edge = 1.0 / max(self.draw_pass.dpi_factor, 0.0001)
            return vec4(lo + edge, hi - edge)
        }

        in_core: fn() -> bool {
            let p = self.world_px
            return p.x > self.core.x && p.y > self.core.y && p.x < self.core.z && p.y < self.core.w
        }

        vertex: fn() {
            self.vertex_pos = self.place_quad(self.xf_txty_aa.xy)
            self.core = if self.params.x < 0.5 { self.solid_core(self.xf_txty_aa.xy) } else { vec4(1.0, 1.0, 0.0, 0.0) }
        }

        // The pass's clips are in the pass: a plane's pixel is tested where it lands.
        outside_clip: fn(p: vec2) -> bool {
            var q = p
            if self.plane_on > 0.5 { q = self.plane_px.xy / self.plane_px.z }
            let lo = max(self.draw_clip.xy, self.draw_list.view_clip.xy - self.draw_list.view_shift)
            let hi = min(self.draw_clip.zw, self.draw_list.view_clip.zw - self.draw_list.view_shift)
            return q.x < lo.x || q.y < lo.y || q.x >= hi.x || q.y >= hi.y
        }

        // Signed distance to a rounded rectangle centred on the origin, `half` its half size and
        // `r` its corner radii (top-left, top-right, bottom-right, bottom-left). Negative inside.
        // Handles asymmetric corners larger than half the box (matching software `rounded_rect_sdf`).
        rrect: fn(p: vec2, half: vec2, r: vec4) -> float {
            if max(max(r.x, r.y), max(r.z, r.w)) > min(half.x, half.y) {
                let q0 = abs(p) - half
                var d = min(max(q0.x, q0.y), 0.0) + length(max(q0, vec2(0.0, 0.0)))
                let pos = p + half
                let far = half - p
                if pos.x < r.x && pos.y < r.x { d = max(d, length(pos - vec2(r.x, r.x)) - r.x) }
                if far.x < r.y && pos.y < r.y { d = max(d, length(vec2(far.x, pos.y) - vec2(r.y, r.y)) - r.y) }
                if far.x < r.z && far.y < r.z { d = max(d, length(far - vec2(r.z, r.z)) - r.z) }
                if pos.x < r.w && far.y < r.w { d = max(d, length(vec2(pos.x, far.y) - vec2(r.w, r.w)) - r.w) }
                return d
            }
            let right = step(0.0, p.x)
            let bottom = step(0.0, p.y)
            let rr = mix(mix(r.x, r.w, bottom), mix(r.y, r.z, bottom), right)
            let q = abs(p) - half + vec2(rr, rr)
            return min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - rr
        }

        // Coverage of a pixel at signed distance `d` from an edge, in a space that `m` maps to layout
        // pixels. At a corner the derivatives of `d` are those of two edges: they give the scale
        // only where `m` has no single one.
        edge_cover: fn(d: float, m: vec4) -> float {
            let slope = length(vec2(dFdx(d), dFdy(d)))
            let sx = dot(m.xy, m.xy)
            let sy = dot(m.zw, m.zw)
            if sx > 0.0 && abs(sx - sy) <= 0.001 * sx && abs(dot(m.xy, m.zw)) <= 0.001 * sx {
                return clamp(0.5 - d * sqrt(sx) * self.draw_pass.dpi_factor, 0.0, 1.0)
            }
            return clamp(0.5 - d / max(slope, 0.0001), 0.0, 1.0)
        }

        // In a plane the scale changes across the quad.
        cover: fn(d: float) -> float {
            var m = self.xf_abcd
            if self.plane_on > 0.5 { m = vec4(0.0) }
            return self.edge_cover(d, m)
        }

        // Coverage of a pixel at `p` by a rounded rectangle of `size` at the origin. An upright
        // rectangle without radii takes the pixel's exact overlap, as the software fill does.
        tile_cover: fn(p: vec2, size: vec2, r: vec4) -> float {
            let half = size * 0.5
            let m = self.xf_abcd
            if self.plane_on < 0.5 && m.y == 0.0 && m.z == 0.0 && m.x > 0.0 && m.w > 0.0 && dot(r, r) == 0.0 {
                let scale = m.xw * self.draw_pass.dpi_factor
                let h = vec2(0.5) / scale
                let overlap = clamp((min(p + h, size) - max(p - h, vec2(0.0))) * scale, vec2(0.0), vec2(1.0))
                return overlap.x * overlap.y
            }
            return self.cover(self.rrect(p - half, half, r))
        }

        // The gradient colour at `t` along the gradient line: up to four stops, the offsets in
        // `vec_a`. An instance carries a window `aux_rect.xy` of `t` and is clear outside it, so
        // a gradient of more stops is a run of instances that meet edge to edge.
        gradient_stops: fn(position: float) -> vec4 {
            let window = self.aux_rect
            var t = position
            if window.w >= 0.0 && abs(t) <= #(f32::MAX) {
                t = if window.w > 0.0 { window.z + mod(t - window.z, window.w) } else { window.z }
            }
            if (window.x > -1e37 && t <= window.x) || (window.y < 1e37 && t > window.y) { return vec4(0.0) }
            let s = self.vec_a
            if t <= s.x { return self.color0 }
            if t <= s.y { return mix(self.color0, self.color1, (t - s.x) / (s.y - s.x)) }
            if t <= s.z { return mix(self.color1, self.color2, (t - s.y) / (s.z - s.y)) }
            if t <= s.w { return mix(self.color2, self.color3, (t - s.z) / (s.w - s.z)) }
            return self.color3
        }

        gradient: fn(q: vec2) -> vec4 {
            let tile = self.gradient_tile
            var u = q - tile.xy
            if self.params.z > 0.0 { u.x = mod(u.x, self.params.z) }
            if self.params.w > 0.0 { u.y = mod(u.y, self.params.w) }
            var mask = 1.0
            if self.params.z <= 0.0 && self.params.w <= 0.0 {
                // A lone tile has the same antialiased edge as the software fill.
                mask = self.tile_cover(u, tile.zw, vec4(0.0))
            } else if u.x < 0.0 || u.y < 0.0 || u.x >= tile.z || u.y >= tile.w {
                return vec4(0.0)
            }
            let g = self.vec_b
            var t = 0.5
            if self.params.y < 0.5 {
                if g.z > 0.0 { t = dot(u - tile.zw * 0.5, g.xy) / g.z + 0.5 }
            } else if self.params.y < 1.5 {
                // A zero radius arrives with only the final stop.
                if g.z > 0.0 && g.w > 0.0 { t = length((u - g.xy) / g.zw) }
            } else {
                let delta = u - g.xy
                // atan2(+0, -0) in GradientKind::t is half a turn.
                if delta.x != 0.0 || delta.y != 0.0 { t = atan2(delta.x, -delta.y) / 6.283185307179586 }
                t = fract(t - g.z)
            }
            return self.gradient_stops(t) * mask
        }

        // Pattern coverage for a single border side using analytical device-pixel scale (no
        // `dFdx`/`dFdy` discontinuities across dash/dot wrap boundaries or corner mitres).
        // 1 solid, 2 dashed (3 on / 2 off), 3 dotted (round dots 1 on / 1 off), 4 double.
        border_ink: fn(style: float, bw: float, along: float, across: float, along_px: float, across_px: float) -> float {
            if style > 3.5 {
                if bw >= 3.0 {
                    let d = abs(across - bw * 0.5) - bw / 6.0
                    return 1.0 - clamp(0.5 - d * across_px, 0.0, 1.0)
                }
                return 1.0
            }
            if style > 2.5 {
                let period = bw * 2.0
                let du = (fract((along - bw * 0.5) / period + 0.5) - 0.5) * period
                let d = length(vec2(du, across - bw * 0.5)) - bw * 0.5
                return clamp(0.5 - d * sqrt(along_px * across_px), 0.0, 1.0)
            }
            if style > 1.5 {
                let on = bw * 3.0
                let period = bw * 5.0
                let du = (fract((along - on * 0.5) / period + 0.5) - 0.5) * period
                let d = abs(du) - on * 0.5
                return clamp(0.5 - d * along_px, 0.0, 1.0)
            }
            return 1.0
        }

        // A border: the ring between the box and the box inset by the side widths (`vec_a`: top,
        // right, bottom, left). The two nearest sides compete across corner mitres with 1px AA.
        border: fn(q: vec2, inside: float) -> vec4 {
            let w = self.vec_a
            let size = self.box_rect.zw
            let inner_size = max(size - vec2(w.w + w.y, w.x + w.z), vec2(0.0, 0.0))
            let inner_radii = max(
                self.radii - vec4(max(w.x, w.w), max(w.x, w.y), max(w.z, w.y), max(w.z, w.w))
                vec4(0.0, 0.0, 0.0, 0.0)
            )
            var ring = inside * (1.0 - self.tile_cover(q - vec2(w.w, w.x), inner_size, inner_radii))
            if inner_size.x <= 0.0 || inner_size.y <= 0.0 {
                ring = inside
            }
            if ring <= 0.0 { return vec4(0.0, 0.0, 0.0, 0.0) }

            let dpi = max(self.draw_pass.dpi_factor, 0.0001)
            let sx = max(length(self.xf_abcd.xy) * dpi, 0.0001)
            let sy = max(length(self.xf_abcd.zw) * dpi, 0.0001)
            // Track the two nearest active sides for antialiased corner mitres.
            var b1 = 1e30
            var col1 = vec4(0.0, 0.0, 0.0, 0.0)
            var sty1 = 0.0
            var bw1 = 1.0
            var dep1 = 0.0
            var along1 = q.x
            var horiz1 = 1.0
            var b2 = 1e30
            var col2 = vec4(0.0, 0.0, 0.0, 0.0)
            var sty2 = 0.0
            var bw2 = 1.0
            var dep2 = 0.0
            var along2 = q.x
            var horiz2 = 1.0

            if w.x > 0.0 {
                b1 = q.y / w.x
                col1 = self.color0
                sty1 = self.vec_b.x
                bw1 = w.x
                dep1 = q.y
                along1 = q.x
                horiz1 = 1.0
            }
            if w.y > 0.0 {
                let dep = size.x - q.x
                let v = dep / w.y
                if v < b1 {
                    b2 = b1; col2 = col1; sty2 = sty1; bw2 = bw1; dep2 = dep1; along2 = along1; horiz2 = horiz1
                    b1 = v; col1 = self.color1; sty1 = self.vec_b.y; bw1 = w.y; dep1 = dep; along1 = q.y; horiz1 = 0.0
                } else if v < b2 {
                    b2 = v; col2 = self.color1; sty2 = self.vec_b.y; bw2 = w.y; dep2 = dep; along2 = q.y; horiz2 = 0.0
                }
            }
            if w.z > 0.0 {
                let dep = size.y - q.y
                let v = dep / w.z
                if v < b1 {
                    b2 = b1; col2 = col1; sty2 = sty1; bw2 = bw1; dep2 = dep1; along2 = along1; horiz2 = horiz1
                    b1 = v; col1 = self.color2; sty1 = self.vec_b.z; bw1 = w.z; dep1 = dep; along1 = q.x; horiz1 = 1.0
                } else if v < b2 {
                    b2 = v; col2 = self.color2; sty2 = self.vec_b.z; bw2 = w.z; dep2 = dep; along2 = q.x; horiz2 = 1.0
                }
            }
            if w.w > 0.0 {
                let dep = q.x
                let v = dep / w.w
                if v < b1 {
                    b2 = b1; col2 = col1; sty2 = sty1; bw2 = bw1; dep2 = dep1; along2 = along1; horiz2 = horiz1
                    b1 = v; col1 = self.color3; sty1 = self.vec_b.w; bw1 = w.w; dep1 = dep; along1 = q.y; horiz1 = 0.0
                } else if v < b2 {
                    b2 = v; col2 = self.color3; sty2 = self.vec_b.w; bw2 = w.w; dep2 = dep; along2 = q.y; horiz2 = 0.0
                }
            }

            let c1 = col1 * self.border_ink(sty1, bw1, along1, dep1, if horiz1 > 0.5 { sx } else { sy }, if horiz1 > 0.5 { sy } else { sx })
            if b1 < 1.0 && b2 < 1.0 && abs(horiz1 - horiz2) > 0.5 {
                let dist = (dep2 * bw1 - dep1 * bw2) / max(length(vec2(bw1, bw2)), 0.0001) * sqrt(sx * sy)
                if dist < 0.5 {
                    let c2 = col2 * self.border_ink(sty2, bw2, along2, dep2, if horiz2 > 0.5 { sx } else { sy }, if horiz2 > 0.5 { sy } else { sx })
                    return mix(c2, c1, clamp(0.5 + dist, 0.0, 1.0)) * ring
                }
            }
            return c1 * ring
        }

        // Exact 4-corner analytical Gaussian box shadow (independent tl/tr/br/bl radii in `r`).
        shadow_erf2: fn(x0: vec2) -> vec2 {
            let s = sign(x0)
            let a = abs(x0)
            var x1 = 1.0 + (0.278393 + (0.230389 + 0.078108 * (a * a)) * a) * a
            x1 = x1 * x1
            return s - s / (x1 * x1)
        }

        shadow_x4: fn(x: float, y: float, sigma: float, r: vec4, half_size: vec2) -> float {
            let yt = y + half_size.y
            let yb = half_size.y - y
            var left_in = 0.0
            if yt < r.x {
                let dd = r.x - yt
                left_in = r.x - sqrt(max(0.0, r.x * r.x - dd * dd))
            } else if yb < r.w {
                let dd = r.w - yb
                left_in = r.w - sqrt(max(0.0, r.w * r.w - dd * dd))
            }
            var right_in = 0.0
            if yt < r.y {
                let dd = r.y - yt
                right_in = r.y - sqrt(max(0.0, r.y * r.y - dd * dd))
            } else if yb < r.z {
                let dd = r.z - yb
                right_in = r.z - sqrt(max(0.0, r.z * r.z - dd * dd))
            }
            let left_x = -half_size.x + left_in
            let right_x = half_size.x - right_in
            let integral = 0.5 + 0.5 * self.shadow_erf2(vec2(x - right_x, x - left_x) * (0.70710678 / sigma))
            return integral.y - integral.x
        }

        shadow_4: fn(lower: vec2, upper: vec2, point: vec2, sigma: float, r: vec4) -> float {
            let center = (lower + upper) * 0.5
            let half_size = (upper - lower) * 0.5
            let p = point - center
            let low = p.y - half_size.y
            let high = p.y + half_size.y
            let start = clamp(-3.0 * sigma, low, high)
            let end = clamp(3.0 * sigma, low, high)
            let step = (end - start) * 0.25
            var y = start + step * 0.5
            var value = 0.0
            let inv_norm = 0.39894228 / sigma
            let inv_2s2 = 0.5 / (sigma * sigma)
            for _i in 0..4 {
                value = value + self.shadow_x4(p.x, p.y - y, sigma, r, half_size) * (exp(-(y * y) * inv_2s2) * inv_norm) * step
                y = y + step
            }
            return value
        }

        // The shape that casts the shadow, blurred, or with its own edges when there is no blur.
        shadow_shape: fn(p: vec2) -> float {
            let lower = self.aux_rect.xy
            if self.params.w > 0.5 { return self.tile_cover(p - lower, self.aux_rect.zw, self.vec_a) }
            return self.shadow_4(lower, lower + self.aux_rect.zw, p, self.params.y, self.vec_a)
        }

        rounded_cover: fn(world_px: vec2) -> float {
            if self.clip_rect.z <= 0.0 { return 1.0 }
            let half = self.clip_rect.zw * 0.5
            let d = self.rrect(world_px - self.clip_rect.xy - half, half, self.clip_radii)
            return clamp(0.5 - d * max(self.draw_pass.dpi_factor, 0.0001), 0.0, 1.0)
        }

        wavy_coverage: fn(q: vec2) -> float {
            let dx = dFdx(q) * 0.25
            let dy = dFdy(q) * 0.25
            var covered = 0.0
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = q + dx * (float(sx) - 1.5) + dy * (float(sy) - 1.5)
                    // q is relative to the band top, one thickness above the decoration.
                    let y = p.y / self.params.y - 1.5
                    let wave = sin(6.283185307179586 * p.x / self.params.z)
                    if p.x >= 0.0 && p.x < self.box_rect.z && abs(y - wave) <= 0.5 { covered += 1.0 }
                }
            }
            return covered / 16.0
        }

        pixel: fn() {
            if self.in_core() { return self.color0 }
            if self.outside_clip(self.world_px) { discard() }
            let p = self.pos * self.rect_size
            let q = p - self.box_rect.xy
            let inside = self.tile_cover(q, self.box_rect.zw, self.radii)
            let mode = self.params.x
            let mut out = vec4(0.0, 0.0, 0.0, 0.0)
            if mode < 0.5 {
                out = self.color0 * inside
            } else if mode < 1.5 {
                out = self.gradient(q) * inside
            } else if mode < 2.5 {
                out = self.border(q, inside)
            } else if mode < 3.5 {
                // Outer shadow: the blurred `aux_rect`, cut away under the box itself.
                let v = self.shadow_shape(p)
                out = self.color0 * v * (1.0 - inside)
            } else if mode < 4.5 {
                // Inset shadow: everything outside the blurred `aux_rect`, kept inside the box.
                let v = self.shadow_shape(p)
                out = self.color0 * (1.0 - v) * inside
            } else {
                out = self.color0 * self.wavy_coverage(q)
            }
            return out * self.rounded_cover(self.world_px - self.rect_pos)
        }
    }

    mod.draw.DrawWebTexture = set_type_default() do #(DrawWebTexture::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        // The matrix takes straight sRGB, with a bias for each output channel.
        filter_color: fn(c: vec4) -> vec4 {
            if self.filter_enabled < 0.5 { return c }
            let product = vec4(dot(self.filter_r, c), dot(self.filter_g, c), dot(self.filter_b, c), dot(self.filter_a, c))
            return clamp(product + self.filter_bias, vec4(0.0), vec4(1.0))
        }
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
        core: varying(vec4f)
        solid_core: mod.draw.DrawWebBox.solid_core
        in_core: mod.draw.DrawWebBox.in_core
        vertex: fn() {
            self.vertex_pos = self.place_quad(self.xf_txty_op.xy)
            self.core = self.solid_core(self.xf_txty_op.xy)
        }
        tile_texel: fn(i: vec2) -> vec4 {
            var t = i
            // A WebGL/WebGPU canvas frame has its rows from the bottom.
            if self.flip_y > 0.5 { t.y = self.src_size.y - 1.0 - t.y }
            return self.image.sample_lod((t + vec2(0.5)) / self.src_size, 0.0)
        }
        sample_tile: fn(q: vec2) -> vec4 {
            var u = q - self.tile.xy
            var cov = self.tile_cover(q, self.box_rect.zw, self.radii)
            if self.pitch.x <= 0.0 && self.pitch.y <= 0.0 {
                cov = cov * self.tile_cover(u, self.tile.zw, vec4(0.0))
            } else {
                if self.pitch.x > 0.0 { u.x = mod(u.x, self.pitch.x) }
                if self.pitch.y > 0.0 { u.y = mod(u.y, self.pitch.y) }
                if u.x < 0.0 || u.y < 0.0 || u.x >= self.tile.z || u.y >= self.tile.w { return vec4(0.0) }
            }
            if cov <= 0.0 { return vec4(0.0) }
            let at = u / self.tile.zw * self.src_size
            var c = vec4(0.0)
            if self.nearest > 0.5 {
                c = self.tile_texel(clamp(floor(at), vec2(0.0), self.src_size - vec2(1.0)))
            } else {
                let s = clamp(at - vec2(0.5), vec2(0.0), self.src_size - vec2(1.0))
                let lo = floor(s)
                let hi = ceil(s)
                let f = s - lo
                let top = mix(self.tile_texel(lo), self.tile_texel(vec2(hi.x, lo.y)), f.x)
                let bottom = mix(self.tile_texel(vec2(lo.x, hi.y)), self.tile_texel(hi), f.x)
                c = mix(top, bottom, f.y)
            }
            // A tile that was rendered here (an SVG's) is premultiplied; a decoded picture is not.
            if self.src_premul > 0.5 { c = vec4(c.xyz / max(c.w, 0.0001), c.w) }
            return Pal.premul(self.filter_color(c)) * cov
        }
        picture_uv: fn() -> vec2 {
            var uv = clamp((self.pos * self.rect_size - self.box_rect.xy) / self.box_rect.zw, vec2(0.0, 0.0), vec2(1.0, 1.0))
            if self.flip_y > 0.5 { uv.y = 1.0 - uv.y }
            return uv
        }
        pixel: fn() {
            // The middle of a plain picture is its texels.
            if self.tile.z <= 0.0 && self.filter_enabled < 0.5 && self.in_core() {
                return Pal.premul(self.image.sample(self.picture_uv())) * self.xf_txty_op.z
            }
            if self.outside_clip(self.world_px) { discard() }
            let q = self.pos * self.rect_size - self.box_rect.xy
            if self.tile.z > 0.0 {
                return self.sample_tile(q) * self.xf_txty_op.z * self.rounded_cover(self.world_px - self.rect_pos)
            }
            let inside = self.tile_cover(q, self.box_rect.zw, vec4(0.0))
            let texel = self.image.sample(self.picture_uv())
            return Pal.premul(self.filter_color(texel)) * self.xf_txty_op.z * inside * self.rounded_cover(self.world_px - self.rect_pos)
        }
    }

    // The light shaders draw the common case of the general ones above: upright, unfiltered and
    // under no rounded clip. The vertex stage cuts the quad to its clip, so no pixel tests one, and
    // each program needs few enough registers for a tiled GPU to run all its threads.
    mod.draw.DrawWebSolid = set_type_default() do #(DrawWebSolid::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: vec4(0.0, 0.0, 0.0, 0.0)
        pixel: fn() { return self.color }
    }

    // Unblended, so what it hides behind it is not shaded.
    mod.draw.DrawWebSolidOpaque = set_type_default() do #(DrawWebSolidOpaque::script_shader(vm)){
        ..mod.draw.DrawWebSolid
        alpha_blend: false
    }

    mod.draw.DrawWebRoundedFill = set_type_default() do #(DrawWebRoundedFill::script_shader(vm)){
        ..mod.draw.DrawQuad
        color: vec4(0.0, 0.0, 0.0, 0.0)
        radii: vec4(0.0, 0.0, 0.0, 0.0)
        // From the centre, and half the size, in device pixels.
        at: varying(vec4f)
        vertex: fn() {
            self.vertex_pos = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
            let size = self.rect_size * self.draw_pass.dpi_factor
            self.at = vec4((self.pos - vec2(0.5)) * size, size * 0.5)
        }
        pixel: fn() {
            let r = self.radii
            let side = if self.at.x < 0.0 { r.xw } else { r.yz }
            let rr = if self.at.y < 0.0 { side.x } else { side.y }
            let q = abs(self.at.xy) - self.at.zw + vec2(rr, rr)
            let d = min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - rr
            return self.color * clamp(0.5 - d, 0.0, 1.0)
        }
    }

    mod.draw.DrawWebImagePlain = set_type_default() do #(DrawWebImagePlain::script_shader(vm)){
        ..mod.draw.DrawQuad
        image: texture_2d(float)
        opacity: 1.0
        uv: varying(vec2f)
        vertex: fn() {
            self.vertex_pos = self.clip_and_transform_vertex(self.rect_pos, self.rect_size)
            self.uv = vec2(self.pos.x, mix(self.pos.y, 1.0 - self.pos.y, self.flip_y))
        }
        pixel: fn() {
            let c = self.image.sample(self.uv)
            return vec4(c.rgb * c.a, c.a) * self.opacity
        }
    }

    mod.draw.DrawWebText = set_type_default() do #(DrawWebText::script_shader(vm)){
        ..mod.draw._WebTextDevice,
        ..mod.draw.DrawText
        bitmap_opacity: 1.0
        filter_color: mod.draw.DrawWebTexture.filter_color
        clip_rect: vec4(0.0, 0.0, 0.0, 0.0)
        clip_radii: vec4(0.0, 0.0, 0.0, 0.0)
        world_px: varying(vec2f)
        run_px: varying(vec2f)
        plane_x: uniform(vec4(1.0, 0.0, 0.0, 0.0))
        plane_y: uniform(vec4(0.0, 1.0, 0.0, 0.0))
        plane_w: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        plane_on: uniform(float(0.0))
        plane_px: varying(vec3f)
        plane_point: mod.draw.DrawWebBox.plane_point
        place_world: mod.draw.DrawWebBox.place_world
        outside_clip: mod.draw.DrawWebBox.outside_clip
        rrect: mod.draw.DrawWebBox.rrect
        rounded_cover: mod.draw.DrawWebBox.rounded_cover

        // No pixel snapping for outlines and fields: they land where layout, scrolling and the
        // transform put them, and the shader antialiases them there. A native coverage image is
        // already antialiased for the device grid, so it takes the grid position and phase that
        // `DrawText` gives it. Only upright runs outside a 3D plane have one.
        outline_vertex: fn() {
            let use_slug = if self.texture_index > 2.5 { 1.0 } else { 0.0 }

            // Reconstruct the run anchor from the glyph's final, aligned position.
            let anchor = self.rect_pos - self.run_offset
            var glyph = vec3(self.rect_pos, 0.0)
            if self.texture_index < -1.5 { glyph = self.glyph_position(max(self.draw_pass.dpi_factor, 0.0001)) }
            let p_raster = glyph.xy - anchor + self.geom.pos * self.rect_size
            let world_raster = self.xf_abcd.xy * p_raster.x + self.xf_abcd.zw * p_raster.y + anchor

            // A slug glyph: its curves are in [0, 1]^2 over the ink box, which `DrawText` padded
            // by `aa_pad_px` device pixels on every side. Take the padding off, map the ink box
            // through the transform, then grow it outward by at least a device pixel in screen
            // space (rotated, skewed or mirrored too), so `pos` stays an affine function of the
            // quad and its derivatives are exact.
            let dpi = max(self.draw_pass.dpi_factor, 0.0001)
            let pad_lpx = max(self.aa_pad_px, 0.0) / dpi
            let content_size = max(self.rect_size - vec2(2.0 * pad_lpx, 2.0 * pad_lpx), vec2(0.0001, 0.0001))

            let p0_run = self.run_offset + vec2(pad_lpx, pad_lpx)
            let w0 = self.xf_abcd.xy * p0_run.x + self.xf_abcd.zw * p0_run.y + anchor
            let e_u = self.xf_abcd.xy * content_size.x
            let e_v = self.xf_abcd.zw * content_size.y

            // The ink box's edges in device pixels, and the inverse: how far one device pixel
            // moves along each glyph axis.
            // In a 3D plane the edges are first taken through the plane's derivative at the run.
            let h0 = self.plane_point(w0)
            let inv_w = 1.0 / max(h0.z, 0.000001)
            let s0 = h0.xy * inv_w
            let j_u = (vec2(dot(self.plane_x.xy, e_u), dot(self.plane_y.xy, e_u)) - s0 * dot(self.plane_w.xy, e_u)) * inv_w
            let j_v = (vec2(dot(self.plane_x.xy, e_v), dot(self.plane_y.xy, e_v)) - s0 * dot(self.plane_w.xy, e_v)) * inv_w
            let m = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.draw_list.view_transform)
            let half_vp = self.slug_viewport_px * 0.5
            let m_u = (m * vec4(j_u.x, j_u.y, 0.0, 0.0)).xy * half_vp
            let m_v = (m * vec4(j_v.x, j_v.y, 0.0, 0.0)).xy * half_vp
            let det = m_u.x * m_v.y - m_u.y * m_v.x
            let safe_det = if abs(det) < 0.000001 {
                if det < 0.0 { -0.000001 } else { 0.000001 }
            } else {
                det
            }
            let grad_u = vec2(m_v.y, -m_v.x) / safe_det
            let grad_v = vec2(-m_u.y, m_u.x) / safe_det

            let corner = self.geom.pos * 2.0 - 1.0
            let pad_px = max(self.aa_pad_px, 1.0)
            let du = corner.x * min(pad_px * (abs(grad_u.x) + abs(grad_u.y)), 4.0)
            let dv = corner.y * min(pad_px * (abs(grad_v.x) + abs(grad_v.y)), 4.0)
            let pos_slug = self.geom.pos + vec2(du, dv)
            let world_slug = w0 + e_u * pos_slug.x + e_v * pos_slug.y
            let run_slug = p0_run + vec2(pos_slug.x * content_size.x, pos_slug.y * content_size.y)

            self.pos = mix(self.geom.pos, pos_slug, use_slug)
            self.set_phase_uvs(self.geom.pos.xy, glyph.z)
            self.run_px = mix(p_raster, run_slug, use_slug)
            self.world_px = mix(world_raster, world_slug, use_slug)
            self.vertex_pos = self.place_world(self.world_px, self.glyph_depth + self.draw_call.zbias)
        }

        // A row of axis-aligned subpixels shares a horizontal ray. A column
        // shares a vertical ray. Both visit the same band and fetch the same
        // quadratic for every sample along the ray.
        web_parallel_grid: fn(dx: vec2, dy: vec2, grid: float) -> bool {
            return self.slug_band_count() > 0.5 && grid > 1.5 && dx.y == 0.0 && dy.x == 0.0
        }

        // Scan columns first. Each row then combines its coverage with the
        // four column results in the same order as the scalar grid. A vertical
        // scan reflects the quadratic across x=y and reverses the winding.
        web_grid_sum: fn(x: vec4, y: vec4, inv_px: vec2, grid: float) -> float {
            let run = self.calc_texel_run_uv(self.curve_texture.size(), floor(self.slug_curve_offset() + 0.5) * 2.0)
            let bands_u = run.x + floor(self.slug_band_offset() + 0.5) * run.z
            let count = floor(self.slug_band_count() + 0.5)
            var v0 = vec4(0.0)
            var v1 = vec4(0.0)
            var v2 = vec4(0.0)
            var v3 = vec4(0.0)
            var w0 = vec4(0.0)
            var w1 = vec4(0.0)
            var w2 = vec4(0.0)
            var w3 = vec4(0.0)
            var alpha = 0.0
            var ray = 0.0
            for r in 0..8 {
                if ray >= grid * 2.0 { break }
                let horizontal = ray >= grid
                let lane = if horizontal { ray - grid } else { ray }
                let axis = if horizontal { x } else { y }
                let cross_at = self.pick_channel(if horizontal { y } else { x }, lane)
                let inv = if horizontal { inv_px.x } else { inv_px.y }
                let least = min(axis.x, if grid > 2.5 { axis.w } else { axis.y })
                let band = clamp(floor(cross_at * count), 0.0, count - 1.0)
                let lists = self.curve_texture.sample_nearest(vec2(bands_u + band * run.z, run.y), 0.0)
                let list = if horizontal { lists.xy } else { lists.zw }
                let start = bands_u + list.x * run.z
                var cov = vec4(0.0)
                var weight = vec4(0.0)
                var group = 0.0
                // A band occupies one 2048-texel row, in groups of four curves.
                for i in 0..256 {
                    if group >= list.y { break }
                    let entries = self.curve_texture.sample_nearest(vec2(start + group * run.z, run.y), 0.0)
                    var last = 0.0
                    var channel = 0.0
                    for j in 0..4 {
                        let u = run.x + self.pick_channel(entries, channel) * run.z
                        let a = self.curve_texture.sample_nearest(vec2(u, run.y), 0.0)
                        let b = self.curve_texture.sample_nearest(vec2(u + run.z, run.y), 0.0).xy
                        let p12 = if horizontal { a } else { a.yxwz }
                        let p3 = if horizontal { b } else { b.yx }
                        let code = self.calc_root_code(p12.y - cross_at, p12.w - cross_at, p3.y - cross_at)
                        if code != u32(0) {
                            // Keep each tap's local origin when solving. Shifting
                            // the roots afterwards loses precision near an edge.
                            let r0 = self.web_ray_roots(p12, p3, axis.x, cross_at) * inv
                            let r1 = self.web_ray_roots(p12, p3, axis.y, cross_at) * inv
                            var r2 = vec2(0.0)
                            var r3 = vec2(0.0)
                            if grid > 2.5 {
                                r2 = self.web_ray_roots(p12, p3, axis.z, cross_at) * inv
                                r3 = self.web_ray_roots(p12, p3, axis.w, cross_at) * inv
                            }
                            if (code & u32(1)) != u32(0) {
                                let tap = vec4(r0.x, r1.x, r2.x, r3.x)
                                cov = cov + clamp(tap + vec4(0.5), vec4(0.0), vec4(1.0))
                                weight = max(weight, clamp(vec4(1.0) - abs(tap) * 2.0, vec4(0.0), vec4(1.0)))
                            }
                            if code > u32(1) {
                                let tap = vec4(r0.y, r1.y, r2.y, r3.y)
                                cov = cov - clamp(tap + vec4(0.5), vec4(0.0), vec4(1.0))
                                weight = max(weight, clamp(vec4(1.0) - abs(tap) * 2.0, vec4(0.0), vec4(1.0)))
                            }
                        }
                        last = max(max(p12.x, p12.z), p3.x)
                        channel = channel + 1.0
                    }
                    if (last - least) * inv < -0.5 { break }
                    group = group + 1.0
                }
                if horizontal {
                    alpha = alpha + self.calc_coverage(cov.x, self.pick_channel(v0, lane), weight.x, self.pick_channel(w0, lane))
                    alpha = alpha + self.calc_coverage(cov.y, self.pick_channel(v1, lane), weight.y, self.pick_channel(w1, lane))
                    if grid > 2.5 {
                        alpha = alpha + self.calc_coverage(cov.z, self.pick_channel(v2, lane), weight.z, self.pick_channel(w2, lane))
                        alpha = alpha + self.calc_coverage(cov.w, self.pick_channel(v3, lane), weight.w, self.pick_channel(w3, lane))
                    }
                } else if lane < 0.5 {
                    v0 = -cov
                    w0 = weight
                } else if lane < 1.5 {
                    v1 = -cov
                    w1 = weight
                } else if lane < 2.5 {
                    v2 = -cov
                    w2 = weight
                } else {
                    v3 = -cov
                    w3 = weight
                }
                ray = ray + 1.0
            }
            return alpha
        }

        web_ray_roots: fn(p12: vec4, p3: vec2, along: float, across: float) -> vec2 {
            let origin = vec2(along, across)
            return self.solve_horiz_poly(p12 - vec4(origin, origin), p3 - origin)
        }

        // Slug coverage. Analytic Slug alpha_at already box-integrates each sample cell, so
        // 4x4 (16 taps) only for tiny sub-16 dpx text (<= 8px @ 2x),
        // 2x2 (4 taps) for normal 16..40 dpx body text (8..20px @ 2x),
        // 1x1 (1 tap) for large >40 dpx headings (>20px @ 2x).
        // Each tap integrates its 1/grid of the pixel along the screen axes. Single taps,
        // skewed grids and unbanded glyphs use alpha_at for every tap. The coverage is
        // then shaped by the ink's luminance,
        // because the target blends in sRGB: dark ink would come out heavy and light ink thin.
        sample_web_slug_pixel: fn(dsdx: vec2, dsdy: vec2) -> vec4 {
            if self.slug_curve_count() < 0.5 {
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            let sample = self.pos
            let px_x = max(length(vec2(dsdx.x, dsdy.x)), 0.00001)
            let px_y = max(length(vec2(dsdx.y, dsdy.y)), 0.00001)
            let px_max = max(px_x, px_y)

            let use_4x4 = self.aa_4x4 > 0.5 || (self.aa_2x2 <= 0.5 && px_max > 0.0625)
            let use_2x2 = self.aa_2x2 > 0.5 || px_max > 0.025
            let grid = if use_4x4 { 4.0 } else if use_2x2 { 2.0 } else { 1.0 }
            let inv_grid = if use_4x4 { 0.25 } else if use_2x2 { 0.5 } else { 1.0 }
            let sub_px_x = max(px_x * inv_grid, 0.00001)
            let sub_px_y = max(px_y * inv_grid, 0.00001)

            var alpha_sum = 0.0
            if self.web_parallel_grid(dsdx, dsdy, grid) {
                let inv_px = vec2(1.0 / sub_px_x, 1.0 / sub_px_y)
                let offset = vec4(0.5, 1.5, 2.5, 3.5) * inv_grid - vec4(0.5)
                let x = vec4(sample.x) + dsdx.x * offset
                let y = vec4(sample.y) + dsdy.y * offset
                alpha_sum = self.web_grid_sum(x, y, inv_px, grid)
            } else {
                var sample_index = 0.0
                loop {
                    if sample_index >= grid * grid { break }
                    let row = floor(sample_index * inv_grid)
                    let col = sample_index - row * grid
                    let u_off = (col + 0.5) * inv_grid - 0.5
                    let v_off = (row + 0.5) * inv_grid - 0.5
                    let offset = dsdx * u_off + dsdy * v_off
                    alpha_sum = alpha_sum + self.alpha_at(sample + offset, sub_px_x, sub_px_y)
                    sample_index = sample_index + 1.0
                }
            }

            let alpha_base = clamp(alpha_sum * inv_grid * inv_grid, 0.0, 1.0)
            if alpha_base <= 0.0 {
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            let color = self.get_color()
            var alpha = alpha_base
            if alpha_base < 1.0 {
                let luma = clamp(dot(color.rgb, vec3(0.2126, 0.7152, 0.0722)), 0.0, 1.0)
                let a_dark = 1.0 - pow(1.0 - alpha_base, 1.0 / 1.4)
                let a_light = pow(alpha_base, 1.0 / 1.8)
                alpha = clamp(mix(a_dark, a_light, luma), 0.0, 1.0)
            }
            return vec4(color.rgb * color.a * alpha, color.a * alpha)
        }

        // An atlas glyph, its texture derivatives taken before any branch.
        sample_web_atlas_pixel: fn(dtdx: vec2, dtdy: vec2) -> vec4 {
            if self.texture_index < -1.5 {
                let c = self.get_color()
                return self.native_coverage(self.t.xy, c) * vec4(c.rgb * c.a, c.a)
            }
            if self.texture_index < -0.5 {
                return self.color_texture.sample(vec2(0.5, 0.5) / self.color_texture.size())
            }
            if self.texture_index < 0.5 {
                let dxt = length(dtdx)
                let dyt = length(dtdy)
                let c = self.get_color()
                let tex_size = self.grayscale_texture.size()
                let scale = (dxt + dyt) * tex_size.x * 0.5
                let half_texel = vec2(0.5 / tex_size.x, 0.5 / tex_size.y)
                let p = clamp(self.t.xy, self.t_min + half_texel, self.t_max - half_texel)
                let s = self.sdf(scale, p, c)
                return s * vec4(c.rgb * c.a, c.a)
            } else if self.texture_index < 1.5 {
                let tex_size = self.color_texture.size()
                let half_texel = vec2(0.5 / tex_size.x, 0.5 / tex_size.y)
                let p = clamp(self.t.xy, self.t_min + half_texel, self.t_max - half_texel)
                let c = self.filter_color(self.color_texture.sample(p))
                return vec4(c.rgb * c.a, c.a) * self.bitmap_opacity
            } else {
                let dxt = length(dtdx)
                let dyt = length(dtdy)
                let c = self.get_color()
                let tex_size = self.msdf_texture.size()
                let scale = (dxt + dyt) * tex_size.x * 0.5
                let half_texel = vec2(0.5 / tex_size.x, 0.5 / tex_size.y)
                let p = clamp(self.t.xy, self.t_min + half_texel, self.t_max - half_texel)
                let s = self.msdf(scale, p, c)
                return s * vec4(c.rgb * c.a, c.a)
            }
        }

        outline_pixel: fn() -> vec4 {
            let dsdx = dFdx(self.pos)
            let dsdy = dFdy(self.pos)
            let dtdx = dFdx(self.t)
            let dtdy = dFdy(self.t)
            if self.outside_clip(self.world_px) { discard() }
            // A control's overflow clip is in the glyph run's own scaled coordinate system.
            if self.run_clip.z >= self.run_clip.x {
                if self.run_px.x < self.run_clip.x || self.run_px.x >= self.run_clip.z ||
                    self.run_px.y < self.run_clip.y || self.run_px.y >= self.run_clip.w { discard() }
            }
            let mask = self.rounded_cover(self.world_px - (self.rect_pos - self.run_offset))
            if mask <= 0.0 { discard() }
            if self.texture_index > 2.5 {
                return self.sample_web_slug_pixel(dsdx, dsdy) * mask
            }
            return self.sample_web_atlas_pixel(dtdx, dtdy) * mask
        }
    }

    // An upright run at its own scale, on a GPU whose text is all atlas glyphs. It carries the
    // instances of `DrawWebText`, which lays both out.
    mod.draw.DrawWebTextPlain = set_type_default() do #(DrawWebTextPlain::script_shader(vm)){
        force_slug: false
        vertex: fn() {
            var glyph = vec3(self.rect_pos, 0.0)
            if self.texture_index < -1.5 { glyph = self.glyph_position(max(self.draw_pass.dpi_factor, 0.0001)) }
            let lo = max(self.draw_clip.xy, self.draw_list.view_clip.xy - self.draw_list.view_shift)
            let hi = min(self.draw_clip.zw, self.draw_list.view_clip.zw - self.draw_list.view_shift)
            let p = clamp(glyph.xy + self.geom.pos * self.rect_size, lo, hi)
            self.pos = (p - glyph.xy) / self.rect_size
            self.set_phase_uvs(self.pos, glyph.z)
            let shifted = p + self.draw_list.view_shift
            self.world = self.draw_list.view_transform * vec4(shifted.x, shifted.y, self.glyph_depth + self.draw_call.zbias, 1.0)
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
        }
        ..mod.draw.DrawText
    }

    set_type_default() do #(DrawWebSvg::script_shader(vm)){
        ..mod.draw.DrawSvg
        filter_color: mod.draw.DrawWebTexture.filter_color
        rrect: mod.draw.DrawWebBox.rrect
        rounded_cover: mod.draw.DrawWebBox.rounded_cover
        svg_pixel: mod.draw.DrawVector.pixel
        bg_rect: uniform(vec4(0.0))
        bg_radii: uniform(vec4(0.0))
        // The size of the SVG viewport in the sample plane. A document clips what its
        // geometry draws outside its viewport, as an image does at its edges.
        view_size: uniform(vec2(0.0))
        edge_cover: mod.draw.DrawWebBox.edge_cover
        cover: fn(d: float) -> float { return self.edge_cover(d, self.svg_xf_abcd) }
        pixel: fn() {
            var mask = self.rounded_cover(self.v_world - self.draw_list.view_shift)
            if self.view_size.x > 0.0 {
                let half = self.view_size * 0.5
                mask = mask * self.cover(self.rrect(self.svg_sample_px - half, half, vec4(0.0)))
            }
            if self.bg_rect.z > 0.0 {
                let half = self.bg_rect.zw * 0.5
                let d = self.rrect(self.svg_sample_px - self.bg_rect.xy - half, half, self.bg_radii)
                mask = mask * self.cover(d)
            }
            if mask <= 0.0 { discard() }
            return self.svg_pixel() * mask
        }
        get_color: fn() {
            let base = self.eval_gradient()
            if self.color.x >= 0.0 {
                return Pal.premul(self.filter_color(vec4(self.color.rgb, self.color.a * base.a))) * self.opacity
            }
            if self.filter_enabled < 0.5 { return base * self.opacity }
            var rgb = vec3(0.0)
            if base.a > 0.0 { rgb = base.rgb / base.a }
            return Pal.premul(self.filter_color(vec4(rgb, base.a))) * self.opacity
        }
        svg_xf_abcd: uniform(vec4(1.0, 0.0, 0.0, 1.0))
        svg_xf_txty: uniform(vec2(0.0, 0.0))
        clip_rect: uniform(vec4(0.0))
        clip_radii: uniform(vec4(0.0))
        filter_enabled: uniform(0.0)
        filter_r: uniform(vec4(0.0))
        filter_g: uniform(vec4(0.0))
        filter_b: uniform(vec4(0.0))
        filter_a: uniform(vec4(0.0))
        filter_bias: uniform(vec4(0.0))
        // Gradient distances stay in the SVG plane, including for anisotropic/skewed maps.
        svg_sample_px: varying(vec2f)
        transform_svg_point: fn(p: vec2) -> vec2 {
            return self.svg_xf_abcd.xy * p.x + self.svg_xf_abcd.zw * p.y + self.svg_xf_txty
        }
        vertex: fn() {
            let pos = vec2(self.geom.x, self.geom.y) * self.svg_scale + self.svg_offset
            let mapped = self.transform_svg_point(pos) + self.rect_pos
            self.svg_sample_px = pos
            self.v_world = mapped + self.draw_list.view_shift
            self.v_tcoord = unpack2f16(self.geom.uv)
            self.v_color = unpack4u8(self.geom.color)
            self.v_stroke_mult = self.geom.stroke_mult
            self.v_stroke_dist = self.geom.stroke_dist
            let kind = unpack2f16(self.geom.p0s)
            let p12 = unpack2f16(self.geom.p12)
            let p3c = unpack2f16(self.geom.p3c)
            self.v_shape_id = kind.y
            self.v_param0 = kind.x
            self.v_param5 = self.geom.param5
            let p0 = p12 * self.svg_scale + self.svg_offset
            self.v_param1 = p0.x
            self.v_param2 = p0.y
            let p1 = vec2(p3c.x, self.geom.param4) * self.svg_scale
            if kind.x > 1.5 {
                self.v_param3 = p1.x
                self.v_param4 = p1.y
            } else {
                self.v_param3 = p1.x + self.svg_offset.x
                self.v_param4 = p1.y + self.svg_offset.y
            }
            let world = self.draw_list.view_transform * vec4(self.v_world.x, self.v_world.y,
                self.draw_depth + self.draw_call.zbias + self.geom.zbias, 1.0)
            self.v_world_clip = world
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * world)
        }
        // Recover SVG content-space coordinates from `svg_sample_px` so DrawWebSvg inherits
        // DrawVector's 260-texel f32 metadata `eval_gradient` (SpreadMethod, radial focal points,
        // M_bbox * M_gradTransform, gradient alpha, >65k coords) under arbitrary CSS transforms.
        grad_eval_pos: fn() -> vec2 {
            var sx = 1.0
            if abs(self.svg_scale.x) > 0.000001 { sx = self.svg_scale.x }
            var sy = 1.0
            if abs(self.svg_scale.y) > 0.000001 { sy = self.svg_scale.y }
            return (self.svg_sample_px - self.svg_offset) / vec2(sx, sy)
        }
    }

}

/// See the module comment. The fields after `draw_super` are the shader's instance data, in this
/// order; several are shared between modes, which never use them together.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebBox {
    /// While set, draws draw nothing: each is noted here instead.
    #[rust]
    pub probe: Option<BoxProbe>,
    #[deref]
    pub draw_super: DrawQuad,
    #[live] pub xf_abcd: Vec4f,
    #[live] pub xf_txty_aa: Vec4f,
    /// The box inside the quad: x, y, width, height.
    #[live]
    pub box_rect: Vec4f,
    /// Shadows: the rectangle that is blurred. Gradients: the window of `t` this instance draws.
    #[live]
    pub aux_rect: Vec4f,
    /// Corner radii of the box: top-left, top-right, bottom-right, bottom-left.
    #[live]
    pub radii: Vec4f,
    /// Fill and shadow colour; gradient stop 0; top border colour.
    #[live]
    pub color0: Vec4f,
    /// Gradient stop 1; right border colour.
    #[live]
    pub color1: Vec4f,
    /// Gradient stop 2; bottom border colour.
    #[live]
    pub color2: Vec4f,
    /// Gradient stop 3; left border colour.
    #[live]
    pub color3: Vec4f,
    /// Gradient stop offsets; border widths (top, right, bottom, left).
    #[live]
    pub vec_a: Vec4f,
    /// Gradient geometry (axis/length, centre/radii or centre/turn); border styles per side.
    #[live]
    pub vec_b: Vec4f,
    /// Mode, then shadow sigma, corner radius and whether it has no blur, or wave thickness and period.
    #[live]
    pub params: Vec4f,
    /// A rounded clip inside the quad (x, y, width, height); none when its width is 0.
    #[live]
    pub clip_rect: Vec4f,
    #[live]
    pub clip_radii: Vec4f,
    /// Origin relative to the painted box, then tile width and height.
    #[live] pub gradient_tile: Vec4f,
}

/// What the boxes of an item would draw (see `crate::draw_order`).
#[derive(Default)]
pub struct BoxProbe {
    /// The bounds of their quads in the pass's layout pixels.
    pub ink: Option<wt::Rect>,
    /// The boxes themselves, while a light shader can draw every one of them. `None` when one
    /// needs `DrawWebBox`, or when nobody asks.
    pub light: Option<Vec<LightBox>>,
}

/// A box for `DrawWebSolid`, `DrawWebSolidOpaque` or `DrawWebRoundedFill`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LightBox {
    /// In the pass's layout pixels. A box without radii has its edges on device pixels.
    pub rect: wt::Rect,
    /// In device pixels.
    pub radii: Vec4f,
    /// Premultiplied.
    pub color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebSolid {
    #[deref] pub draw_super: DrawQuad,
    /// Premultiplied.
    #[live] pub color: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebSolidOpaque {
    #[deref] pub draw_super: DrawWebSolid,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebRoundedFill {
    #[deref] pub draw_super: DrawQuad,
    /// Premultiplied.
    #[live] pub color: Vec4f,
    /// In device pixels: top-left, top-right, bottom-right, bottom-left.
    #[live] pub radii: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebImagePlain {
    #[deref] pub draw_super: DrawQuad,
    #[live(1.0)] pub opacity: f32,
    /// 1 when the texture's rows run from the bottom.
    #[live] pub flip_y: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebTexture {
    #[deref] pub draw_super: DrawQuad,
    #[live] pub xf_abcd: Vec4f,
    #[live] pub xf_txty_op: Vec4f,
    #[live] pub tile: Vec4f,
    #[live] pub pitch: Vec2f,
    #[live] pub src_size: Vec2f,
    #[live] pub src_premul: f32,
    /// 1 when the texture's rows run from the bottom (a presented WebGL/WebGPU canvas frame).
    #[live] pub flip_y: f32,
    /// 1 when a pixel takes the texel it falls in (`image-rendering: pixelated`).
    #[live] pub nearest: f32,
    #[live] pub radii: Vec4f,
    #[live] pub box_rect: Vec4f,
    #[live] pub clip_rect: Vec4f,
    #[live] pub clip_radii: Vec4f,
    #[live] pub filter_enabled: f32,
    #[live] pub filter_r: Vec4f,
    #[live] pub filter_g: Vec4f,
    #[live] pub filter_b: Vec4f,
    #[live] pub filter_a: Vec4f,
    #[live] pub filter_bias: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebText {
    /// Origin used for layout and ink bounds before parent alignment.
    #[rust] pub xf_anchor: Vec2f,
    #[deref] pub draw_super: DrawText,
    #[live] pub xf_abcd: Vec4f,
    #[live] pub run_offset: Vec2f,
    #[live] pub run_clip: Vec4f,
    /// A rounded clip relative to the run anchor in viewport pixels; none when its width is 0.
    #[live] pub clip_rect: Vec4f,
    #[live] pub clip_radii: Vec4f,
    #[live(1.0)] pub bitmap_opacity: f32,
    #[live] pub filter_enabled: f32,
    #[live] pub filter_r: Vec4f,
    #[live] pub filter_g: Vec4f,
    #[live] pub filter_b: Vec4f,
    #[live] pub filter_a: Vec4f,
    #[live] pub filter_bias: Vec4f,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebTextPlain {
    #[deref] pub draw_super: DrawWebText,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawWebSvg {
    #[deref] pub draw_super: DrawSvg,
}

// These three shaders apply the same rows to colours sampled on the GPU.
macro_rules! impl_color_filter {
    ($draw:ty) => {
        impl $draw {
            pub(crate) fn set_filter(&mut self, matrix: Option<&crate::affine::ColorMatrix>) {
                self.filter_enabled = if matrix.is_some() { 1.0 } else { 0.0 };
                if let Some(matrix) = matrix {
                    [self.filter_r, self.filter_g, self.filter_b, self.filter_a, self.filter_bias] = matrix.shader_rows();
                }
            }
        }
    };
}

impl_color_filter!(DrawWebTexture);
impl_color_filter!(DrawWebText);

impl DrawWebSvg {
    pub(crate) fn set_effects(&mut self, cx: &Cx, matrix: Option<&crate::affine::ColorMatrix>, clip: Option<RoundedClip>) {
        self.draw_vars.set_uniform(cx, id!(filter_enabled), &[if matrix.is_some() { 1.0 } else { 0.0 }]);
        let mut set = |id, v: Vec4f| self.draw_vars.set_uniform(cx, id, &[v.x, v.y, v.z, v.w]);
        if let Some(matrix) = matrix {
            let ids = [id!(filter_r), id!(filter_g), id!(filter_b), id!(filter_a), id!(filter_bias)];
            for (id, row) in ids.into_iter().zip(matrix.shader_rows()) { set(id, row); }
        }
        let (rect, radii) = clip_vectors(clip);
        set(id!(clip_rect), rect);
        set(id!(clip_radii), radii);
    }

    pub fn set_transform(&mut self, cx: &Cx, abcd: Vec4f, txty: Vec2f) {
        self.draw_vars.set_uniform(cx, id!(svg_xf_abcd), &[abcd.x, abcd.y, abcd.z, abcd.w]);
        self.draw_vars.set_uniform(cx, id!(svg_xf_txty), &[txty.x, txty.y]);
    }
}

/// A rounded clip in the same coordinates as the rectangles drawn under it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoundedClip {
    pub rect: wt::Rect,
    pub radii: wt::BorderRadii,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::affine::ColorMatrix;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};

    #[test]
    fn texture_and_svg_bind_straight_rgba_rows_and_bias() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            let (mut texture, mut svg) = cx.with_vm(|vm| (
                DrawWebTexture::script_new_with_default(vm), DrawWebSvg::script_new_with_default(vm),
            ));
            let matrix = ColorMatrix(std::array::from_fn(|i| i as f32));
            texture.set_filter(Some(&matrix));
            svg.set_effects(&cx, Some(&matrix), None);
            texture.draw_vars.ensure_compiled(&mut cx);
            svg.draw_vars.ensure_compiled(&mut cx);
            let mapping = &cx.draw_shaders[texture.draw_vars.draw_shader_id.expect("texture shader").index].mapping;
            let instance = texture.draw_vars.as_slice();
            for (id, values) in [
                (id!(filter_r), [0., 1., 2., 3.]), (id!(filter_g), [5., 6., 7., 8.]),
                (id!(filter_b), [10., 11., 12., 13.]), (id!(filter_a), [15., 16., 17., 18.]),
                (id!(filter_bias), [4., 9., 14., 19.]),
            ] {
                let input = mapping.instances.find(id).expect("texture filter instance");
                assert_eq!(&instance[input.offset..input.offset + 4], &values);
                let (offset, slots) = svg.draw_vars.uniform_range(&cx, id).expect("SVG filter uniform");
                assert!(offset >= 6, "SVG mesh transforms must preserve the filter");
                assert_eq!(&svg.draw_vars.dyn_uniforms[offset..offset + slots], &values);
            }
            texture.set_filter(None);
            svg.set_effects(&cx, None, None);
            assert_eq!(texture.filter_enabled, 0.0);
            let (enabled, _) = svg.draw_vars.uniform_range(&cx, id!(filter_enabled)).unwrap();
            assert_eq!(svg.draw_vars.dyn_uniforms[enabled], 0.0);
            for (draw, path) in [(&texture.draw_vars, "sample_tile"), (&svg.draw_vars, "bg_rect")] {
                let id = draw.draw_shader_id.expect("filtered shader");
                cx.with_vm(|vm| {
                    let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                    for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                        let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                        let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                        assert!(!source.starts_with("ERRORS:") && source.contains("filter_color"), "{backend}: {source}");
                        assert!(source.contains(path), "{backend} is missing {path}");
                    }
                });
            }
        });
    }

    #[test]
    fn compile_draw_web_text_shader_all_gfxlean_backends() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            web_text_compiles(&mut cx, true);
        });
    }

    /// On a GPU that prefers SDF text the program has no outlines in it, and nothing asks for one.
    #[test]
    fn web_text_leaves_outlines_out_where_sdf_text_is_preferred() {
        use makepad_widgets::makepad_platform::makepad_hal::{backend_id, info_flags, HalInfo};
        on_test_cx(|| {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.hal_attach_session(HalInfo { backend: backend_id::MALI, flags: info_flags::PREFER_SDF_TEXT, ..Default::default() });
            cx.with_vm(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
            });
            web_text_compiles(&mut cx, false);
        });
    }

    /// Plain items take the light shaders, which all backends compile, in as few calls and in the
    /// same order as they paint over each other.
    #[test]
    fn light_shaders_draw_the_plain_items_of_a_small_gpu() {
        use makepad_widgets::makepad_draw::cx_draw::CxDraw;
        use makepad_widgets::makepad_platform::makepad_hal::{backend_id, info_flags, HalInfo};
        use wt::{BorderRadii, Color, DisplayItem::*, Rect as R};
        on_test_cx(|| {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.hal_attach_session(HalInfo { backend: backend_id::MALI, flags: info_flags::PREFER_SDF_TEXT, ..Default::default() });
            cx.init_cx_os();
            let mut p = cx.with_vm(|vm| {
                makepad_widgets::script_mod(vm);
                crate::script_mod(vm);
                crate::DisplayListPainter::script_new_with_default(vm)
            });
            let ids = [&mut p.draw_solid_opaque.draw_vars, &mut p.draw_solid.draw_vars, &mut p.draw_rounded.draw_vars,
                &mut p.draw_text_plain.draw_vars, &mut p.draw_box.draw_vars, &mut p.draw_image_plain.draw_vars,
                &mut p.draw_video_plain.draw_vars, &mut p.draw_layer_plain.draw_vars, &mut p.draw_layer_opaque.draw_vars].map(|vars| {
                vars.ensure_compiled(&mut cx);
                vars.draw_shader_id.expect("shader")
            });
            for id in ids {
                cx.with_vm(|vm| {
                    let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                    for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                        let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                        let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                        assert!(!source.starts_with("ERRORS:"), "{backend}: {source}");
                    }
                });
            }

            let fill = |rect, color, radius| FillRect { rect, color, radii: BorderRadii::all(radius) };
            let page = R::new(0., 0., 240., 160.);
            let mut list = wt::DisplayList { viewport: wt::Size::new(240., 160.), background: Color::TRANSPARENT, ..Default::default() };
            list.push(fill(page, Color::WHITE, 0.));
            list.push(fill(R::new(20., 20., 40., 40.), Color::rgba(0, 0, 0, 128), 0.));
            list.push(fill(R::new(80., 20., 40., 40.), Color::BLACK, 8.));
            list.push_text_run(wt::Point::new(20., 100.), 100., "go", &wt::FontSpec::default(), Color::BLACK, Default::default());
            // Clear of all the ink since, its four sides join the page's own fill.
            list.push(wt::BorderData { rect: R::new(140., 20., 40., 40.), widths: wt::EdgeSizes::from_sides([1.; 4]),
                colors: [Color::BLACK; 4], styles: [wt::BorderStyle::Solid; 4], radii: BorderRadii::ZERO });
            // No light shader blurs.
            list.push(wt::BoxShadowData { rect: R::new(90., 30., 40., 40.), offset: wt::Point::ZERO, blur: 8., spread: 0.,
                color: Color::BLACK, radii: BorderRadii::ZERO, inset: false });
            let mut store = crate::WebResourceStore::new();
            let pass = DrawPass::new(&mut cx);
            pass.set_size(&mut cx, dvec2(240., 160.));
            let mut draws = DrawList2d::new(&mut cx);
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, Some(1.));
            draws.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(dvec2(240., 160.), Layout::flow_down());
            p.paint(&mut cx2d, dvec2(0., 0.), &list, &mut store);
            cx2d.end_pass_sized_turtle();
            draws.end(&mut cx2d);
            cx2d.end_pass(&pass);
            drop(cx2d);
            drop(draw);
            let items = &cx.draw_lists[draws.draw_list_id()].draw_items;
            let calls: Vec<_> = (0..items.len()).filter_map(|i| {
                let call = items[i].kind.draw_call()?;
                Some((call.draw_shader_id, items[i].instances.as_ref().map_or(0, |b| b.len()) / call.total_instance_slots.max(1)))
            }).collect();
            assert_eq!(calls, [(ids[0], 5), (ids[1], 1), (ids[2], 1), (ids[3], 2), (ids[4], 1)]);
        });
    }

    fn web_text_compiles(cx: &mut Cx, outlines: bool) {
        let mut text = cx.with_vm(DrawWebText::script_new_with_default);
        assert_eq!(text.force_slug, outlines);
        text.draw_vars.ensure_compiled(cx);
        let id = text.draw_vars.draw_shader_id.expect("web text shader");
        cx.with_vm(|vm| {
            let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
            for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                assert!(!source.starts_with("ERRORS:"), "{backend}: {source}");
                // Native coverage images: one shared path without outlines, a function of their own with them.
                let coverage = if outlines { "native_coverage" } else { "sample_text_pixel" };
                assert!(source.contains(coverage), "{backend} is missing {coverage}");
                for path in ["sample_web_slug_pixel", "sample_web_atlas_pixel", "alpha_at", "web_grid_sum"] {
                    assert_eq!(source.contains(path), outlines, "{path} on {backend}");
                }
            }
        });
    }
}
