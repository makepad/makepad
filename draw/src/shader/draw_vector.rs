pub use crate::vector::gradient::push_pick_run;
pub use crate::vector::FeatherSide;
use crate::vector::{
    bands::BandScratch,
    feather::{append_feather_shape, FeatherOptions},
    gradient::{
        append_shadow_quad, encode_gradient_row, paint_to_vertex_params, upload_feather_texture,
        upload_gradient_texture, GpuGradientMeta,
    },
};
use crate::{cx_2d::*, draw_list_2d::ManyInstances, makepad_platform::*, turtle::*, vector::*};

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom

    mod.draw.DrawVector = mod.std.set_type_default() do #(DrawVector::script_shader(vm)){
        ..mod.glyph_coverage.Feather

        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.VectorVertexPacked, geom.VectorGeomPacked)
        // Keep these slots in order for every shader extending DrawVector:
        // 0 = gradients, 1 = feather curves, 2 = feather bands.
        gradient_texture: texture_2d(float)
        feather_curve_texture: texture_2d(float)
        feather_band_texture: texture_2d(float)

        v_tcoord: varying(vec2f)
        v_world: varying(vec2f)
        v_world_clip: varying(vec4f)
        v_color: varying(vec4f)
        v_stroke_mult: varying(float)
        v_stroke_dist: varying(float)
        v_shape_id: varying(float)
        v_param0: varying(float)
        v_param1: varying(float)
        v_param2: varying(float)
        v_param3: varying(float)
        v_param4: varying(float)
        v_param5: varying(float)

        vertex: fn() {
            // Paths hold window positions; rect_pos is how far an alignment moved
            // what contains them after they were drawn.
            let pos = vec2(self.geom.x, self.geom.y) + self.rect_pos;
            // uv.y <= 1 is cap coverage; round-cap carriers use
            // uv.y = 1 + cap_axis, where cap_axis runs 0..1 from centre to tip.
            let g_uv = unpack2f16(self.geom.uv)
            let g_color = unpack4u8(self.geom.color)
            let g_p0s = unpack2f16(self.geom.p0s)
            let g_p12 = unpack2f16(self.geom.p12)
            let g_p3c = unpack2f16(self.geom.p3c)
            self.v_tcoord = g_uv;
            self.v_color = g_color;
            self.v_stroke_mult = self.geom.stroke_mult;
            self.v_stroke_dist = self.geom.stroke_dist;
            self.v_shape_id = g_p0s.y;
            self.v_param0 = g_p0s.x;
            self.v_param1 = g_p12.x;
            self.v_param2 = g_p12.y;
            self.v_param3 = g_p3c.x;
            self.v_param4 = self.geom.param4;
            self.v_param5 = self.geom.param5;
            if self.geom.stroke_mult < -0.5 && self.geom.stroke_mult > -1.5 {
                self.v_param0 = g_p0s.x + self.rect_pos.x;
                self.v_param1 = g_p12.x + self.rect_pos.y;
            } else if g_p0s.x > 0.5 {
                self.v_param1 = g_p12.x + self.rect_pos.x;
                self.v_param2 = g_p12.y + self.rect_pos.y;
                if g_p0s.x < 1.5 {
                    self.v_param3 = g_p3c.x + self.rect_pos.x;
                    self.v_param4 = self.geom.param4 + self.rect_pos.y;
                }
            }
            let shifted = pos + self.draw_list.view_shift;
            self.v_world = shifted;

            // Early clip rejection in local space.
            let cr = unpack2f16(self.geom.p3c).y;
            let is_shadow = self.geom.stroke_mult < -0.5;
            if cr > 0.0 && !is_shadow {
                let clip = vec4(
                    max(self.draw_clip.x, self.draw_list.view_clip.x - self.draw_list.view_shift.x),
                    max(self.draw_clip.y, self.draw_list.view_clip.y - self.draw_list.view_shift.y),
                    min(self.draw_clip.z, self.draw_list.view_clip.z - self.draw_list.view_shift.x),
                    min(self.draw_clip.w, self.draw_list.view_clip.w - self.draw_list.view_shift.y)
                );
                if pos.x + cr < clip.x || pos.y + cr < clip.y
                    || pos.x - cr > clip.z || pos.y - cr > clip.w {
                    self.vertex_pos = vec4(2.0, 2.0, 2.0, 1.0);
                    return
                }
            }

            let world = self.draw_list.view_transform * vec4(
                shifted.x
                shifted.y
                self.draw_depth + self.draw_call.zbias + self.geom.zbias
                1.
            );
            self.v_world_clip = world;
            self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * world)
        }

        fragment: fn(){
            self.fb0 = depth_clip(self.v_world_clip, self.pixel(), self.depth_clip)
        }

        // --- Shadow utilities ---

        blur_step: fn(x: float, blur: float) -> float {
            return self.feather_cover(x, blur, 0.0)
        }

        blur_box: fn(x: float, half_size: float, blur: float) -> float {
            return self.blur_step(x + half_size, blur) - self.blur_step(x - half_size, blur)
        }

        shadow_rounded_rect: fn(p: vec2, half_ext: vec2, corner: float, blur: float) -> float {
            let q = abs(p) - half_ext + vec2(corner, corner);
            let d = min(max(q.x, q.y), 0.0) + length(max(q, vec2(0.0, 0.0))) - corner;
            let px_size = max(max(length(dFdx(p)), length(dFdy(p))), 0.000001);
            return self.feather_cover(-d / px_size, blur / px_size, 0.0)
        }

        // --- Utility functions (use these in get_color / get_stroke_mask) ---

        is_fill: fn() -> float {
            if self.v_stroke_mult < -1.5 {
                let style = self.fetch_band_texel(floor(self.v_stroke_dist + 0.5) + 2.0);
                if style.w < 0.0 { return 1.0 }
                return 0.0
            }
            if self.v_stroke_mult > 1e5 { return 1.0 }
            return 0.0
        }

        dash: fn(on_px: float, off_px: float) -> float {
            let total = on_px + off_px;
            let phase = modf(self.v_stroke_dist, total);
            let fw = length(vec2(dFdx(self.v_stroke_dist), dFdy(self.v_stroke_dist)));
            return clamp((on_px - phase) / max(fw, 0.001), 0.0, 1.0)
                * clamp(phase / max(fw, 0.001), 0.0, 1.0)
        }

        dots: fn(spacing: float) -> float {
            let phase = modf(self.v_stroke_dist, spacing);
            let fw = length(vec2(dFdx(self.v_stroke_dist), dFdy(self.v_stroke_dist)));
            let mid = spacing * 0.5;
            return 1.0 - clamp((mid - abs(phase - mid)) / max(fw, 0.001), 0.0, 1.0)
        }

        // --- Gradient sampling & evaluation ---

        fetch_grad_texel: fn(col: float, v: float) -> vec4 {
            let tex_size = self.gradient_texture.size();
            return self.gradient_texture.sample_nearest(vec2((col + 0.5) / tex_size.x, v))
        }

        // Smooth 2-tap manual interpolation over the 256-texel RGBA32F ramp (columns 0..255).
        // Works on all GPUs where 32-bit float textures only support nearest sampling, and
        // never bleeds into the trailing metadata texels (columns 256..259).
        sample_gradient_at: fn(t: float, row_v: float) -> vec4 {
            let tex_size = self.gradient_texture.size();
            let half_v = 0.5 / tex_size.y;
            let v = clamp(row_v, half_v, 1.0 - half_v);
            let tc = clamp(t, 0.0, 1.0) * 255.0;
            let i0 = floor(tc);
            let i1 = min(i0 + 1.0, 255.0);
            let f = tc - i0;
            let c0 = self.gradient_texture.sample_nearest(vec2((i0 + 0.5) / tex_size.x, v));
            let c1 = self.gradient_texture.sample_nearest(vec2((i1 + 0.5) / tex_size.x, v));
            return mix(c0, c1, f)
        }

        sample_gradient: fn(t: float) -> vec4 {
            let row_v = self.v_param5;
            if row_v > 0.0001 {
                return self.sample_gradient_at(t, row_v)
            }
            return self.v_color
        }

        // SVG SpreadMethod: 0=Pad, 1=Repeat, 2=Reflect (handles negative t cleanly).
        apply_spread: fn(t: float, spread: float) -> float {
            if spread > 1.5 {
                let m = t - 2.0 * floor(t * 0.5);
                if m > 1.0 { return 2.0 - m }
                return m
            }
            if spread > 0.5 {
                return t - floor(t)
            }
            return clamp(t, 0.0, 1.0)
        }

        // Position in path/content coordinates for f32 metadata gradient evaluation.
        // Extending shaders that transform vertices (like DrawSvg) override this hook.
        grad_eval_pos: fn() -> vec2 {
            return self.v_world - self.draw_list.view_shift - self.rect_pos
        }

        eval_gradient: fn() {
            let grad_type = self.v_param0;
            if grad_type < 0.5 { return self.v_color }
            let row_v = self.v_param5;
            if row_v > 0.0001 {
                let tex_size = self.gradient_texture.size();
                let half_v = 0.5 / tex_size.y;
                let v = clamp(row_v, half_v, 1.0 - half_v);
                let m3 = self.fetch_grad_texel(259.0, v);
                if m3.x > 0.5 {
                    let m0 = self.fetch_grad_texel(256.0, v);
                    let m1 = self.fetch_grad_texel(257.0, v);
                    let m2 = self.fetch_grad_texel(258.0, v);
                    let q = self.grad_eval_pos() - m1.xy;
                    let alpha = m1.w;
                    if m3.x > 1.5 {
                        // Exact SVG 2 two-circle radial gradient in normalized gradient space
                        let r = m2.x;
                        let fr = m2.y;
                        if r <= 0.000001 && fr <= 0.000001 {
                            return self.sample_gradient_at(1.0, v) * alpha
                        }
                        let gp = vec2(m0.x * q.x + m0.z * q.y, m0.y * q.x + m0.w * q.y);
                        let f = m2.zw;
                        let dc = vec2(-f.x, -f.y);
                        let dp = gp - f;
                        let dr = r - fr;
                        let qa = dot(dc, dc) - dr * dr;
                        let qb = dot(dp, dc) + fr * dr;
                        let qc = dot(dp, dp) - fr * fr;
                        var t = 0.0;
                        var valid = 0.0;
                        if abs(qa) < 0.0000001 {
                            if abs(qb) > 0.0000001 {
                                let lin_t = qc / (2.0 * qb);
                                if fr + lin_t * dr >= -0.00001 {
                                    t = lin_t;
                                    valid = 1.0;
                                }
                            }
                        } else {
                            let disc = qb * qb - qa * qc;
                            if disc >= -0.000001 {
                                let sq = sqrt(max(disc, 0.0));
                                let t0 = (qb + sq) / qa;
                                let t1 = (qb - sq) / qa;
                                let v0 = fr + t0 * dr >= -0.00001;
                                let v1 = fr + t1 * dr >= -0.00001;
                                if v0 && v1 {
                                    t = max(t0, t1);
                                    valid = 1.0;
                                } else if v0 {
                                    t = t0;
                                    valid = 1.0;
                                } else if v1 {
                                    t = t1;
                                    valid = 1.0;
                                }
                            }
                        }
                        if valid < 0.5 {
                            return vec4(0.0, 0.0, 0.0, 0.0)
                        }
                        let st = self.apply_spread(t, m1.z);
                        return self.sample_gradient_at(st, v) * alpha
                    }
                    // Exact f32 linear gradient in normalized gradient space
                    let lt = self.apply_spread(m0.x * q.x + m0.z * q.y + m2.x, m1.z);
                    return self.sample_gradient_at(lt, v) * alpha
                }
            }
            // Legacy vertex-param gradient fallback (for add_gradient_row callers)
            if grad_type < 1.5 {
                let p0 = vec2(self.v_param1, self.v_param2);
                let p1 = vec2(self.v_param3, self.v_param4);
                let d = p1 - p0;
                let len2 = dot(d, d);
                var t = 0.0;
                if len2 > 0.000001 {
                    t = clamp(dot(self.v_world - p0, d) / len2, 0.0, 1.0)
                }
                return self.sample_gradient(t)
            }
            let center = vec2(self.v_param1, self.v_param2);
            let rx = self.v_param3;
            let ry = self.v_param4;
            let d = self.v_world - center;
            var t = 0.0;
            if rx > 0.000001 && ry > 0.000001 {
                t = clamp(length(vec2(d.x / rx, d.y / ry)), 0.0, 1.0)
            }
            return self.sample_gradient(t)
        }

        get_color: fn() {
            return self.eval_gradient()
        }

        get_stroke_mask: fn() {
            return 1.0
        }

        // --- Core pixel shader (usually don't override this) ---

        pixel: fn(){
            let local = self.v_world - self.draw_list.view_shift;
            let clip = vec4(
                max(self.draw_clip.x, self.draw_list.view_clip.x - self.draw_list.view_shift.x),
                max(self.draw_clip.y, self.draw_list.view_clip.y - self.draw_list.view_shift.y),
                min(self.draw_clip.z, self.draw_list.view_clip.z - self.draw_list.view_shift.x),
                min(self.draw_clip.w, self.draw_list.view_clip.w - self.draw_list.view_shift.y)
            );
            if local.x < clip.x || local.y < clip.y
                || local.x > clip.z || local.y > clip.w {
                discard()
            }
            if self.v_stroke_mult < -1.5 {
                let header = floor(self.v_stroke_dist + 0.5);
                let bounds = self.fetch_band_texel(header + 1.0);
                let style = self.fetch_band_texel(header + 2.0);
                let sample = mix(bounds.xy, bounds.zw, self.v_tcoord);
                let sd = self.band_signed_distance(sample, header).x;
                let px_size = max(max(length(dFdx(sample)), length(dFdy(sample))), 0.000001);
                let alpha = self.feather_cover(sd / px_size, style.x / px_size, style.y);
                let color = self.get_color();
                if alpha * color.w <= 0.004 { discard() }
                return color * alpha
            }
            if self.v_stroke_mult < -0.5 {
                let shadow_center = vec2(self.v_param0, self.v_param1);
                let shadow_half = vec2(self.v_param2, self.v_param3);
                let shadow_corner = self.v_param4;
                let shadow_blur = self.v_param5;
                let p = local - shadow_center;
                let alpha = self.shadow_rounded_rect(p, shadow_half, shadow_corner, shadow_blur);
                return self.v_color * alpha
            }
            let color = self.get_color();
            var alpha = 0.0;
            let cap = self.v_tcoord.y;
            let cap_axis = max(cap - 1.0, 0.0);
            let round_sd = 1.0 - length(vec2(self.v_tcoord.x * 2.0 - 1.0, cap_axis));
            let round_fw = length(vec2(dFdx(round_sd), dFdy(round_sd)));
            if cap > 1.0 {
                var eff_fw = 1.0 / max(self.v_stroke_mult, 0.001);
                if round_fw > 0.0001 {
                    eff_fw = round_fw;
                }
                alpha = clamp(round_sd / eff_fw, 0.0, 1.0)
                    * self.get_stroke_mask();
                if alpha * color.w <= 0.004 {
                    discard()
                }
            } else if self.v_stroke_mult > 1.5e6 {
                let sd = self.v_tcoord.x;
                let fw = length(vec2(dFdx(sd), dFdy(sd)));
                var eff_fw = 1.0;
                if fw > 0.0001 {
                    eff_fw = fw;
                }
                alpha = clamp(0.5 + sd / eff_fw, 0.0, 1.0);
                if alpha * color.w <= 0.004 {
                    discard()
                }
            } else if self.v_stroke_mult > 1e5 {
                let d = self.v_tcoord.x * 2.0;
                let fw = length(vec2(dFdx(d), dFdy(d)));
                var eff_fw = 1.0;
                if fw > 0.0001 {
                    eff_fw = fw;
                }
                alpha = clamp(d / eff_fw, 0.0, 1.0);
            } else {
                let sd = 1.0 - abs(self.v_tcoord.x * 2.0 - 1.0);
                let fw = length(vec2(dFdx(sd), dFdy(sd)));
                let cap_fw = length(vec2(dFdx(cap), dFdy(cap)));
                var eff_fw = 1.0 / max(self.v_stroke_mult, 0.001);
                if fw > 0.0001 {
                    eff_fw = fw;
                }
                var eff_cap_fw = 1.0;
                if cap_fw > 0.0001 {
                    eff_cap_fw = cap_fw;
                }
                let cap_alpha = smoothstep(0.0, eff_cap_fw, cap);
                alpha = clamp(sd / eff_fw, 0.0, 1.0)
                    * cap_alpha * self.get_stroke_mask();
            }
            return color * alpha
        }
    }
}

/// The curve/band pair belongs to a mesh, since its vertices carry header
/// offsets into these textures. Cached meshes retain their own pair.
#[derive(Clone, Debug, Default)]
pub struct FeatherTextures {
    curves: Option<Texture>,
    bands: Option<Texture>,
}

#[derive(Script, ScriptHook, Debug)]
#[repr(C)]
pub struct DrawVector {
    #[rust]
    pub many_instances: Option<ManyInstances>,
    #[rust]
    pub geometry_pool: Vec<Geometry>,
    #[rust]
    geometry_cursor: usize,
    #[rust]
    geometry_redraw_id: u64,
    #[rust]
    pub geometry: Option<GeometryId>,
    #[rust]
    geometry_slot: Option<usize>,
    #[rust]
    pub path: VectorPath,
    #[rust]
    pub tess: Tessellator,
    #[rust]
    tess_verts: Vec<VVertex>,
    #[rust]
    tess_indices: Vec<u32>,
    #[rust]
    pub acc_verts: Vec<f32>,
    #[rust]
    pub acc_indices: Vec<u32>,
    #[rust]
    pick_ranges: Vec<[u32; 2]>,
    #[rust]
    full: Option<GeometryFull>,
    #[rust]
    pub cur_paint: VectorPaint,
    #[rust]
    pub cur_feather: Option<(f32, FeatherSide)>,
    #[rust]
    pub cur_stroke_mult: f32,
    #[rust]
    pub cur_shape_id: f32,
    #[rust]
    pub cur_zbias: f32,
    #[rust]
    pub cur_gradient_row_v: f32,
    #[rust]
    pub cur_fill_aa: f32,
    #[rust]
    pub cur_stroke_aa: f32,
    #[rust]
    pub cur_tolerance: f32,
    #[rust]
    pub cur_effect_bbox: Option<[f32; 4]>,
    #[rust]
    pub cur_use_color: Option<(f32, f32, f32, f32)>,
    /// Gradient texture storage: `gradient_row_count` rows × `GRADIENT_TEX_WIDTH` (260) RGBA32F.
    #[rust]
    pub gradient_texture_data: Vec<f32>,
    #[rust]
    pub gradient_row_count: usize,
    #[rust]
    pub gradient_texture: Option<Texture>,
    #[rust]
    feather_curves: Vec<f32>,
    #[rust]
    feather_bands: Vec<f32>,
    #[rust]
    feather_band_scratch: BandScratch,
    #[rust]
    pub feather_textures: FeatherTextures,
    #[rust]
    feather_texture_pool: Vec<FeatherTextures>,
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub rect_pos: Vec2f,
    #[live]
    pub rect_size: Vec2f,
    #[live]
    pub draw_clip: Vec4f,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(0.0)]
    pub draw_depth: f32,
    #[live(0.0)]
    pub pad1: f32,
    #[live(0.0)]
    pub pad2: f32,
}

impl DrawVector {
    // Path building
    pub fn clear(&mut self) { self.path.clear(); }
    pub fn move_to(&mut self, x: f32, y: f32) { self.path.move_to(x, y); }
    pub fn line_to(&mut self, x: f32, y: f32) { self.path.line_to(x, y); }
    pub fn bezier_to(&mut self, cx1: f32, cy1: f32, cx2: f32, cy2: f32, x: f32, y: f32) {
        self.path.bezier_to(cx1, cy1, cx2, cy2, x, y);
    }
    pub fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) { self.path.quad_to(cx, cy, x, y); }
    pub fn close(&mut self) { self.path.close(); }
    pub fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) { self.path.rect(x, y, w, h); }
    pub fn rounded_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        self.path.rounded_rect(x, y, w, h, r);
    }
    pub fn circle(&mut self, cx: f32, cy: f32, r: f32) { self.path.circle(cx, cy, r); }
    pub fn ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32) { self.path.ellipse(cx, cy, rx, ry); }

    // Paint setters
    pub fn set_color(&mut self, r: f32, g: f32, b: f32, a: f32) {
        self.cur_paint = VectorPaint::solid(r, g, b, a);
    }
    pub fn set_color_hex(&mut self, hex: u32, alpha: f32) {
        self.cur_paint = VectorPaint::from_hex(hex, alpha);
    }
    pub fn set_paint(&mut self, paint: VectorPaint) { self.cur_paint = paint; }
    pub fn set_shape_id(&mut self, id: f32) { self.cur_shape_id = id; }
    pub fn set_pick_id(&mut self, id: u32) {
        push_pick_run(&mut self.pick_ranges, self.acc_indices.len() as u32, id);
    }
    pub fn set_feather(&mut self, sigma: f32, side: FeatherSide) {
        self.cur_feather = Some((sigma.max(0.0), side));
    }
    pub fn clear_feather(&mut self) { self.cur_feather = None; }

    /// Start accumulating a vector picture.
    pub fn begin(&mut self) {
        self.acc_verts.clear();
        self.acc_indices.clear();
        self.pick_ranges.clear();
        self.full = None;
        self.gradient_texture_data.clear();
        self.gradient_row_count = 0;
        self.feather_curves.clear();
        self.feather_bands.clear();
        self.clear_feather();
        self.cur_gradient_row_v = -1.0;
        self.cur_zbias = 0.0;
        self.cur_effect_bbox = None;
        self.cur_use_color = None;
    }

    /// Rasterize gradient stops into a 256-texel row (legacy vertex-param mode).
    /// Returns the row index converted into normalized texture V during `end()`.
    pub fn add_gradient_row(&mut self, stops: &[GradientStop]) -> f32 {
        let row = self.gradient_row_count;
        self.gradient_row_count += 1;
        encode_gradient_row(stops, None, &mut self.gradient_texture_data);
        row as f32
    }

    /// Rasterize gradient stops + exact `RGBA32F` geometry/spread/opacity metadata into a row.
    /// Returns the row index converted into normalized texture V during `end()`.
    pub fn add_gradient_entry(&mut self, stops: &[GradientStop], meta: GpuGradientMeta) -> f32 {
        let row = self.gradient_row_count;
        self.gradient_row_count += 1;
        encode_gradient_row(stops, Some(&meta), &mut self.gradient_texture_data);
        row as f32
    }

    /// Flattens `self.path` into `self.tess` once without clearing `self.path`, so callers can
    /// invoke both [`Self::fill_flattened`] and [`Self::stroke_flattened`] on the same contour.
    pub fn flatten_path(&mut self) {
        let tolerance = if self.cur_tolerance > 0.0 { self.cur_tolerance } else { 0.25 };
        self.tess.flatten(&self.path, tolerance);
    }

    /// Triangulates a fill from the contours already flattened into `self.tess`.
    pub fn fill_flattened(&mut self) {
        let aa = if self.cur_fill_aa > 0.0 { self.cur_fill_aa } else { 1.0 };
        self.fill_flattened_opts(LineJoin::Miter, 4.0, aa, false);
    }

    pub fn fill_flattened_opts(
        &mut self,
        join: LineJoin,
        miter_limit: f32,
        aa: f32,
        gpu_expand_fill: bool,
    ) {
        if self.cur_feather.is_some() {
            self.append_feather_from_tess(None, aa);
            return;
        }
        let mut tv = std::mem::take(&mut self.tess_verts);
        let mut ti = std::mem::take(&mut self.tess_indices);
        tessellate_flattened_fill(&mut self.tess, &mut tv, &mut ti, join, miter_limit, aa, gpu_expand_fill);
        self.cur_stroke_mult = 1e6;
        self.append_geometry(&tv, &ti);
        self.tess_verts = tv;
        self.tess_indices = ti;
    }

    /// Triangulates a stroke from the contours already flattened into `self.tess`.
    pub fn stroke_flattened(
        &mut self,
        stroke_width: f32,
        cap: LineCap,
        join: LineJoin,
        miter_limit: f32,
        aa: f32,
    ) {
        if self.cur_feather.is_some() {
            let aa = if self.cur_stroke_aa > 0.0 { self.cur_stroke_aa } else { aa };
            self.append_feather_from_tess(Some(stroke_width * 0.5), aa);
            return;
        }
        let mut tv = std::mem::take(&mut self.tess_verts);
        let mut ti = std::mem::take(&mut self.tess_indices);
        self.cur_stroke_mult = tessellate_flattened_stroke_ends(
            &mut self.tess,
            &mut tv,
            &mut ti,
            stroke_width,
            cap,
            cap,
            join,
            miter_limit,
            aa,
        );
        self.append_geometry(&tv, &ti);
        self.tess_verts = tv;
        self.tess_indices = ti;
    }

    pub fn stroke(&mut self, stroke_width: f32) {
        self.stroke_opts(stroke_width, LineCap::Butt, LineJoin::Miter, 4.0, 1.0);
    }

    pub fn stroke_opts(
        &mut self,
        stroke_width: f32,
        cap: LineCap,
        join: LineJoin,
        miter_limit: f32,
        aa: f32,
    ) {
        let tolerance = if self.cur_tolerance > 0.0 { self.cur_tolerance } else { 0.25 };
        if self.cur_feather.is_some() {
            let aa = if self.cur_stroke_aa > 0.0 { self.cur_stroke_aa } else { aa };
            self.append_feather(Some(stroke_width * 0.5), aa, tolerance);
            return;
        }
        let mut tv = std::mem::take(&mut self.tess_verts);
        let mut ti = std::mem::take(&mut self.tess_indices);
        self.cur_stroke_mult = tessellate_path_stroke(
            &mut self.path,
            &mut self.tess,
            &mut tv,
            &mut ti,
            stroke_width,
            cap,
            join,
            miter_limit,
            aa,
            tolerance,
        );
        self.append_geometry(&tv, &ti);
        self.tess_verts = tv;
        self.tess_indices = ti;
    }

    pub fn fill(&mut self) {
        let aa = if self.cur_fill_aa > 0.0 { self.cur_fill_aa } else { 1.0 };
        self.fill_opts(LineJoin::Miter, 4.0, aa);
    }

    pub fn fill_gpu(&mut self) {
        self.fill_opts_mode(LineJoin::Miter, 4.0, 1.0, true);
    }

    pub fn fill_opts(&mut self, join: LineJoin, miter_limit: f32, aa: f32) {
        self.fill_opts_mode(join, miter_limit, aa, false);
    }

    fn fill_opts_mode(&mut self, join: LineJoin, miter_limit: f32, aa: f32, gpu_expand_fill: bool) {
        let tolerance = if self.cur_tolerance > 0.0 { self.cur_tolerance } else { 0.25 };
        if self.cur_feather.is_some() {
            self.append_feather(None, aa, tolerance);
            return;
        }
        let mut tv = std::mem::take(&mut self.tess_verts);
        let mut ti = std::mem::take(&mut self.tess_indices);
        tessellate_path_fill(
            &mut self.path,
            &mut self.tess,
            &mut tv,
            &mut ti,
            join,
            miter_limit,
            aa,
            gpu_expand_fill,
            tolerance,
        );
        self.cur_stroke_mult = 1e6;
        self.append_geometry(&tv, &ti);
        self.tess_verts = tv;
        self.tess_indices = ti;
    }

    fn append_feather(&mut self, half_width: Option<f32>, aa: f32, tolerance: f32) {
        if self.cur_feather.is_none() {
            return;
        }
        if self.over(4, 6) {
            self.path.clear();
            return;
        }
        self.tess.flatten(&self.path, tolerance);
        self.path.clear();
        self.append_feather_from_tess(half_width, aa);
    }

    fn append_feather_from_tess(&mut self, half_width: Option<f32>, aa: f32) {
        let Some((sigma, side)) = self.cur_feather else {
            return;
        };
        if self.over(4, 6) {
            return;
        }
        let curves_start = self.feather_curves.len();
        let bands_start = self.feather_bands.len();
        if let Some(verts) = append_feather_shape(
            &self.tess,
            FeatherOptions { sigma, side, half_width, aa },
            &mut self.feather_curves,
            &mut self.feather_bands,
            &mut self.feather_band_scratch,
        ) {
            self.cur_stroke_mult = -2.0;
            self.append_geometry(&verts, &[0, 1, 2, 0, 2, 3]);
            if self.full.is_some() {
                self.feather_curves.truncate(curves_start);
                self.feather_bands.truncate(bands_start);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn shadow(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        corner: f32,
        blur: f32,
        offset_x: f32,
        offset_y: f32,
    ) {
        if self.over(4, 6) {
            return;
        }
        let color = self.cur_paint.color_at(x + w * 0.5 + offset_x, y + h * 0.5 + offset_y);
        if let Err(full) = append_shadow_quad(
            &mut self.acc_verts,
            &mut self.acc_indices,
            color,
            self.cur_shape_id,
            self.cur_zbias,
            x,
            y,
            w,
            h,
            corner,
            blur,
            offset_x,
            offset_y,
        ) {
            self.full = Some(full);
        }
    }

    pub fn geometry_full(&self) -> Option<GeometryFull> { self.full }

    fn over(&mut self, vertices: usize, indices: usize) -> bool {
        match &mut self.full {
            Some(full) => {
                full.vertices += vertices;
                full.indices += indices;
                true
            }
            None => false,
        }
    }

    fn append_geometry(&mut self, verts: &[VVertex], indices: &[u32]) {
        if verts.is_empty() || indices.is_empty() || self.over(verts.len(), indices.len()) {
            return;
        }
        let (grad_type, grad_params, color0) = paint_to_vertex_params(&self.cur_paint, self.cur_effect_bbox);
        let appended = append_tessellated_geometry(
            verts,
            indices,
            &mut self.acc_verts,
            &mut self.acc_indices,
            VectorRenderParams {
                color: color0,
                stroke_mult: self.cur_stroke_mult,
                shape_id: self.cur_shape_id,
                params: [
                    grad_type,
                    grad_params[0],
                    grad_params[1],
                    grad_params[2],
                    grad_params[3],
                    self.cur_gradient_row_v,
                ],
                zbias: self.cur_zbias,
            },
        );
        if let Err(full) = appended {
            self.full = Some(full);
            return;
        }
        self.cur_zbias += VECTOR_ZBIAS_STEP;
    }

    /// Flush accumulated geometry as a single draw call.
    pub fn end(&mut self, cx: &mut Cx2d) {
        if self.acc_verts.is_empty() || self.acc_indices.is_empty() {
            return;
        }
        self.finish_gradient_texture(cx);
        let Some((mut indices, mut packed)) = self.pack_geometry() else { return };
        let slot = self.acquire_geometry_slot(cx);
        self.feather_textures = self.feather_texture_pool[slot].clone();
        self.finish_feather_textures(cx);
        self.feather_texture_pool[slot] = self.feather_textures.clone();
        let geometry_id = self.geometry_pool[slot].geometry_id();
        self.geometry_pool[slot].update_with_recycled_buffers(cx.cx.cx, &mut indices, &mut packed);
        self.geometry_pool[slot].set_pick_ranges(cx.cx.cx, &mut self.pick_ranges);
        self.geometry = Some(geometry_id);
        self.geometry_slot = Some(slot);
        self.submit_geometry(cx, geometry_id);
    }

    pub fn end_into(&mut self, cx: &mut Cx2d, geometry: &Geometry) {
        if self.acc_verts.is_empty() || self.acc_indices.is_empty() {
            return;
        }
        self.finish_gradient_texture(cx);
        let Some((mut indices, mut packed)) = self.pack_geometry() else { return };
        self.feather_textures = FeatherTextures::default();
        self.finish_feather_textures(cx);
        geometry.update_with_recycled_buffers(cx.cx.cx, &mut indices, &mut packed);
        geometry.set_pick_ranges(cx.cx.cx, &mut self.pick_ranges);
        self.submit_geometry(cx, geometry.geometry_id());
    }

    pub fn has_geometry(&self) -> bool {
        !self.acc_verts.is_empty() && !self.acc_indices.is_empty()
    }

    pub fn submit_geometry(&mut self, cx: &mut Cx2d, geometry_id: GeometryId) {
        self.draw_vars.geometry_id = Some(geometry_id);
        self.draw_vars.texture_slots[0] = self.gradient_texture.clone();
        self.draw_vars.texture_slots[1] = self.feather_textures.curves.clone();
        self.draw_vars.texture_slots[2] = self.feather_textures.bands.clone();
        cx.new_draw_call(&mut self.draw_vars);
        if self.draw_vars.can_instance() {
            let new_area = cx.add_aligned_instance(&mut self.draw_vars);
            self.draw_vars.area = cx.update_area_refs(self.draw_vars.area, new_area);
        }
    }

    fn pack_geometry(&mut self) -> Option<(Vec<u32>, Vec<f32>)> {
        let mut indices = Vec::new();
        let packed = indices
            .try_reserve_exact(self.acc_indices.len())
            .ok()
            .and_then(|_| crate::vector::try_pack_vector_vertices(&self.acc_verts));
        let Some(packed) = packed else {
            let full = GeometryFull {
                vertices: self.acc_verts.len() / VECTOR_FLOATS_PER_VERTEX,
                indices: self.acc_indices.len(),
            };
            self.full = Some(self.full.map_or(full, |f| GeometryFull {
                vertices: f.vertices.max(full.vertices),
                indices: f.indices.max(full.indices),
            }));
            return None;
        };
        indices.extend_from_slice(&self.acc_indices);
        Some((indices, packed))
    }

    fn finish_gradient_texture(&mut self, cx: &mut Cx2d) {
        upload_gradient_texture(
            cx.cx.cx,
            self.gradient_row_count,
            &mut self.gradient_texture_data,
            &mut self.gradient_texture,
            &mut self.acc_verts,
            &mut self.draw_vars.texture_slots[0],
        );
    }

    fn finish_feather_textures(&mut self, cx: &mut Cx2d) {
        if self.feather_curves.is_empty() {
            return;
        }
        upload_feather_texture(cx.cx.cx, &mut self.feather_textures.curves, &mut self.feather_curves);
        upload_feather_texture(cx.cx.cx, &mut self.feather_textures.bands, &mut self.feather_bands);
    }

    fn acquire_geometry_slot(&mut self, cx: &mut Cx2d) -> usize {
        self.rewind_geometry_pool(cx);
        let slot = self.geometry_cursor;
        self.geometry_cursor += 1;
        if slot >= self.geometry_pool.len() {
            self.geometry_pool.push(Geometry::new(cx.cx.cx));
        }
        if slot >= self.feather_texture_pool.len() {
            self.feather_texture_pool.resize_with(slot + 1, FeatherTextures::default);
        }
        slot
    }

    fn rewind_geometry_pool(&mut self, cx: &mut Cx2d) {
        let redraw_id = cx.cx.cx.redraw_id;
        if self.geometry_redraw_id != redraw_id {
            self.geometry_redraw_id = redraw_id;
            self.geometry_cursor = 0;
        }
    }

    pub fn submit_existing_geometry(&mut self, cx: &mut Cx2d) -> bool {
        let (Some(geometry_id), Some(slot)) = (self.geometry, self.geometry_slot) else {
            return false;
        };
        self.rewind_geometry_pool(cx);
        self.geometry_cursor = self.geometry_cursor.max(slot + 1);
        self.feather_textures = self.feather_texture_pool[slot].clone();
        self.submit_geometry(cx, geometry_id);
        true
    }

    pub fn draw_walk(
        &mut self,
        cx: &mut Cx2d,
        walk: Walk,
        draw_fn: impl FnOnce(&mut Self, f32, f32),
    ) {
        let rect = cx.walk_turtle(walk);
        self.begin();
        draw_fn(self, rect.pos.x as f32, rect.pos.y as f32);
        self.end(cx);
    }
}
