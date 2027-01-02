//! Text clips like quads: per-instance clip ∩ list clip after the view transform.
//!
//! As in `DrawQuad::clip_and_transform_vertex`, `view_clip` is expressed in
//! list coordinates (callers inverse-transform a screen clip), and applies
//! after `view_shift`, before the matrix transform. All text vertex variants
//! use that same intersection. Sampling uses the clipped vertex translated
//! back by `view_shift`, relative to the original glyph rectangle; clipping
//! crops glyphs without moving or stretching their atlas/curve coordinates.

#![cfg_attr(relax, relax(hot))]

use {
    crate::{
        cx_2d::Cx2d,
        cx_draw::CxDraw,
        draw_list_2d::ManyInstances,
        glyph_capture::CapturedGlyph,
        makepad_platform::*,
        makepad_platform::font_policy::needs_emoji_presentation,
        makepad_platform::recording_buffer::RecordingBuffer,
        text::{
            color::Color,
            font::FontId,
            font_face::FontFace,
            font_family::{FontDiagnostics, FontFamilyId},
            fonts::Fonts,
            geom::{Point, Rect as TextRect, Size, Transform},
            layouter::{
                get_hyphen, BorrowedLayoutParams, LaidoutGlyph, LaidoutRow, LaidoutText,
                LayoutOptions, Style, UncachedLayoutParams,
            },
            line_break::{FollowingContext, PrecedingContext},
            loader::{FontDefinition, FontFamilyDefinition},
            rasterizer::{AtlasKind, OutlineSdf, RasterizedGlyph},
            shaper::{Direction, ShapedText},
            slug_atlas::SlugGlyphCacheResult,
            system_faces::{self, SystemFaceKey, SystemFaceState},
        },
        turtle::*,
        turtle::{Align, Walk},
    },
    makepad_font_core::font_files,
    unicode_segmentation::UnicodeSegmentation,
    std::{
        cell::{Cell, RefCell},
        collections::hash_map::DefaultHasher,
        hash::{Hash, Hasher},
        rc::Rc,
        task::Poll,
    },
};

#[derive(Default)]
struct StockTextShader {
    generation: Option<u64>,
    shader: Option<DrawShaderId>,
}

/// The shader compiled by the registered `DrawText` type default. Objects that
/// only set values share it; objects with their own shader functions have another
/// shader and stay in the pixels during capture, since a writer cannot paint them
/// as flat text. Cached until a reload; made again after one. Where the script VM is
/// held (a caller inside a script call) it answers what it had, or `None`: then no
/// glyph is left out of the pixels, and the text is still captured.
pub fn stock_text_shader(cx: &mut Cx) -> Option<DrawShaderId> {
    let generation = cx.reload_generation;
    let cached = cx.global::<StockTextShader>();
    if cached.generation == Some(generation) {
        return cached.shader;
    }
    let previous = cached.shader;
    let Some(mut made) = cx.try_with_vm(|vm| DrawText::script_new_with_default(vm)) else {
        log!("stock_text_shader: the script VM is held, answering the shader made before ({previous:?})");
        return previous;
    };
    made.draw_vars.ensure_compiled(cx);
    let shader = made.draw_vars.draw_shader_id;
    *cx.global::<StockTextShader>() = StockTextShader { generation: Some(generation), shader };
    shader
}

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw
    use mod.geom
    use mod.res.*

    mod.text = {
        let text = me
        FontFamily: mod.std.set_type_default() do #(FontFamily::script_component(vm))
        FontMember: mod.std.set_type_default() do #(FontMember::script_api(vm))
        TextOverflow: mod.std.set_type_default() do #(TextOverflow::script_api(vm)),
        ..me.TextOverflow,
        TextStyle: mod.std.set_type_default() do #(TextStyle::script_api(vm)){
            font_size: 10
            font_family: text.FontFamily{
                latin := text.FontMember{res: crate_resource("self:../widgets/resources/IBMPlexSans-Text.ttf") asc:-0.1 desc:0.0}
            }
            line_spacing: 1.2
        }
    }

    use mod.text.*

    mod.draw.DrawText = mod.std.set_type_default() do #(DrawText::script_shader(vm)){
        ..mod.glyph_coverage.SlugCoverage,
        ..mod.glyph_coverage.AtlasCoverage


        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)

        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)

        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom)

        color: #fff
        sdf_sharpness: 1.0
        sdf_luma_bias: 0.03

        pos: varying(vec2f)
        t: varying(vec2f)
        t_min: varying(vec2f)
        t_max: varying(vec2f)
        world: varying(vec4f)

        radius: uniform(float)
        cutoff: uniform(float)
        aa_pad_px: uniform(float(1.0))
        slug_viewport_px: uniform(vec2(1.0, 1.0))
        total_chars: instance(1000000.0)

        grayscale_texture: texture_2d(float)
        color_texture: texture_2d(float)
        msdf_texture: texture_2d(float)
        curve_texture: texture_2d(float)
        band_texture: texture_2d(float)

        // The glyph's atlas texels as UVs of the atlas as it is now, so a draw recorded before
        // the atlas grew still samples its glyph. `t`, `t_min` and `t_max` are UVs.
        set_atlas_uvs: fn(p: vec2) {
            self.set_phase_uvs(p, 0.0)
        }

        set_phase_uvs: fn(p: vec2, phase: float) {
            let atlas_size = self.color_texture.size()
            let offset = vec2(phase * (self.atlas_max.x - self.atlas_min.x), 0.0)
            self.t_min = (self.atlas_min + offset) / atlas_size
            self.t_max = (self.atlas_max + offset) / atlas_size
            self.t = mix(self.t_min, self.t_max, p)
            self.set_device_uvs()
        }

        // Snap after layout, scrolling and translation. A scaled stand-in or
        // transformed bitmap needs interpolation and keeps its original position.
        glyph_position: fn(dpi: float) -> vec3 {
            let baseline = self.rect_pos.y + self.baseline_y + self.draw_list.view_shift.y
            if self.texture_index < -1.5 {
                let m = self.draw_list.view_transform
                let ex = m * vec4(1.0, 0.0, 0.0, 0.0) - vec4(1.0, 0.0, 0.0, 0.0)
                let ey = m * vec4(0.0, 1.0, 0.0, 0.0) - vec4(0.0, 1.0, 0.0, 0.0)
                let delta = self.rect_size * dpi - (self.atlas_max - self.atlas_min)
                if dot(ex, ex) + dot(ey, ey) + dot(delta, delta) < 0.000001 {
                    // Align both the pen baseline and the bitmap grid, including
                    // the fractional bearing between the two.
                    let shift = self.draw_list.view_shift + (m * vec4(0.0, 0.0, 0.0, 1.0)).xy
                    let pen = self.rect_pos + vec2(0.0, self.baseline_y) + shift
                    let phases = -self.texture_index - 1.0
                    // Scaling and accumulating advances can put the same pen
                    // a few ulps either side of an exact phase tie.
                    let device = pen * dpi * vec2(phases, 1.0)
                    let cell = floor(device + vec2(0.5 + abs(device.x) * #(f32::EPSILON * 4.0), 0.5))
                    let x = floor((cell.x + 0.5) / phases)
                    let snapped = vec2(x, cell.y - floor(self.baseline_y * dpi + 0.5)) / dpi
                    return vec3(snapped - shift, cell.x - x * phases)
                }
                return vec3(self.rect_pos, 0.0)
            }
            return vec3(self.rect_pos.x, self.rect_pos.y + floor(baseline * dpi + 0.5) / dpi - baseline, 0.0)
        }

        slug_curve_offset: fn() -> float {
            return self.atlas_min.x
        }

        slug_curve_count: fn() -> float {
            return self.atlas_min.y
        }

        slug_band_offset: fn() -> float {
            return self.atlas_max.x
        }

        slug_band_count: fn() -> float {
            return self.atlas_max.y
        }

        slug_fill_flags: fn() -> float {
            return self.atlas_plane
        }

        get_color: fn() {
            return self.color
        }

        alpha_at: fn(sample: vec2, px_x: float, px_y: float) -> float {
            if self.slug_band_count() > 0.5 {
                return self.alpha_at_bands(sample, px_x, px_y)
            }
            return self.alpha_at_scan(sample, px_x, px_y)
        }

        fragment: fn() {
            self.fb0 = depth_clip(self.world, self.pixel(), self.depth_clip);
        }

        // A mild S curve for partially covered pixels. Compensate for encoded
        // blending in opposite directions on light and dark strokes. Both
        // endpoints stay fixed so the border is clear and solids keep their color.
        native_coverage: fn(p, color) {
            let half_texel = vec2(0.5) / self.grayscale_texture.size()
            let uv = clamp(p, self.t_min + half_texel, self.t_max - half_texel)
            let a = self.gray_sample(uv, self.atlas_plane)
            let luma = dot(color.rgb, vec3(0.299, 0.587, 0.114))
            let bias = (luma - 0.5) * self.sdf_luma_bias * 12.0
            return clamp(a + a * (1.0 - a) * ((a - 0.5) * 1.25 + bias), 0.0, 1.0)
        }

        // Theme shaders can also call these with their own sampling offsets.
        sdf: fn(scale, p, color) {
            if self.texture_index < -1.5 {
                return self.native_coverage(p, color)
            }
            let half_texel = vec2(0.5) / self.grayscale_texture.size()
            return self.field_coverage(scale, p, color, self.atlas_plane, self.t_min + half_texel, self.t_max - half_texel)
        }

        msdf: fn(scale, p, color) {
            let half_texel = vec2(0.5) / self.msdf_texture.size()
            return self.field_coverage(scale, p, color, 3.0, self.t_min + half_texel, self.t_max - half_texel)
        }

        pixel: fn() {
            return self.sample_text_pixel()
        }

        ..mod.draw._DrawTextOverride
    }
}

pub(crate) mod platform_text_override {
    use crate::makepad_platform::*;

    mod sdf_only {
        use crate::makepad_platform::*;
        script_mod! {
            use mod.pod.*
            use mod.math.*
            use mod.shader.*
            use mod.draw

            mod.draw._DrawTextOverride = {
                vertex: fn() {
                    let dpi = max(self.draw_pass.dpi_factor, 0.0001)
                    let glyph = self.glyph_position(dpi)
                    let quad_pos = glyph.xy

                    let p_raster = mix(quad_pos, quad_pos + self.rect_size, self.geom.pos)
                    let p_clipped_raster = clamp(
                        clamp(p_raster, self.draw_clip.xy, self.draw_clip.zw) + self.draw_list.view_shift,
                        self.draw_list.view_clip.xy,
                        self.draw_list.view_clip.zw
                    )
                    let p_normalized_raster = (p_clipped_raster - self.draw_list.view_shift - quad_pos) / self.rect_size

                    self.pos = p_normalized_raster
                    self.set_phase_uvs(p_normalized_raster.xy, glyph.z)
                    self.world = self.draw_list.view_transform * vec4(
                        p_clipped_raster.x,
                        p_clipped_raster.y,
                        self.glyph_depth + self.draw_call.zbias,
                        1.
                    )
                    self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
                }

                sample_slug_pixel: fn() {
                    return vec4(0.0, 0.0, 0.0, 0.0)
                }

                // What every pixel of the glyph shares, worked out at its corners. The UVs its
                // samples stay within, as (min, max).
                sample_box: varying(vec4f)
                // The weight of each atlas channel.
                channel: varying(vec4f)
                // The same bounds for the averaged samples. A copy that only one block reads takes no
                // register in the others.
                wide_box: varying(vec4f)
                wide_channel: varying(vec4f)
                // `t`, then the field and the coverage at the edge.
                sample_at: varying(vec4f)
                // The contrast curve: the slope of `r`, then `r * (y + r * (z + r * w))`.
                curve: varying(vec4f)
                // The weights of the luma and of the coverage in the contrast, and whether the
                // glyph is a color bitmap.
                weights: varying(vec4f)
                // Field units to coverage at one atlas texel per pixel, zero for a bitmap.
                gain: varying(float)

                set_device_uvs: fn() {
                    let kind = self.texture_index
                    let native = if kind < -1.5 {1.0} else {0.0}
                    let bitmap = if abs(kind - 1.0) < 0.5 {1.0} else {0.0}
                    let field = if abs(kind - 1.0) < 1.5 {1.0 - bitmap} else {0.0}
                    let half_texel = vec2(0.5) / self.grayscale_texture.size()
                    let bounds = vec4(self.t_min + half_texel, self.t_max - half_texel)
                    // A multi-channel glyph keeps its plain distance field in alpha.
                    let plane = if kind > 0.5 {3.0} else {self.atlas_plane}
                    let edge = 1.0 - self.cutoff
                    self.sample_box = bounds
                    // A color bitmap covers its texel whole. An outline or a glyph still to come
                    // has no coverage at all.
                    self.channel = max(vec4(1.0) - abs(vec4(plane) - vec4(0.0, 1.0, 2.0, 3.0)), vec4(0.0)) * (field + native)
                    self.wide_box = bounds
                    self.wide_channel = self.channel
                    self.sample_at = vec4(self.t, field * edge, field * 0.5 + bitmap)
                    // Smoothstep over the faintest coverage of a field, `r * (1 - r)` of a bitmap.
                    self.curve = vec4(12.5, 0.0, 3.0, -2.0) + vec4(-11.5, 1.0, -4.0, 2.0) * native
                    self.weights = vec4(self.sdf_luma_bias * (field + native * 12.0), native * 1.25, bitmap, edge)
                    self.gain = field * self.radius * self.sdf_sharpness
                }

                // One channel of the atlas for the averaged samples, as two halves still to add.
                halves: fn(p: vec2) -> vec2 {
                    let one = self.grayscale_texture.sample(p) * self.wide_channel
                    return one.xy + one.zw
                }

                // The same pixel as the general version, in few and wide instructions. The texture
                // slots all hold the one atlas, so every kind of glyph samples the first.
                sample_text_pixel: fn() {
                    // Texels become coverage as `texel * k + bias`; a bitmap stays as it is.
                    var k = 1.0
                    // The offset of the sample every glyph takes, the coverage of the others, and
                    // the share of each.
                    var u = vec2(0.0)
                    var a = 0.0
                    var share = 1.0
                    if self.gain > 0.0 {
                        let d = vec4(dFdx(self.t), dFdy(self.t))
                        let texels = d * self.grayscale_texture.size().xyxy
                        let square = texels * texels
                        let sum = square.xz + square.yw
                        let scale = (sqrt(sum.x) + sqrt(sum.y)) * 0.5
                        k = self.gain / max(scale, 0.0001)
                        if scale > 1.25 {
                            // Four rotated grid samples, each integrated over half a pixel.
                            k = k * 2.0
                            share = 0.25
                            u = d.xy * 0.375 + d.zw * 0.125
                            let v = d.zw * 0.375 - d.xy * 0.125
                            let p = clamp(self.t + v, self.wide_box.xy, self.wide_box.zw)
                            let q = clamp(self.t.xyxy - vec4(u, v), self.wide_box.xyxy, self.wide_box.zwzw)
                            let f0 = self.halves(p)
                            let f1 = self.halves(q.xy)
                            let f2 = self.halves(q.zw)
                            let field = vec3(f0.x, f1.x, f2.x) + vec3(f0.y, f1.y, f2.y)
                            let cover = clamp(field * k + vec3(0.5 - self.weights.w * k), vec3(0.0), vec3(1.0))
                            a = cover.x + cover.y + cover.z
                        }
                    }
                    let p = clamp(self.sample_at.xy + u, self.sample_box.xy, self.sample_box.zw)
                    let s = self.grayscale_texture.sample(p)
                    let one = s * self.channel
                    let pair = one.xy + one.zw
                    a = (a + clamp((pair.x + pair.y) * k + (self.sample_at.w - self.sample_at.z * k), 0.0, 1.0)) * share

                    let c = if self.weights.z > 0.0 {s} else {self.get_color()}
                    let weighed = c.rgb * vec3(0.299, 0.587, 0.114)
                    let sums = vec2(weighed.x, weighed.z) + vec2(weighed.y, -0.5)
                    let luma = (sums.x + sums.y) * self.weights.x
                    let r = clamp(a * self.curve.x, 0.0, 1.0)
                    let bend = r * (self.curve.y + r * (self.curve.z + r * self.curve.w))
                    a = clamp(a + bend * (luma + (a - 0.5) * self.weights.y), 0.0, 1.0)
                    return vec4(c.rgb * c.a, c.a) * a
                }
            }
        }
    }

    mod slug_enabled {
        use crate::makepad_platform::*;
        script_mod! {
            use mod.pod.*
            use mod.math.*
            use mod.shader.*
            use mod.draw

            mod.draw._DrawTextOverride = {
                vertex: fn() {
                    let use_slug = if self.texture_index > 2.5 {1.0} else {0.0}

                    let dpi = max(self.draw_pass.dpi_factor, 0.0001)
                    let glyph = self.glyph_position(dpi)
                    let quad_pos = glyph.xy

                    let p_raster = mix(quad_pos, quad_pos + self.rect_size, self.geom.pos)
                    let p_clipped_raster = clamp(
                        clamp(p_raster, self.draw_clip.xy, self.draw_clip.zw) + self.draw_list.view_shift,
                        self.draw_list.view_clip.xy,
                        self.draw_list.view_clip.zw
                    )
                    let p_normalized_raster = (p_clipped_raster - self.draw_list.view_shift - quad_pos) / self.rect_size

                    let pad_lpx = self.aa_pad_px / dpi
                    let content_rect_pos = quad_pos + vec2(pad_lpx, pad_lpx)
                    let content_rect_size = vec2(
                        max(self.rect_size.x - 2.0 * pad_lpx, 0.0001),
                        max(self.rect_size.y - 2.0 * pad_lpx, 0.0001)
                    )
                    let p_slug = mix(content_rect_pos, content_rect_pos + content_rect_size, self.geom.pos)
                    let jac = vec4(1.0 / content_rect_size.x, 0.0, 0.0, 1.0 / content_rect_size.y)
                    let corner = self.geom.pos * 2.0 - 1.0
                    let normal = if dot(corner, corner) > 0.000001 {
                        corner
                    } else {
                        vec2(1.0, 0.0)
                    }
                    let dilated = self.slug_dilate(p_slug, self.geom.pos, jac, normal)
                    let p_clipped_slug = clamp(
                        clamp(dilated.zw, self.draw_clip.xy, self.draw_clip.zw) + self.draw_list.view_shift,
                        self.draw_list.view_clip.xy,
                        self.draw_list.view_clip.zw
                    )
                    let p_sample_slug = p_clipped_slug - self.draw_list.view_shift
                    let pos_slug = vec2(
                        dilated.x + (p_sample_slug.x - dilated.z) * jac.x,
                        dilated.y + (p_sample_slug.y - dilated.w) * jac.w
                    )

                    self.pos = mix(p_normalized_raster, pos_slug, use_slug)
                    self.set_phase_uvs(p_normalized_raster.xy, glyph.z)
                    let final_pos = mix(p_clipped_raster, p_clipped_slug, use_slug)
                    self.world = self.draw_list.view_transform * vec4(
                        final_pos.x,
                        final_pos.y,
                        self.glyph_depth + self.draw_call.zbias,
                        1.
                    )
                    self.vertex_pos = self.draw_pass.camera_projection * (self.draw_pass.camera_view * self.world)
                }

                // The general version needs nothing beyond `t`, `t_min` and `t_max`.
                set_device_uvs: fn() {}

                sample_text_pixel: fn() {
                    if self.texture_index < -1.5 {
                        let c = self.get_color()
                        return self.native_coverage(self.t.xy, c) * vec4(c.rgb * c.a, c.a)
                    }
                    if self.texture_index < -0.5 {
                        return self.color_texture.sample(vec2(0.5, 0.5) / self.color_texture.size())
                    }
                    if self.texture_index > 2.5 {
                        return self.sample_slug_pixel()
                    }
                    if self.texture_index > 0.5 && self.texture_index < 1.5 {
                        let tex_size = self.color_texture.size()
                        let half_texel = vec2(0.5 / tex_size.x, 0.5 / tex_size.y)
                        let p = clamp(self.t.xy, self.t_min + half_texel, self.t_max - half_texel)
                        let c = self.color_texture.sample(p)
                        return vec4(c.rgb * c.a, c.a)
                    }
                    let size = self.grayscale_texture.size()
                    let scale = (length(dFdx(self.t) * size) + length(dFdy(self.t) * size)) * 0.5
                    let half_texel = vec2(0.5) / size
                    let plane = if self.texture_index < 0.5 {self.atlas_plane} else {3.0}
                    let c = self.get_color()
                    let s = self.field_coverage(scale, self.t, c, plane, self.t_min + half_texel, self.t_max - half_texel)
                    return s * vec4(c.rgb * c.a, c.a)
                }

                sample_slug_pixel: fn() {
                    if self.slug_curve_count() < 0.5 {
                        return vec4(0.0, 0.0, 0.0, 0.0)
                    }

                    let sample = self.pos
                    // The pixel's footprint in glyph space, from both screen axes (Euclidean, so a
                    // rotated glyph is not blurred), and its sub-pixel taps stepped along the screen axes.
                    let dsdx = dFdx(sample)
                    let dsdy = dFdy(sample)
                    let px_x = max(length(vec2(dsdx.x, dsdy.x)), 0.00001)
                    let px_y = max(length(vec2(dsdx.y, dsdy.y)), 0.00001)
                    // One loop over the supersample grid (4x4, 2x2, or the pixel centre),
                    // so alpha_at and its four curve-scan loops are inlined once. Unrolled
                    // into 21 calls they made Adreno 630's compiler spend ~3.5 s on each
                    // text program. Offsets match the unrolled ones: (i + 0.5) / grid - 0.5 px.
                    let grid = if self.aa_4x4 > 0.5 {4.0} else if self.aa_2x2 > 0.5 {2.0} else {1.0}
                    // 1/grid is exact (1, 1/2, 1/4): offsets and the average round
                    // exactly as the unrolled sums did, and the row index is exact
                    // (no division, which some GPUs approximate).
                    let inv_grid = if self.aa_4x4 > 0.5 {0.25} else if self.aa_2x2 > 0.5 {0.5} else {1.0}
                    // Each tap integrates its own 1/grid of the pixel, so the taps tile the pixel box.
                    let sub_px_x = max(px_x * inv_grid, 0.00001)
                    let sub_px_y = max(px_y * inv_grid, 0.00001)
                    var alpha_sum = 0.0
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
                    let alpha_base = clamp(alpha_sum * inv_grid * inv_grid, 0.0, 1.0)
                    let darken = clamp(max(px_x, px_y) * self.stem_darken, 0.0, self.stem_darken_max)
                    let edge_weight = clamp(1.0 - abs(alpha_base * 2.0 - 1.0), 0.0, 1.0)
                    let alpha = clamp(alpha_base + darken * edge_weight, 0.0, 1.0)
                    let color = self.get_color()
                    return vec4(color.rgb * color.a * alpha, color.a * alpha)
                }
            }
        }
    }

    pub fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
        if vm.cx().prefers_sdf_text() {
            sdf_only::script_mod(vm)
        } else {
            slug_enabled::script_mod(vm)
        }
    }
}

/// Controls how text overflow is handled when text exceeds its container.
///
/// Analogous to CSS `text-overflow`. Requires a width constraint to take effect.
#[derive(Copy, Clone, Debug, PartialEq, Script, ScriptHook)]
pub enum TextOverflow {
    /// Text is clipped at the container boundary (default).
    #[pick]
    Clip,
    /// An ellipsis character (U+2026 "…") is shown where text is truncated.
    Ellipsis,
}

#[derive(Default)]
#[repr(align(16))]
struct DrawTextInstanceAlign;

#[derive(Script)]
#[repr(C, align(16))]
pub struct DrawText {
    #[rust]
    pub many_instances: Option<ManyInstances>,
    #[rust]
    pending_slug_flush_generation: u64,
    #[rust]
    slug_flush_defer_depth: u64,
    #[live]
    pub text_style: TextStyle,
    #[live(1.0)]
    pub font_scale: f32,
    #[live(0.0)]
    pub draw_depth: f32,
    #[live]
    pub debug: bool,

    #[live]
    pub temp_y_shift: f32,

    /// Center the text's *ink* in the box a walk allocates for it, rather than
    /// its line box.
    ///
    /// A widget that puts one line of text in a box it paints — a button face,
    /// a tab, a dropdown — wants the cap-height band centered, because that
    /// band is what the eye reads as "the text". Centering the line box
    /// instead leaves the text sitting high by half the difference between the
    /// font's over-cap ascender and its descender. Off by default: it moves
    /// glyphs relative to their box, which text that has to line up with
    /// something else (a code editor's rows, a text flow's baselines) must not
    /// do. Only [`DrawText::draw_walk`] honors it; the resumable flow paths
    /// stay baseline-exact.
    #[live]
    pub ink_centered: bool,

    /// Centering height (in unscaled lpxs) for RowAlign::Center; TextFlow sets
    /// this to the line style's height so mixed-font runs stay baseline-aligned.
    #[rust]
    pub align_row_height: Option<f32>,

    /// The line's baseline below the row top (in unscaled lpxs) for RowAlign::Baseline;
    /// TextFlow sets it beside `align_row_height`, so every run on a row reports one line.
    #[rust]
    pub align_row_baseline: Option<f32>,

    /// The enclosing wrap flow's spacing when this text draws as one of its runs (see
    /// `LayoutOptions::flow_wrap_spacing_in_lpxs`); TextFlow sets it before each run.
    #[rust]
    pub flow_wrap_spacing_in_lpxs: Option<f32>,

    /// See [`LayoutOptions::line_break_before`].
    #[rust]
    pub line_break_before: PrecedingContext,
    /// See [`LayoutOptions::line_break_after`].
    #[rust]
    pub line_break_after: FollowingContext,
    /// See [`LayoutOptions::trailing_glue_width_in_lpxs`].
    #[rust]
    pub trailing_glue_width_in_lpxs: f32,
    /// See [`LayoutOptions::is_start_reserved`].
    #[rust]
    pub is_start_reserved: bool,
    /// See [`LayoutOptions::following_room_in_lpxs`].
    #[rust]
    pub following_room_in_lpxs: f32,

    /// Per-row horizontal alignment applied by the text layouter when the
    /// text does not fill the full `max_width_in_lpxs`. `x: 0.0` = left,
    /// `0.5` = center, `1.0` = right. `y` is currently unused by the
    /// layouter. Reset to `Align::default()` per draw by callers that care.
    #[rust]
    pub layout_align: Align,

    /// Maximum number of lines to display. 0 means unlimited (default).
    /// When text exceeds this many lines, excess lines are hidden.
    /// Combined with `text_overflow: Ellipsis`, an ellipsis is appended
    /// to the last visible line.
    #[live(0usize)]
    pub max_lines: usize,

    /// Controls how text overflow is handled.
    /// `Clip` (default) clips text at the boundary.
    /// `Ellipsis` appends "…" at the truncation point.
    #[live]
    pub text_overflow: TextOverflow,

    /// When true, successive draws extend the area instead of replacing it.
    /// Useful when drawing multiple text chunks that should be treated as one area.
    #[live]
    pub extend_area: bool,

    /// When true, outline glyphs always draw as slug curves whatever the global
    /// `GlyphRendering` policy (colour/bitmap glyphs still use the colour atlas).
    #[live(false)]
    pub force_slug: bool,

    /// `aa_pad_px` as of the last `update_draw_vars`, read once per row, not per uniform lookup.
    #[rust]
    cached_aa_pad_px: f32,

    // Align the instance payload, not just the whole struct. Otherwise
    // DrawText can have trailing padding that derived shaders read as their
    // first instance fields (for example a dropdown's focus and hover).
    // Keep all alignment padding before DrawVars and its contiguous payload.
    #[rust]
    draw_vars_align: DrawTextInstanceAlign,
    #[rust]
    draw_vars_padding: [u8; (16 - std::mem::size_of::<DrawVars>() % 16) % 16],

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
    #[live]
    pub glyph_depth: f32,
    #[live]
    pub texture_index: f32,
    #[live]
    pub char_index: f32,
    #[live(vec4(1., 1., 1., 1.))]
    pub color: Vec4f,
    #[live(1.0)]
    pub sdf_sharpness: f32,
    #[live(0.03)]
    pub sdf_luma_bias: f32,
    /// The glyph's atlas rectangle in texels (a slug glyph's curve and band offset and count),
    /// so a recorded draw stays right when the atlas grows.
    #[live]
    pub atlas_min: Vec2f,
    #[live]
    pub atlas_max: Vec2f,
    #[live]
    pub atlas_plane: f32,
    /// The glyph's baseline below `rect_pos.y`: the vertex shader puts the baseline on a
    /// device pixel, so a row's glyphs meet the same pixel rows wherever layout put it.
    #[live]
    pub baseline_y: f32,
    #[live(0.0)]
    pub aa_2x2: f32,
    #[live(0.0)]
    pub aa_4x4: f32,
    #[live(0.2)]
    pub stem_darken: f32,
    #[live(0.125)]
    pub stem_darken_max: f32,
}

/// A glyph as it draws, either Slug curves or an atlas image (native
/// coverage, a distance field or a colour bitmap).
#[derive(Clone, Copy, Debug)]
pub enum PreparedGlyph {
    Raster(RasterizedGlyph),
    Slug(crate::text::slug_atlas::SlugGlyphInfo),
}

impl PreparedGlyph {
    /// Still on its way from the host (a placeholder that covers nothing yet).
    pub fn is_pending(&self) -> bool {
        match self {
            PreparedGlyph::Raster(r) => r.atlas_kind == AtlasKind::Unresolved,
            PreparedGlyph::Slug(s) => s.curve_count == 0,
        }
    }

    /// The ink box's vertical centre, in ems above the baseline (negative: above).
    pub fn center_y_in_ems(&self) -> f32 {
        match self {
            PreparedGlyph::Raster(r) => (-r.origin_in_dpxs.y - r.atlas_image_bounds.size.height as f32 * 0.5) / r.dpxs_per_em,
            PreparedGlyph::Slug(s) => -s.origin_in_ems.y - s.size_in_ems.height * 0.5,
        }
    }
}

impl ScriptHook for DrawText {}

/// The glyphs looked up since the last call go to the draw list being recorded: while that list
/// is alive (painted again from its kept instances or not) they stay in use (`CxDrawList::glyph_uses`).
fn note_glyph_uses(cx: &mut Cx2d) {
    let Some(list) = cx.draw_list_stack.last().copied() else { return };
    let fonts = cx.fonts.clone();
    let fonts = fonts.borrow();
    let mut rasterizer = fonts.rasterizer().borrow_mut();
    if rasterizer.take_glyph_uses(&mut cx.cx.draw_lists[list].glyph_uses) {
        #[cfg(not(target_arch = "wasm32"))]
        cx.cx.hal_redraw_list_on_glyph_answer(list);
    }
}

/// Choose native coverage, Slug or a distance field for the final device size.
/// Embedded bitmaps keep their own strike. The second result is the Slug
/// generation the draw must upload on the web, or zero.
fn prepare_glyph(
    cx: &mut Cx2d,
    glyph: &LaidoutGlyph,
    dpxs_per_em: f32,
    force_slug: bool,
) -> (Option<PreparedGlyph>, u64) {
    #[cfg(any(target_arch = "wasm32", test))]
    if glyph.is_web_fallback() {
        return (glyph.rasterize(dpxs_per_em).map(PreparedGlyph::Raster), 0);
    }
    let raster_image = glyph.font.has_glyph_raster_image(glyph.id, dpxs_per_em);
    #[cfg(not(target_arch = "wasm32"))]
    if !force_slug && !raster_image {
        let fonts = cx.fonts.borrow();
        if let Some(size) = fonts.coverage_size(cx.current_dpi_factor(), dpxs_per_em) {
            let raster = fonts.rasterizer().borrow_mut().rasterize_coverage(&glyph.font, glyph.id, size);
            return (raster.map(PreparedGlyph::Raster), 0);
        }
    }
    // `GlyphRendering::Hybrid`: a missing SDF doesn't hold the frame, its slug curves draw meanwhile
    let sdf = if !force_slug && !raster_image && cx.fonts.borrow().should_use_hybrid_glyph(dpxs_per_em) {
        Some(cx.fonts.borrow().rasterizer().borrow_mut().get_or_queue_glyph_outline_sdf(&glyph.font, glyph.id, dpxs_per_em))
    } else {
        None
    };
    if let Some(OutlineSdf::Ready(sdf_glyph)) = sdf {
        return (Some(PreparedGlyph::Raster(sdf_glyph)), 0);
    }
    if !raster_image && (force_slug || sdf.is_some() || cx.fonts.borrow().should_use_slug_glyph(dpxs_per_em)) {
        let lookup = cx.fonts.borrow_mut().get_or_cache_slug_glyph(glyph.font.as_ref(), glyph.id);
        match lookup {
            SlugGlyphCacheResult::Ready(info) => {
                // this list redraws with the SDFs once they're all in
                #[cfg(not(target_arch = "wasm32"))]
                if let (Some(OutlineSdf::Pending), Some(list)) = (sdf, cx.draw_list_stack.last().copied()) {
                    cx.hal_redraw_list_after_background_glyphs(list);
                }
                return (Some(PreparedGlyph::Slug(info)), 0);
            }
            SlugGlyphCacheResult::NeedsUpload { generation, glyph: info } => return (Some(PreparedGlyph::Slug(info)), generation),
            SlugGlyphCacheResult::Empty => return (None, 0),
            SlugGlyphCacheResult::Unavailable => {
                if glyph.font.glyph_outline_rc(glyph.id).is_none() {
                    return (None, 0);
                }
            }
        }
    }
    (glyph.rasterize(dpxs_per_em).map(PreparedGlyph::Raster), 0)
}

/// `G`: [`PreparedGlyph`] (`prepare_single_line_run`, drawn by `draw_prepared_glyph_abs`), or
/// [`RasterizedGlyph`] (`prepare_single_line_raster_run`, for shaders that sample the atlas).
#[derive(Clone, Debug)]
pub struct PreparedTextGlyph<G = PreparedGlyph> {
    pub pen_x_in_lpxs: f32,
    pub offset_x_in_lpxs: f32,
    /// The glyph's vertical mark offset, y down (0 for most glyphs).
    pub offset_y_in_lpxs: f32,
    pub advance_in_lpxs: f32,
    pub font_size_in_lpxs: f32,
    pub glyph: G,
}

#[derive(Clone, Debug)]
pub struct PreparedTextRun<G = PreparedGlyph> {
    pub width_in_lpxs: f32,
    pub ascender_in_lpxs: f32,
    pub descender_in_lpxs: f32,
    pub glyphs: Vec<PreparedTextGlyph<G>>,
}

impl DrawText {
    pub fn draw_abs(&mut self, cx: &mut Cx2d, pos: Vec2d, text: &str) {
        let text = self.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
        self.draw_text(cx, Point::new(pos.x as f32, pos.y as f32), &text);
    }

    pub fn begin_many_instances(&mut self, cx: &mut Cx2d) {
        if self.many_instances.is_some() {
            return;
        }
        self.update_draw_vars(cx);
        self.many_instances = cx.begin_many_aligned_instances(&mut self.draw_vars);
    }

    pub fn end_many_instances(&mut self, cx: &mut Cx2d) {
        if let Some(instances) = self.many_instances.take() {
            self.flush_slug_textures_if_allowed(cx);
            self.finish_many_instances(cx, instances);
        }
    }

    /// Defers SLUG atlas uploads while preserving the original draw-call order.
    ///
    /// This is useful for composite text widgets like `TextFlow`, which issue
    /// many separate `DrawText` runs interleaved with non-text draw calls. Those
    /// widgets need the glyph uploads to be coalesced, but cannot safely hold a
    /// single `many_instances` batch open across the whole widget.
    pub fn begin_deferred_slug_flush(&mut self) {
        self.slug_flush_defer_depth = self.slug_flush_defer_depth.saturating_add(1);
    }

    pub fn end_deferred_slug_flush(&mut self, cx: &mut Cx2d) {
        if self.slug_flush_defer_depth == 0 {
            return;
        }
        self.slug_flush_defer_depth -= 1;
        self.flush_slug_textures_if_allowed(cx);
    }

    pub fn draw_rasterized_glyphs_abs(
        &mut self,
        cx: &mut Cx2d,
        glyphs: &[(Point<f32>, f32, RasterizedGlyph)],
        color: Vec4f,
    ) {
        self.draw_rasterized_glyphs_abs_with_storage(cx, glyphs, color, None);
    }

    pub fn draw_rasterized_glyphs_abs_with_storage(
        &mut self,
        cx: &mut Cx2d,
        glyphs: &[(Point<f32>, f32, RasterizedGlyph)],
        color: Vec4f,
        storage: Option<&mut RecordingBuffer>,
    ) {
        if glyphs.is_empty() {
            return;
        }
        // Kept glyphs (prepared runs, cached cells) are snapshots: under the HAL font service a
        // glyph may have been on its way when it was prepared, upgraded since, or taken back.
        // Each draw looks them up again, as laid-out text does, which also keeps them in use.
        let rasterizer = cx.fonts.borrow().rasterizer().clone();
        // An already-open batch ran update_draw_vars when it began; running it
        // again per call dominates CPU when thousands of glyphs share a batch.
        if let Some(mut instances) = self.many_instances.take() {
            Self::reserve_glyph_storage(&mut instances.instances,
                glyphs.len() * self.draw_vars.as_slice().len(), storage);
            self.glyph_depth = self.draw_depth;
            self.color = color;
            for (origin_in_lpxs, font_size_in_lpxs, rasterized_glyph) in glyphs {
                self.draw_rasterized_glyph(
                    *origin_in_lpxs,
                    *font_size_in_lpxs,
                    None,
                    rasterizer.borrow_mut().refresh_glyph(*rasterized_glyph),
                    &mut instances.instances,
                );
            }
            self.many_instances = Some(instances);
            note_glyph_uses(cx);
            return;
        }

        self.update_draw_vars(cx);
        let Some(mut instances) = cx.begin_many_aligned_instances(&mut self.draw_vars) else {
            return;
        };

        Self::reserve_glyph_storage(&mut instances.instances,
            glyphs.len() * self.draw_vars.as_slice().len(), storage);

        self.glyph_depth = self.draw_depth;
        self.char_index = 0.0;
        self.color = color;
        for (origin_in_lpxs, font_size_in_lpxs, rasterized_glyph) in glyphs {
            self.draw_rasterized_glyph(
                *origin_in_lpxs,
                *font_size_in_lpxs,
                None,
                rasterizer.borrow_mut().refresh_glyph(*rasterized_glyph),
                &mut instances.instances,
            );
        }

        self.finish_many_instances(cx, instances);
        note_glyph_uses(cx);
    }

    fn reserve_glyph_storage(
        instances: &mut RecordingBuffer,
        additional: usize,
        storage: Option<&mut RecordingBuffer>,
    ) {
        if instances.is_empty() {
            if let Some(storage) = storage.filter(|storage| storage.capacity() >= additional) {
                if instances.swap_storage(storage) { instances.clear(); }
            }
        }
        instances.reserve(additional);
    }

    /// Draws a glyph from a prepared run (kept by the caller) at `origin_in_lpxs` (the pen on
    /// the baseline). Inside `begin_many_instances` it joins the open batch.
    pub fn draw_prepared_glyph_abs(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        font_size_in_lpxs: f32,
        glyph: PreparedGlyph,
        color: Vec4f,
    ) {
        let glyph = match glyph {
            // under `Hybrid` a kept SDF draws like laid-out text: its slug curves stand in while it's not held
            #[cfg(not(target_arch = "wasm32"))]
            PreparedGlyph::Raster(raster) if raster.atlas_kind == AtlasKind::Grayscale
                && cx.fonts.borrow().should_use_hybrid_glyph(f32::from_bits(raster.source.dpxs_bits)) =>
            {
                let rasterizer = cx.fonts.borrow().rasterizer().clone();
                let mut rasterizer = rasterizer.borrow_mut();
                let sdf = rasterizer.client_mut().refresh_outline_sdf(raster);
                if let OutlineSdf::Ready(sdf_glyph) = sdf {
                    PreparedGlyph::Raster(sdf_glyph)
                } else {
                    let slug = rasterizer.client_mut().slug_stand_in(raster.source);
                    if let (OutlineSdf::Pending, Some(list)) = (sdf, cx.draw_list_stack.last().copied()) {
                        cx.hal_redraw_list_after_background_glyphs(list);
                    }
                    // curves on their way hold this frame, so it draws again with them
                    slug.map_or(PreparedGlyph::Raster(RasterizedGlyph { atlas_kind: AtlasKind::Unresolved, ..raster }), PreparedGlyph::Slug)
                }
            }
            PreparedGlyph::Raster(raster) => {
                return self.draw_rasterized_glyph_abs(cx, origin_in_lpxs, font_size_in_lpxs, raster, color);
            }
            // a kept glyph is looked up again (curves upgraded, taken back, or still on their
            // way when it was prepared), which also keeps it in use
            PreparedGlyph::Slug(slug) => PreparedGlyph::Slug(cx.fonts.borrow().rasterizer().borrow_mut().refresh_slug_glyph(slug)),
        };
        let open = self.many_instances.take();
        let batch_was_open = open.is_some();
        let mut instances = match open {
            Some(instances) => instances,
            None => {
                self.update_draw_vars(cx);
                let Some(instances) = cx.begin_many_aligned_instances(&mut self.draw_vars) else { return };
                self.glyph_depth = self.draw_depth;
                self.char_index = 0.0;
                instances
            }
        };
        self.color = color;
        match glyph {
            PreparedGlyph::Slug(slug) => {
                let aa_pad_in_lpxs = (self.get_aa_pad_px(cx.cx) / cx.current_dpi_factor() as f32).max(0.0);
                self.draw_slug_glyph(origin_in_lpxs, font_size_in_lpxs, None, slug, aa_pad_in_lpxs, &mut instances.instances);
            }
            PreparedGlyph::Raster(raster) => self.draw_rasterized_glyph(origin_in_lpxs, font_size_in_lpxs, None, raster, &mut instances.instances),
        }
        if batch_was_open {
            self.many_instances = Some(instances);
        } else {
            self.finish_many_instances(cx, instances);
        }
        note_glyph_uses(cx);
    }

    pub fn draw_rasterized_glyph_abs(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        font_size_in_lpxs: f32,
        rasterized_glyph: RasterizedGlyph,
        color: Vec4f,
    ) {
        self.draw_rasterized_glyphs_abs(
            cx,
            &[(origin_in_lpxs, font_size_in_lpxs, rasterized_glyph)],
            color,
        );
    }

    /// The first line of `text` with its metrics and the same glyphs as a direct draw.
    pub fn prepare_single_line_run(&self, cx: &mut Cx2d, text: &str) -> Option<PreparedTextRun> {
        self.prepare_single_line_with(cx, text, |cx, glyph, dpx_per_em| {
            prepare_glyph(cx, glyph, dpx_per_em, self.force_slug).0
        })
    }

    /// The first line of `text` as atlas images, for shaders that sample the glyph atlas
    /// (rotated, 3D and diagonal text).
    pub fn prepare_single_line_raster_run(&self, cx: &mut Cx2d, text: &str) -> Option<PreparedTextRun<RasterizedGlyph>> {
        self.prepare_single_line_with(cx, text, |_, glyph, dpx_per_em| glyph.rasterize(dpx_per_em))
    }

    fn prepare_single_line_with<G>(
        &self,
        cx: &mut Cx2d,
        text: &str,
        mut prepare: impl FnMut(&mut Cx2d, &LaidoutGlyph, f32) -> Option<G>,
    ) -> Option<PreparedTextRun<G>> {
        let laidout = self.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
        let row = laidout.rows.first()?;
        if row.glyphs.is_empty() {
            return None;
        }

        let dpx_factor = cx.current_dpi_factor() as f32;
        let mut glyphs = Vec::with_capacity(row.glyphs.len());
        for glyph in &row.glyphs {
            // font_scale must scale the drawn glyph size together with the pen
            // advances below, or scaled runs render letter-spaced/overlapped;
            // rasterize at the scaled size so scaled-up text stays crisp
            let dpx_per_em = glyph.font_size_in_lpxs * self.font_scale * dpx_factor;
            let Some(prepared) = prepare(cx, glyph, dpx_per_em) else {
                continue;
            };

            glyphs.push(PreparedTextGlyph {
                pen_x_in_lpxs: glyph.origin_in_lpxs.x * self.font_scale,
                offset_x_in_lpxs: glyph.offset_in_lpxs() * self.font_scale,
                offset_y_in_lpxs: glyph.origin_in_lpxs.y * self.font_scale,
                advance_in_lpxs: glyph.advance_in_lpxs() * self.font_scale,
                font_size_in_lpxs: glyph.font_size_in_lpxs * self.font_scale,
                glyph: prepared,
            });
        }
        if glyphs.is_empty() {
            return None;
        }

        Some(PreparedTextRun {
            width_in_lpxs: row.width_in_lpxs * self.font_scale,
            ascender_in_lpxs: row.ascender_in_lpxs * self.font_scale,
            descender_in_lpxs: row.descender_in_lpxs * self.font_scale,
            glyphs,
        })
    }

    pub fn draw_walk(&mut self, cx: &mut Cx2d, walk: Walk, align: Align, text: &str) -> Rect {
        self.draw_walk_keep(cx, walk, align, text).0
    }

    /// Like [`Self::draw_walk`], but `wrap` decides whether the text wraps instead of the turtle's flow.
    pub fn draw_walk_with_wrap(&mut self, cx: &mut Cx2d, walk: Walk, align: Align, wrap: bool, text: &str) -> Rect {
        self.draw_walk_inner(cx, walk, align, wrap, text, None).0
    }

    /// `draw_walk`, also handing back the laid-out text, for a widget that
    /// maps points to text and back (selection).
    pub fn draw_walk_keep(&mut self, cx: &mut Cx2d, walk: Walk, align: Align, text: &str) -> (Rect, Rc<LaidoutText>) {
        self.draw_walk_restyled(cx, walk, align, text, None)
    }

    /// `draw_walk_keep`, with a chance to restyle the laid-out text before it
    /// is drawn (a copy with some glyphs recoloured, say: a label's links).
    /// `restyle` returns `None` to draw the layout as it is.
    pub fn draw_walk_restyled(
        &mut self,
        cx: &mut Cx2d,
        walk: Walk,
        align: Align,
        text: &str,
        restyle: Option<&dyn Fn(&LaidoutText) -> Option<LaidoutText>>,
    ) -> (Rect, Rc<LaidoutText>) {
        let wrap = matches!(cx.turtle().layout().flow, Flow::Right { wrap: true, .. });
        self.draw_walk_inner(cx, walk, align, wrap, text, restyle)
    }

    fn draw_walk_inner(
        &mut self,
        cx: &mut Cx2d,
        walk: Walk,
        align: Align,
        wrap: bool,
        text: &str,
        restyle: Option<&dyn Fn(&LaidoutText) -> Option<LaidoutText>>,
    ) -> (Rect, Rc<LaidoutText>) {
        let walk = cx.resolve_walk(walk, ResolveAt::BeforeBegin);
        let mut max_width_in_lpxs = self.max_layout_width_for_walk(cx, walk);
        if max_width_in_lpxs.is_none()
            && (self.text_overflow == TextOverflow::Ellipsis || self.max_lines > 0)
        {
            let ellipsis_width_in_lpxs = (self.text_overflow == TextOverflow::Ellipsis).then(|| {
                self.layout(cx, 0.0, 0.0, None, false, Align::default(), "…")
                    .size_in_lpxs
                    .width
            });
            max_width_in_lpxs =
                self.fit_layout_width_for_walk(cx, walk, ellipsis_width_in_lpxs);
        }
        let laid = self.layout(cx, 0.0, 0.0, max_width_in_lpxs, wrap, align, text);
        let laid = match restyle {
            Some(restyle) => restyle(&laid).map(Rc::new).unwrap_or(laid),
            None => laid,
        };
        let rect = self.draw_walk_laidout(cx, walk, &laid);
        (rect, laid)
    }

    fn max_layout_width_for_walk(&self, cx: &mut Cx2d, walk: Walk) -> Option<f32> {
        let width = cx
            .turtle()
            .max_width(walk)
            .or_else(|| {
                let turtle_rect = cx.turtle().inner_rect();
                (!turtle_rect.size.x.is_nan()).then_some(turtle_rect.size.x)
            })?;

        Some((width.max(0.0) as f32) / self.font_scale.max(0.0001))
    }

    fn fit_layout_width_for_walk(
        &self,
        cx: &Cx2d,
        walk: Walk,
        ellipsis_width_in_lpxs: Option<f32>,
    ) -> Option<f32> {
        if !walk.width.is_fit() {
            return None;
        }
        let resolved = cx
            .walk_max_width(walk)
            .or_else(|| cx.current_turtle_max_width())?;
        let padding = cx.turtle().padding();
        let available_in_lpxs = ((resolved - padding.left - padding.right).max(0.0) as f32)
            / self.font_scale.max(0.0001);
        // A bound too narrow for even the truncation ellipsis is no bound at
        // all. This lets an enclosing wrapped flow relocate or hide the run.
        if ellipsis_width_in_lpxs.is_some_and(|ellipsis| available_in_lpxs < ellipsis) {
            None
        } else {
            Some(available_in_lpxs)
        }
    }

    /// Record this draw for a UI check (only called while one is collecting).
    fn note_text_run(&self, cx: &mut Cx2d, origin_in_lpxs: Point<f32>, text: &LaidoutText) {
        let Some(row) = text.rows.first() else { return };
        let Some(glyph) = row.glyphs.first() else { return };
        let scale = self.font_scale;
        let rect = rect(
            origin_in_lpxs.x as f64,
            origin_in_lpxs.y as f64,
            (text.size_in_lpxs.width * scale) as f64,
            (text.size_in_lpxs.height * scale) as f64,
        );
        let run = crate::cx_2d::TextRun {
            owner: 0,
            rect,
            font_size: glyph.font_size_in_lpxs * scale,
            cap_height: row.cap_height_in_lpxs * scale,
            truncated: text.is_truncated,
            color: [self.color.x, self.color.y, self.color.z, self.color.w],
            area: Area::Empty,
            declared_empty: false,
        };
        if let Some(sink) = cx.text_runs.as_mut() {
            sink.runs.push(crate::cx_2d::TextRun { owner: sink.owner, ..run });
        }
    }

    pub fn draw_walk_laidout(
        &mut self,
        cx: &mut Cx2d,
        walk: Walk,
        laidout_text: &LaidoutText,
    ) -> Rect {
        use crate::text::geom::{Point, Size};
        use crate::turtle;

        let walk = cx.resolve_walk(walk, ResolveAt::BeforeBegin);
        let size_in_lpxs = laidout_text.size_in_lpxs * self.font_scale;
        let max_size_in_lpxs = Size::new(
            cx.turtle()
                .max_width(walk)
                .map_or(size_in_lpxs.width, |max_width| max_width as f32),
            cx.turtle()
                .max_height(walk)
                .map_or(size_in_lpxs.height, |max_height| max_height as f32),
        );
        // The ink shift moves the glyphs inside the box the walk takes, so the box,
        // and every layout decision made from it (this call's return value included),
        // stays exactly where it was.
        let ink_shift_in_lpxs = if self.ink_centered {
            laidout_text.ink_center_offset_in_lpxs() * self.font_scale
        } else {
            0.0
        };
        // The first row's baseline as drawn: its ascender, the ink shift and the
        // glyph shift (which scales the unscaled glyph size, as `draw_glyph` does).
        let shift_y_in_lpxs = laidout_text
            .rows
            .first()
            .and_then(|row| row.glyphs.first())
            .map_or(0.0, |glyph| glyph.font_size_in_lpxs * self.temp_y_shift);
        let measured_baseline = laidout_text.rows.first().map(|row| {
            row.origin_in_lpxs.y * self.font_scale + ink_shift_in_lpxs + shift_y_in_lpxs
        });
        let turtle_rect = cx.walk_turtle(Walk {
            width: turtle::Size::Fixed(max_size_in_lpxs.width as f64),
            height: turtle::Size::Fixed(max_size_in_lpxs.height as f64),
            metrics: Metrics {
                descender: -laidout_text.rows.last().unwrap().descender_in_lpxs as f64,
                line_gap: 0.0,
                line_scale: 1.0,
            },
            baseline: match walk.baseline {
                Baseline::Auto => measured_baseline.map_or(Baseline::Auto, Baseline::At),
                declared => declared,
            },
            ..walk
        });

        if self.debug {
            let mut area = Area::Empty;
            cx.add_aligned_rect_area(&mut area, turtle_rect);
            cx.cx.debug.area(area, vec4(1.0, 1.0, 1.0, 1.0));
        }

        let origin_in_lpxs = Point::new(turtle_rect.pos.x as f32, turtle_rect.pos.y as f32);
        let runs_before = cx.text_runs.as_ref().map(|sink| sink.runs.len());
        let declared_empty = turtle_rect.size.x <= 0.0 || turtle_rect.size.y <= 0.0;
        self.draw_text(
            cx,
            Point::new(origin_in_lpxs.x, origin_in_lpxs.y + ink_shift_in_lpxs),
            laidout_text,
        );
        if let Some(before) = runs_before {
            // The run just recorded is the walk's; its area is the draw's now.
            let area = self.draw_vars.area;
            if let Some(run) = cx.text_runs.as_mut().and_then(|sink| sink.runs.get_mut(before)) {
                run.area = area;
                run.declared_empty = declared_empty;
            }
        }

        rect(
            origin_in_lpxs.x as f64,
            origin_in_lpxs.y as f64,
            size_in_lpxs.width as f64,
            size_in_lpxs.height as f64,
        )
    }

    /// Draws text within the current turtle flow, calling `f` for each laid-out row.
    /// Returns the laid out text, which also tells whether it was truncated (e.g., by
    /// `max_lines` / ellipsis).
    ///
    /// When text wraps to multiple visual rows, each row is emitted as its own
    /// `FinishedWalk` with a single-row `outer_size.y`. Between rows,
    /// `turtle_new_line_with_spacing` is called to finish the previous visual
    /// row (triggering `finish_row` → `RowAlign::Center`, etc.) and position
    /// the turtle for the next row. This lets per-row alignment work correctly
    /// when inline block widgets (pills, badges, etc.) share a visual row with
    /// text of a different height.
    pub fn draw_walk_resumable_with(
        &mut self,
        cx: &mut Cx2d,
        text_str: &str,
        mut f: impl FnMut(&mut Cx2d, Rect, f32),
    ) -> Rc<LaidoutText> {
        self.draw_walk_resumable_with_inner(cx, text_str, None, false, &mut f)
    }

    /// Like [`Self::draw_walk_resumable_with`], but invokes the callback before
    /// emitting glyphs. Use this for backgrounds that must sit behind text.
    pub fn draw_walk_resumable_with_background(
        &mut self,
        cx: &mut Cx2d,
        text_str: &str,
        mut f: impl FnMut(&mut Cx2d, Rect, f32),
    ) -> Rc<LaidoutText> {
        self.draw_walk_resumable_with_inner(cx, text_str, None, true, &mut f)
    }

    /// Like [`Self::draw_walk_resumable_with`], but draws `laidout_text` when [`Self::layout_resumable`]
    /// laid out `text_str` already.
    pub fn draw_laidout_resumable_with(
        &mut self,
        cx: &mut Cx2d,
        text_str: &str,
        laidout_text: Option<Rc<LaidoutText>>,
        mut f: impl FnMut(&mut Cx2d, Rect, f32),
    ) -> Rc<LaidoutText> {
        self.draw_walk_resumable_with_inner(cx, text_str, laidout_text, false, &mut f)
    }

    /// Like [`Self::draw_walk_resumable_with_background`], but draws `laidout_text` when
    /// [`Self::layout_resumable`] laid out `text_str` already.
    pub fn draw_laidout_resumable_with_background(
        &mut self,
        cx: &mut Cx2d,
        text_str: &str,
        laidout_text: Option<Rc<LaidoutText>>,
        mut f: impl FnMut(&mut Cx2d, Rect, f32),
    ) -> Rc<LaidoutText> {
        self.draw_walk_resumable_with_inner(cx, text_str, laidout_text, true, &mut f)
    }

    /// Lays out `text_str` where the turtle is, like [`Self::draw_walk_resumable_with`] does before drawing it.
    pub fn layout_resumable(&self, cx: &mut Cx2d, text_str: &str) -> Rc<LaidoutText> {
        // ── Layout parameters ──
        let turtle_pos = cx.turtle().pos();
        let turtle_rect = cx.turtle().inner_rect();
        let first_row_indent_in_lpxs = turtle_pos.x as f32 - turtle_rect.pos.x as f32;
        let row_height = self.resumable_first_row_min_spacing(cx);
        let wrap = matches!(cx.turtle().layout().flow, Flow::Right { wrap: true, .. });

        // ── Text layout ──
        self.layout(
            cx,
            first_row_indent_in_lpxs,
            row_height,
            Self::get_max_width_in_lpxs(turtle_rect.size.x),
            wrap,
            self.layout_align,
            text_str,
        )
    }

    /// Returns how wide [`Self::layout_resumable`] lets rows be in a turtle `inner_width` wide.
    pub fn get_max_width_in_lpxs(inner_width: f64) -> Option<f32> {
        (!inner_width.is_nan()).then_some(inner_width as f32)
    }

    fn draw_walk_resumable_with_inner(
        &mut self,
        cx: &mut Cx2d,
        text_str: &str,
        laidout_text: Option<Rc<LaidoutText>>,
        callback_before_text: bool,
        f: &mut impl FnMut(&mut Cx2d, Rect, f32),
    ) -> Rc<LaidoutText> {
        let turtle_pos = cx.turtle().pos();
        let turtle_rect = cx.turtle().inner_rect();
        let origin_in_lpxs = Point::new(turtle_rect.pos.x as f32, turtle_pos.y as f32);
        let first_row_drop = self.first_row_anchor_drop(cx);
        let text = laidout_text.unwrap_or_else(|| self.layout_resumable(cx, text_str));

        // ── Common computations ──
        let last_row = text.rows.last().unwrap();
        let new_turtle_pos = {
            let p = origin_in_lpxs
                + Size::new(
                    last_row.width_in_lpxs,
                    last_row.origin_in_lpxs.y - last_row.ascender_in_lpxs,
                ) * self.font_scale;
            dvec2(p.x as f64, p.y as f64)
        };
        let used_size_in_lpxs = text.size_in_lpxs * self.font_scale;
        let shift_y = text
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|g| g.font_size_in_lpxs * self.temp_y_shift)
            .unwrap_or(0.0);
        // A run reports its line's baseline, not its own glyphs', so scaled and shifted
        // runs keep their offsets from the line; a run outside a flow reports its own.
        let (align_row_baseline, font_scale) = (self.align_row_baseline, self.font_scale);
        let line_baseline = move |row: &LaidoutRow| -> f64 {
            align_row_baseline.map_or(
                (row.ascender_in_lpxs * font_scale + shift_y) as f64,
                |baseline| (baseline * font_scale) as f64,
            )
        };

        // ── Decide whether to use per-row glyph batching ──
        // Per-row batching gives each visual row its own AlignEntry so that
        // finish_row alignment shifts apply independently per row. This
        // requires a fresh draw (no `many_instances` reuse buffer).
        let per_row = !self.draws_wrapped_run_as_single_walk() && text.rows.len() > 1;


        if per_row {
            // ── PER-ROW path ──
            // Draw each visual row as a separate instance batch so its glyphs
            // get their own AlignEntry. Emit a FinishedWalk per row and call
            // turtle_new_line between rows so finish_row runs at each row
            // boundary — enabling RowAlign::Center to center text relative to
            // any inline widget (pill) on the same visual row.

            self.update_draw_vars(cx);
            self.glyph_depth = self.draw_depth;
            self.char_index = 0.0;
            let saved_extend_area = self.extend_area;

            for (row_idx, row) in text.rows.iter().enumerate() {
                let row_h =
                    ((row.ascender_in_lpxs - row.descender_in_lpxs) * self.font_scale) as f64;

                // Between rows: finish the previous visual row (triggers
                // finish_row → RowAlign::Center) and position for the next.
                if row_idx > 0 {
                    let ws = cx.turtle().wrap_spacing();
                    cx.turtle_new_line_with_spacing(ws);
                    self.extend_area = true;
                }

                // Compute row_origin: for row 0 (continuation row), use the
                // layouter's position (correct indent on the existing line).
                // For wrapped rows (1+), use the TURTLE's current position so
                // glyphs land where the turtle tracks — not at the layouter's
                // position which doesn't account for taller inline widgets
                // (pills) inflating the previous row's height.
                let row_origin = if row_idx == 0 {
                    origin_in_lpxs + Size::from(row.origin_in_lpxs) * self.font_scale
                } else {
                    let tp = cx.turtle().pos();
                    Point::new(
                        tp.x as f32 + row.origin_in_lpxs.x * self.font_scale,
                        tp.y as f32 + row.ascender_in_lpxs * self.font_scale,
                    )
                };
                let row_top_y = (row_origin.y - row.ascender_in_lpxs * self.font_scale) as f64;

                let row_als = cx.align_list_len();
                let (sx, ex) =
                    row_span_x_bounds_in_lpxs(row, row_idx == 0, row_idx + 1 == text.rows.len());
                let row_rect = rect(
                    (row_origin.x + sx * self.font_scale) as f64,
                    row_top_y + shift_y as f64,
                    ((ex - sx) * self.font_scale) as f64,
                    row_h,
                );

                if callback_before_text {
                    f(cx, row_rect, row.ascender_in_lpxs);
                }

                // Draw this row's glyphs as a separate aligned-instance batch.
                if let Some(mut instances) = cx.begin_many_aligned_instances(&mut self.draw_vars) {
                    self.draw_row(cx, row_origin, row, &mut instances.instances);
                    self.finish_many_instances(cx, instances);
                }

                // Update turtle allocation for this row.
                if row_idx == 0 {
                    let turtle = cx.turtle_mut();
                    turtle.move_to(dvec2(origin_in_lpxs.x as f64, origin_in_lpxs.y as f64));
                    turtle.allocate_width(used_size_in_lpxs.width as f64);
                    turtle.allocate_height(row_h);
                } else {
                    let turtle = cx.turtle_mut();
                    turtle.allocate_height(row_h);
                    turtle.allocate_width(
                        (row.width_without_hanging_in_lpxs() * self.font_scale) as f64,
                    );
                }

                // Set wrap spacing from this row's line-spacing metrics.
                cx.turtle_mut().set_wrap_spacing(
                    (row.ascender_in_lpxs * row.line_spacing_scale - row.ascender_in_lpxs) as f64,
                );

                // Call the `f` callback for this row (draws strikethrough,
                // underline, or plain area tracking).
                if !callback_before_text {
                    f(cx, row_rect, row.ascender_in_lpxs);
                }

                // Emit a per-row FinishedWalk covering this row's glyphs +
                // callback rect-areas.
                cx.emit_turtle_walk_with_role(
                    Rect {
                        pos: dvec2(row_origin.x as f64, row_top_y),
                        size: dvec2(
                            (row.width_without_hanging_in_lpxs() * self.font_scale) as f64,
                            row_h,
                        ),
                    },
                    row_als,
                    Metrics::default(),
                    self.align_row_height
                        .map(|h| (h * self.font_scale) as f64),
                    Some(line_baseline(row)),
                    crate::turtle::RowAlignRole::Shiftable,
                );
            }

            // Position turtle at end of last row for subsequent inline content.
            // pos.y is already at the last row's top (from turtle_new_line).
            // Advance pos.x past the last row's text width.
            let last = text.rows.last().unwrap();
            let end_x = cx.turtle().pos().x + (last.width_in_lpxs * self.font_scale) as f64;
            let end_y = cx.turtle().pos().y;
            cx.turtle_mut().move_to(dvec2(end_x, end_y));
            self.extend_area = saved_extend_area;
            self.flush_slug_textures_if_allowed(cx);
            note_glyph_uses(cx);
        } else {
            // ── SINGLE-WALK path (single-row text, reuse mode, or Linux/Win) ──
            // A wrapped run's rows share one batch, so the whole run drops to center its first
            // row on taller content before it. The layout already pulled the later rows up by it.
            let run_drop = if text.rows.len() > 1 { first_row_drop } else { 0.0 };
            let row_top_in_lpxs = origin_in_lpxs.y as f64;
            let origin_in_lpxs = Point::new(origin_in_lpxs.x, origin_in_lpxs.y + run_drop as f32);
            let new_turtle_pos = new_turtle_pos + dvec2(0.0, run_drop);
            let align_list_start = cx.align_list_len();
            if callback_before_text {
                for (row_index, row) in text.rows.iter().enumerate() {
                    let (sx, ex) = row_span_x_bounds_in_lpxs(
                        row,
                        row_index == 0,
                        row_index + 1 == text.rows.len(),
                    );
                    f(
                        cx,
                        rect(
                            (origin_in_lpxs.x + (row.origin_in_lpxs.x + sx) * self.font_scale)
                                as f64,
                            (origin_in_lpxs.y
                                + (row.origin_in_lpxs.y - row.ascender_in_lpxs) * self.font_scale)
                                as f64
                                + shift_y as f64,
                            ((ex - sx) * self.font_scale) as f64,
                            ((row.ascender_in_lpxs - row.descender_in_lpxs) * self.font_scale)
                                as f64,
                        ),
                        row.ascender_in_lpxs,
                    );
                }
            }

            self.draw_text(cx, origin_in_lpxs, &text);

            if !callback_before_text {
                for (row_index, row) in text.rows.iter().enumerate() {
                    let (sx, ex) = row_span_x_bounds_in_lpxs(
                        row,
                        row_index == 0,
                        row_index + 1 == text.rows.len(),
                    );
                    f(
                        cx,
                        rect(
                            (origin_in_lpxs.x + (row.origin_in_lpxs.x + sx) * self.font_scale)
                                as f64,
                            (origin_in_lpxs.y
                                + (row.origin_in_lpxs.y - row.ascender_in_lpxs) * self.font_scale)
                                as f64
                                + shift_y as f64,
                            ((ex - sx) * self.font_scale) as f64,
                            ((row.ascender_in_lpxs - row.descender_in_lpxs) * self.font_scale)
                                as f64,
                        ),
                        row.ascender_in_lpxs,
                    );
                }
            }

            let wrap_spacing = (last_row.ascender_in_lpxs * last_row.line_spacing_scale
                - last_row.ascender_in_lpxs) as f64;

            if text.rows.len() == 1 {
                let turtle = cx.turtle_mut();
                turtle.move_to(dvec2(origin_in_lpxs.x as f64, origin_in_lpxs.y as f64));
                turtle.allocate_width(used_size_in_lpxs.width as f64);
                turtle.allocate_height(used_size_in_lpxs.height as f64);
                turtle.move_to(new_turtle_pos);
                turtle.set_wrap_spacing(wrap_spacing);

                cx.emit_turtle_walk_with_role(
                    Rect {
                        pos: new_turtle_pos,
                        size: dvec2(
                            used_size_in_lpxs.width as f64,
                            used_size_in_lpxs.height as f64,
                        ),
                    },
                    align_list_start,
                    Metrics::default(),
                    self.align_row_height.map(|h| (h * self.font_scale) as f64),
                    Some(line_baseline(last_row)),
                    crate::turtle::RowAlignRole::Shiftable,
                );
            } else {
                // The turtle's row bookkeeping must see this run's internal
                // row boundaries: RowAlign shifts and row heights are computed
                // per turtle row when `finish_row` runs, and without a boundary
                // here every walk since the previous one — including content
                // that sits on an earlier visual row — is aligned against the
                // final row's height. Only the finished-walk and row
                // bookkeeping is per-row; the glyphs stay in one instance
                // batch, so no per-row shifting of this run's own rows is
                // possible and its walks carry ranges accordingly.
                let fs = self.font_scale as f64;
                let row_top = |row: &crate::text::layouter::LaidoutRow| {
                    origin_in_lpxs.y as f64
                        + (row.origin_in_lpxs.y - row.ascender_in_lpxs) as f64 * fs
                };
                let row_height = |row: &crate::text::layouter::LaidoutRow| {
                    (row.ascender_in_lpxs - row.descender_in_lpxs) as f64 * fs
                };


                let first_row = &text.rows[0];
                let turtle = cx.turtle_mut();
                turtle.move_to(dvec2(origin_in_lpxs.x as f64, row_top_in_lpxs));
                turtle.allocate_width(used_size_in_lpxs.width as f64);
                turtle.allocate_height(run_drop + row_height(first_row));

                // The first row's walk owns every align entry this run emitted
                // and is immovable — shifting it would displace the later
                // rows' glyphs, which share its instance batch. When the first
                // row holds visible text it anchors its row's center line, so
                // a taller inline item beside it centers on the text; when it
                // holds nothing visible — no glyphs, or only whitespace (a
                // continuation that wrapped immediately, often with a single
                // leading space fitting the line's slack) — the walk is inert,
                // so the row of preceding content keeps its normal alignment
                // instead of anchoring to an invisible line.
                let first_row_role = if first_row.text.trim().is_empty() {
                    crate::turtle::RowAlignRole::Fixed
                } else {
                    crate::turtle::RowAlignRole::Anchor
                };
                cx.emit_turtle_walk_with_role(
                    Rect {
                        pos: dvec2(origin_in_lpxs.x as f64, row_top_in_lpxs),
                        size: dvec2(
                            (first_row.width_without_hanging_in_lpxs() * self.font_scale) as f64,
                            run_drop + row_height(first_row),
                        ),
                    },
                    align_list_start,
                    Metrics::default(),
                    // Padding the centering height by the drop on both sides keeps the row's
                    // center on the dropped text's center.
                    self.align_row_height
                        .map(|h| (h * self.font_scale) as f64 + 2.0 * run_drop),
                    Some(run_drop + line_baseline(first_row)),
                    first_row_role,
                );

                for row in &text.rows[1..] {
                    // Finishing a row can forgive part of its height, so rather than trusting
                    // the advance we put the turtle right on this row's glyphs, which can't move.
                    cx.turtle_new_line();
                    let x = cx.turtle().pos().x;
                    cx.turtle_mut().move_to(dvec2(x, row_top(row)));
                    cx.turtle_mut().allocate_height(row_height(row));
                }

                let turtle = cx.turtle_mut();
                turtle.move_to(new_turtle_pos);
                turtle.set_wrap_spacing(wrap_spacing);

                // The last row's walk carries an empty align range: this run's
                // glyphs live in the first row's walk and must not be shifted
                // again when the last row finishes. Because those glyphs can
                // never move, the walk anchors the row's center line — a
                // taller item that joins this row (an inline pill) centers on
                // the text instead of dragging the row's center below it.
                let empty_range = cx.align_list_len();
                cx.emit_turtle_walk_with_role(
                    Rect {
                        pos: new_turtle_pos,
                        size: dvec2(
                            (last_row.width_without_hanging_in_lpxs() * self.font_scale) as f64,
                            row_height(last_row),
                        ),
                    },
                    empty_range,
                    Metrics::default(),
                    // Center on the line's height like the first row does, so a scaled
                    // run (code, sub/superscript) doesn't drag the row's center line.
                    self.align_row_height
                        .map(|h| (h * self.font_scale) as f64)
                        .or(Some(row_height(last_row))),
                    Some(line_baseline(last_row)),
                    crate::turtle::RowAlignRole::Anchor,
                );
            }
        }

        text
    }

    /// The floor a resumable run passes to the layouter under Center or Baseline wrapping: how
    /// far the current row reaches below the run's first-row top (`font_scale` divided out), so
    /// its second row clears taller inline content. Every layout of a run must pass this value.
    pub fn resumable_first_row_min_spacing(&self, cx: &Cx2d) -> f32 {
        match cx.turtle().layout().flow {
            Flow::Right {
                wrap: true,
                row_align: crate::turtle::RowAlign::Center,
                ..
            } => {
                // The per-row path finishes this run's first row like any other: the row is as
                // tall as its tallest item and the text centers on it, so the floor is the row's
                // box measured from the centered text's top; the layouter adds the wrap gap.
                let row_height = cx.turtle().row_height();
                let text_row_height = self
                    .align_row_height
                    .map(|h| (h * self.font_scale) as f64)
                    .unwrap_or(row_height);
                let centering = ((row_height - text_row_height) * 0.5).max(0.0);
                ((row_height - centering) / self.font_scale.max(0.0001) as f64) as f32
            }
            Flow::Right {
                wrap: true,
                row_align: crate::turtle::RowAlign::Baseline,
                ..
            } => {
                // The per-row path seats this run's first row on the row's line, so the next
                // row must clear whatever hangs deepest below that line.
                let Some(baseline) = self.align_row_baseline else {
                    return 0.0;
                };
                let fs = self.font_scale.max(0.0001) as f64;
                ((baseline as f64 * fs + cx.row_baseline_descent()) / fs) as f32
            }
            _ => 0.0,
        }
    }

    /// Whether a wrapped run draws as one immovable batch. The per-row path (macOS, iOS,
    /// Android, web) aligns each row on its own and needs a fresh draw.
    fn draws_wrapped_run_as_single_walk(&self) -> bool {
        self.many_instances.is_some()
    }

    /// How far a single-walk run's first row must sit below the turtle row's top so that
    /// taller content before it on the row can align to it (see `Cx2d::row_anchor_drop`).
    fn first_row_anchor_drop(&self, cx: &Cx2d) -> f64 {
        if !self.draws_wrapped_run_as_single_walk() {
            return 0.0;
        }
        self.align_row_height.map_or(0.0, |height| {
            cx.row_anchor_drop(
                (height * self.font_scale) as f64,
                self.align_row_baseline.map(|baseline| (baseline * self.font_scale) as f64),
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn layout(
        &self,
        cx: &mut Cx,
        first_row_indent_in_lpxs: f32,
        first_row_min_line_spacing_below_in_lpxs: f32,
        max_width_in_lpxs: Option<f32>,
        wrap: bool,
        align: Align,
        text: &str,
    ) -> Rc<LaidoutText> {
        let (indent, spacing) = (first_row_indent_in_lpxs, first_row_min_line_spacing_below_in_lpxs);
        self.layout_with(cx, true, indent, spacing, max_width_in_lpxs, wrap, align, text)
    }

    /// Like [`Self::layout`], but the font system keeps neither the layout nor the shapes of its
    /// text: for a text that changes on every draw (a live readout), which would only fill the
    /// caches. Missing-glyph font discovery (system fallback or lazy font load) can still
    /// invalidate existing caches so glyphs stay accurate. Keep the result to draw it again.
    #[allow(clippy::too_many_arguments)]
    pub fn layout_uncached(
        &self,
        cx: &mut Cx,
        first_row_indent_in_lpxs: f32,
        first_row_min_line_spacing_below_in_lpxs: f32,
        max_width_in_lpxs: Option<f32>,
        wrap: bool,
        align: Align,
        text: &str,
    ) -> Rc<LaidoutText> {
        let (indent, spacing) = (first_row_indent_in_lpxs, first_row_min_line_spacing_below_in_lpxs);
        self.layout_with(cx, false, indent, spacing, max_width_in_lpxs, wrap, align, text)
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_with(
        &self,
        cx: &mut Cx,
        cached: bool,
        first_row_indent_in_lpxs: f32,
        first_row_min_line_spacing_below_in_lpxs: f32,
        max_width_in_lpxs: Option<f32>,
        wrap: bool,
        align: Align,
        text: &str,
    ) -> Rc<LaidoutText> {
        let (fonts, pending_emoji) = self.text_style.font_family.ensure_fonts_for_text(cx, text);
        let relayout = |cx: &mut Cx| {
            self.layout_loaded(
                cx,
                cached,
                first_row_indent_in_lpxs,
                first_row_min_line_spacing_below_in_lpxs,
                max_width_in_lpxs,
                wrap,
                align,
                text,
            )
        };
        let mut laidout = relayout(cx);
        let family_id = self.text_style.font_family_id();
        if !laidout.has_missing_glyph && !fonts.borrow_mut().bundled_drew_unasked(family_id, &laidout) {
            return laidout;
        }
        // A glyph the family's own faces miss comes from, in the order the
        // font set says: the family's lazy bundled CJK or emoji face (read
        // here, a memory map), and the OS's own font for that script
        // (Devanagari, Arabic, Thai, ... in a Latin theme; with a `System`
        // set also CJK and emoji, before the bundled faces). Laid out again
        // at once, the text shows the real glyph on this very frame.
        let system_first = cx.font_set().prefers_system_fonts();
        // Under a `System` set the OS is asked first: while its font index is
        // still being built (Linux, started with the fonts, some ms) the
        // glyph waits for it instead of opening a bundled face it may not need.
        if system_first && !fonts.borrow_mut().system_fallback.index_ready() {
            return laidout;
        }
        for system in [system_first, !system_first] {
            let started = Cx::time_now();
            let found = if system {
                // An asynchronous emoji resource will redraw when it arrives. Other
                // scripts in the same layout can use the OS immediately.
                let other;
                let system_text = if pending_emoji {
                    other = text.graphemes(true).filter(|g| !needs_emoji_presentation(g)).collect::<String>();
                    &other
                } else {
                    text
                };
                fonts.borrow_mut().request_system_fallback(family_id, system_text)
            } else {
                // Only what is still missing: an emoji the OS already drew
                // does not bring in the bundled emoji face. Each missing grapheme
                // goes whole, once: a keycap's mark is asked for with its `#`.
                let missing: String = laidout.rows.iter().flat_map(|row| row.graphemes_of(|glyph| glyph.is_missing())).collect();
                self.text_style.font_family.request_lazy_fonts_for_glyph_miss(cx, &missing)
            };
            if !found {
                continue;
            }
            laidout = relayout(cx);
            if !system {
                log!(
                    "lazy font face loaded and text laid out again in {:.2} ms",
                    (Cx::time_now() - started) * 1000.0
                );
            }
            cx.redraw_all();
            if !laidout.has_missing_glyph {
                break;
            }
        }
        laidout
    }

    #[allow(clippy::too_many_arguments)]
    fn layout_loaded(
        &self,
        cx: &mut Cx,
        cached: bool,
        first_row_indent_in_lpxs: f32,
        first_row_min_line_spacing_below_in_lpxs: f32,
        max_width_in_lpxs: Option<f32>,
        wrap: bool,
        align: Align,
        text: &str,
    ) -> Rc<LaidoutText> {
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let mut fonts = fonts.borrow_mut();

        let params = BorrowedLayoutParams {
            text,
            style: Style {
                font_family_id: self.text_style.font_family.to_font_family_id(),
                font_size_in_pts: self.text_style.font_size,
                color: None,
            },
            options: LayoutOptions {
                first_row_indent_in_lpxs,
                first_row_min_line_spacing_below_in_lpxs,
                max_width_in_lpxs,
                wrap,
                align: align.x as f32,
                line_spacing_scale: self.text_style.line_spacing,
                flow_wrap_spacing_in_lpxs: self.flow_wrap_spacing_in_lpxs,
                max_rows: if self.max_lines > 0 {
                    Some(self.max_lines)
                } else {
                    None
                },
                ellipsis: self.text_overflow == TextOverflow::Ellipsis,
                line_break_before: self.line_break_before,
                line_break_after: self.line_break_after,
                trailing_glue_width_in_lpxs: self.trailing_glue_width_in_lpxs,
                is_start_reserved: self.is_start_reserved,
                following_room_in_lpxs: self.following_room_in_lpxs,
            },
        };
        let laidout = if cached {
            fonts.get_or_layout(params)
        } else {
            fonts.get_or_layout(UncachedLayoutParams(params))
        };
        drop(fonts);
        laidout
    }

    fn draw_text(&mut self, cx: &mut Cx2d, origin_in_lpxs: Point<f32>, text: &LaidoutText) {
        if cx.text_runs.is_some() {
            self.note_text_run(cx, origin_in_lpxs, text);
        }
        {
            // An open batch ran update_draw_vars when it began, as for rasterized glyphs.
            if let Some(mut instances) = self.many_instances.take() {
                self.glyph_depth = self.draw_depth;
                for row in &text.rows {
                    self.draw_row(
                        cx,
                        origin_in_lpxs + Size::from(row.origin_in_lpxs) * self.font_scale,
                        row,
                        &mut instances.instances,
                    );
                }
                self.many_instances = Some(instances);
                note_glyph_uses(cx);
                return;
            }
            self.update_draw_vars(cx);
            let Some(mut instances) = cx.begin_many_aligned_instances(&mut self.draw_vars) else {
                return;
            };
            self.glyph_depth = self.draw_depth;
            self.char_index = 0.0;
            for row in &text.rows {
                self.draw_row(
                    cx,
                    origin_in_lpxs + Size::from(row.origin_in_lpxs) * self.font_scale,
                    row,
                    &mut instances.instances,
                );
            }
            self.flush_slug_textures_if_allowed(cx);
            self.finish_many_instances(cx, instances);
            note_glyph_uses(cx);
        }
    }

    fn flush_slug_textures_if_allowed(&mut self, cx: &mut Cx2d) {
        if self.slug_flush_defer_depth != 0 {
            return;
        }
        self.flush_slug_textures_if_needed(cx);
    }

    fn flush_slug_textures_if_needed(&mut self, cx: &mut Cx2d) {
        if self.pending_slug_flush_generation == 0 {
            return;
        }
        let fonts = cx.fonts.clone();
        let mut fonts = fonts.borrow_mut();
        if fonts.slug_uploaded_generation() < self.pending_slug_flush_generation {
            fonts.flush_slug_textures(cx.cx);
        }
        if fonts.slug_uploaded_generation() >= self.pending_slug_flush_generation {
            self.pending_slug_flush_generation = 0;
        }
    }

    fn finish_many_instances(&mut self, cx: &mut Cx2d, instances: ManyInstances) {
        let new_area = cx.end_many_instances(instances);
        let old_area = self.draw_vars.area;
        if self.extend_area {
            let extended = old_area.extend_with(cx, new_area);
            self.draw_vars.area = cx.update_area_refs(old_area, extended);
        } else {
            self.draw_vars.area = cx.update_area_refs(old_area, new_area);
        }
    }

    pub(crate) fn update_draw_vars(&mut self, cx: &mut Cx2d) {
        // The uniforms below are written by position, which the compile would fill over.
        self.draw_vars.ensure_shader_ready(cx.cx.cx);
        self.draw_vars.append_group_id = cx.draw_call_group_content().0;
        let fonts = cx.fonts.borrow();
        let rasterizer = fonts.rasterizer().borrow();
        let sdfer_settings = rasterizer.sdfer().settings();
        self.draw_vars.fit_dyn_uniforms(2);
        self.draw_vars.dyn_uniforms[0] = sdfer_settings.radius;
        self.draw_vars.dyn_uniforms[1] = sdfer_settings.cutoff;
        self.draw_vars.texture_slots[0] = Some(fonts.grayscale_texture().clone());
        self.draw_vars.texture_slots[1] = Some(fonts.color_texture().clone());
        self.draw_vars.texture_slots[2] = Some(fonts.msdf_texture().clone());
        {
            self.draw_vars.texture_slots[3] = Some(fonts.slug_curve_texture().clone());
            self.draw_vars.texture_slots[4] = Some(fonts.slug_band_texture().clone());

            // The camera itself is read by the shader at render time
            // (`slug_dilate`); only the viewport is the draw's.
            let viewport = cx.current_pass_size();
            let dpi_factor = cx.current_dpi_factor() as f32;
            let viewport_px = [
                (viewport.x as f32 * dpi_factor).max(1.0),
                (viewport.y as f32 * dpi_factor).max(1.0),
            ];

            self.draw_vars
                .set_uniform(cx.cx, id!(slug_viewport_px), &viewport_px);
        }
        drop(rasterizer);
        drop(fonts);
        self.cached_aa_pad_px = self.get_aa_pad_px(cx.cx);
    }

    fn draw_debug_row_guides(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        row: &LaidoutRow,
    ) {
        if !self.debug {
            return;
        }

        let width_in_lpxs = row.width_in_lpxs * self.font_scale;
        let mut area = Area::Empty;
        cx.add_aligned_rect_area(
            &mut area,
            rect(
                origin_in_lpxs.x as f64,
                (origin_in_lpxs.y - row.ascender_in_lpxs * self.font_scale) as f64,
                width_in_lpxs as f64,
                1.0,
            ),
        );
        cx.cx.debug.area(area, vec4(1.0, 0.0, 0.0, 1.0));
        let mut area = Area::Empty;
        cx.add_aligned_rect_area(
            &mut area,
            rect(
                origin_in_lpxs.x as f64,
                origin_in_lpxs.y as f64,
                width_in_lpxs as f64,
                1.0,
            ),
        );
        cx.cx.debug.area(area, vec4(0.0, 1.0, 0.0, 1.0));
        let mut area = Area::Empty;
        cx.add_aligned_rect_area(
            &mut area,
            rect(
                origin_in_lpxs.x as f64,
                (origin_in_lpxs.y - row.descender_in_lpxs * self.font_scale) as f64,
                width_in_lpxs as f64,
                1.0,
            ),
        );
        cx.cx.debug.area(area, vec4(0.0, 0.0, 1.0, 1.0));
    }

    fn draw_row(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        row: &LaidoutRow,
        out_instances: &mut RecordingBuffer,
    ) {
        if cx.glyph_capture.is_some() {
            self.draw_captured_row(cx, origin_in_lpxs, row, out_instances);
            return;
        }
        let aa_pad_in_lpxs = (self.cached_aa_pad_px / cx.current_dpi_factor() as f32).max(0.0);
        for glyph in &row.glyphs {
            self.draw_glyph(
                cx,
                origin_in_lpxs + Size::from(glyph.origin_in_lpxs) * self.font_scale,
                glyph,
                aa_pad_in_lpxs,
                out_instances,
            );
        }
        self.draw_debug_row_guides(cx, origin_in_lpxs, row);
    }

    // Out of line, so `draw_row` stays the same small loop when no capture is on.
    #[cold]
    #[inline(never)]
    fn draw_captured_row(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        row: &LaidoutRow,
        out_instances: &mut RecordingBuffer,
    ) {
        let Some(mut capture) = cx.glyph_capture.take() else {
            return;
        };
        let plain = capture.is_plain(self.draw_vars.draw_shader_id);
        let recorded = capture.begin_row(
            cx,
            rect(
                origin_in_lpxs.x as f64,
                (origin_in_lpxs.y - row.ascender_in_lpxs * self.font_scale) as f64,
                (row.width_in_lpxs * self.font_scale) as f64,
                // The descender is negative: below the baseline.
                ((row.ascender_in_lpxs - row.descender_in_lpxs) * self.font_scale) as f64,
            ),
            &row.text,
            plain,
        );
        let aa_pad_in_lpxs = (self.cached_aa_pad_px / cx.current_dpi_factor() as f32).max(0.0);
        for (group, text, _) in row.glyph_clusters() {
            for glyph in group {
                let origin = origin_in_lpxs + Size::from(glyph.origin_in_lpxs) * self.font_scale;
                let (face, embeddable) = capture.face(&glyph.font);
                let embeddable = embeddable && !glyph.is_web_fallback();
                let skipped = plain && embeddable;
                let color = glyph.color.map_or(self.color, |color| {
                    vec4(color.r as f32, color.g as f32, color.b as f32, color.a as f32) / 255.0
                });
                if let Some(row) = recorded {
                    capture.push_glyph(row, CapturedGlyph {
                        face,
                        id: glyph.id,
                        x: origin.x + glyph.offset_in_lpxs() * self.font_scale,
                        baseline: origin.y + self.temp_y_shift * glyph.font_size_in_lpxs,
                        size: glyph.font_size_in_lpxs * self.font_scale,
                        color: [color.x, color.y, color.z, color.w],
                        text: text.clone(),
                        rtl: glyph.direction == Direction::Rtl,
                        in_pixels: !skipped,
                    });
                }
                if skipped {
                    // A glyph's colour remains the draw's colour for subsequent glyphs.
                    self.color = color;
                } else {
                    self.draw_glyph(cx, origin, glyph, aa_pad_in_lpxs, out_instances);
                }
            }
        }
        self.draw_debug_row_guides(cx, origin_in_lpxs, row);
        cx.glyph_capture = Some(capture);
    }

    fn resolve_glyph(&mut self, cx: &mut Cx2d, glyph: &LaidoutGlyph) -> Option<PreparedGlyph> {
        // Scale in layout space first, as in prepared runs and async labels.
        // Reordering this product can change the strike at a size boundary.
        let font_size_in_dpxs =
            glyph.font_size_in_lpxs * self.font_scale.max(0.01) * cx.current_dpi_factor() as f32;
        let (prepared, upload_generation) =
            prepare_glyph(cx, glyph, font_size_in_dpxs, self.force_slug);
        self.pending_slug_flush_generation = self.pending_slug_flush_generation.max(upload_generation);
        prepared
    }

    fn draw_glyph(
        &mut self,
        cx: &mut Cx2d,
        origin_in_lpxs: Point<f32>,
        glyph: &LaidoutGlyph,
        aa_pad_in_lpxs: f32,
        output: &mut RecordingBuffer,
    ) {
        use crate::text::geom::Point;
        let glyph_origin = Point::new(
            origin_in_lpxs.x + glyph.offset_in_lpxs() * self.font_scale,
            origin_in_lpxs.y,
        );

        match self.resolve_glyph(cx, glyph) {
            Some(PreparedGlyph::Slug(slug_glyph)) => {
                self.draw_slug_glyph(
                    glyph_origin,
                    glyph.font_size_in_lpxs,
                    glyph.color,
                    slug_glyph,
                    aa_pad_in_lpxs,
                    output,
                );
            }
            Some(PreparedGlyph::Raster(rasterized_glyph)) => self.draw_rasterized_glyph(
                glyph_origin,
                glyph.font_size_in_lpxs,
                glyph.color,
                rasterized_glyph,
                output,
            ),
            None => {}
        }
    }

    fn draw_slug_glyph(
        &mut self,
        origin_in_lpxs: Point<f32>,
        font_size_in_lpxs: f32,
        color: Option<Color>,
        glyph: crate::text::slug_atlas::SlugGlyphInfo,
        aa_pad_in_lpxs: f32,
        output: &mut RecordingBuffer,
    ) {
        let bounds_in_lpxs = TextRect::new(
            Point::new(
                origin_in_lpxs.x + glyph.origin_in_ems.x * font_size_in_lpxs * self.font_scale,
                origin_in_lpxs.y
                    + (-glyph.origin_in_ems.y - glyph.size_in_ems.height)
                        * font_size_in_lpxs
                        * self.font_scale,
            ),
            Size::new(
                glyph.size_in_ems.width * font_size_in_lpxs * self.font_scale,
                glyph.size_in_ems.height * font_size_in_lpxs * self.font_scale,
            ),
        );

        self.rect_pos = vec2(
            bounds_in_lpxs.origin.x - aa_pad_in_lpxs,
            bounds_in_lpxs.origin.y - aa_pad_in_lpxs,
        ) + vec2(0.0, self.temp_y_shift * font_size_in_lpxs);
        self.baseline_y = origin_in_lpxs.y + self.temp_y_shift * font_size_in_lpxs - self.rect_pos.y;
        self.rect_size = vec2(
            bounds_in_lpxs.size.width + aa_pad_in_lpxs * 2.0,
            bounds_in_lpxs.size.height + aa_pad_in_lpxs * 2.0,
        );
        if let Some(color) = color {
            self.color = vec4(
                color.r as f32,
                color.g as f32,
                color.b as f32,
                color.a as f32,
            ) / 255.0;
        }
        self.texture_index = 3.0;
        self.atlas_plane = glyph.fill_flags as f32;
        self.atlas_min = vec2(glyph.curve_offset as f32, glyph.curve_count as f32);
        self.atlas_max = vec2(glyph.band_offset as f32, glyph.band_count as f32);
        let slice = self.draw_vars.as_slice();

        output.extend_from_slice(slice);
        self.glyph_depth += 0.000001;
        self.char_index += 1.0;
    }

    fn draw_rasterized_glyph(
        &mut self,
        origin_in_lpxs: Point<f32>,
        font_size_in_lpxs: f32,
        color: Option<Color>,
        glyph: RasterizedGlyph,
        output: &mut RecordingBuffer,
    ) {
        let texture_index = match glyph.atlas_kind {
            AtlasKind::Grayscale => 0.0,
            // Below -1 (unresolved), the distance to -1 is the phase count.
            AtlasKind::Coverage { phases } => -1.0 - phases as f32,
            AtlasKind::Color => 1.0,
            AtlasKind::Msdf => 2.0,
            AtlasKind::Unresolved => -1.0,
        };

        let atlas_image_bounds = glyph.atlas_image_bounds;
        let (atlas_min, atlas_max) = if glyph.atlas_kind == AtlasKind::Unresolved {
            // The image bounds below still describe the full glyph; the shader samples only
            // the reserved transparent texel, even before we know the host atlas dimensions.
            (Point::new(0, 0), Point::new(0, 0))
        } else {
            (atlas_image_bounds.min(), atlas_image_bounds.max())
        };

        let atlas_image_padding = glyph.atlas_image_padding;
        let atlas_image_size = atlas_image_bounds.size;
        let origin_in_dpxs = glyph.origin_in_dpxs;
        let bounds_in_dpxs = TextRect::new(
            Point::new(
                origin_in_dpxs.x - atlas_image_padding as f32,
                -origin_in_dpxs.y - atlas_image_size.height as f32 + (atlas_image_padding as f32),
            ),
            Size::new(
                atlas_image_size.width as f32,
                atlas_image_size.height as f32,
            ),
        );
        let bounds_in_lpxs = bounds_in_dpxs.apply_transform(
            Transform::from_scale_uniform(font_size_in_lpxs / glyph.dpxs_per_em * self.font_scale)
                .translate(origin_in_lpxs.x, origin_in_lpxs.y),
        );

        self.rect_pos = vec2(bounds_in_lpxs.origin.x, bounds_in_lpxs.origin.y)
            + vec2(0.0, self.temp_y_shift * font_size_in_lpxs);
        self.baseline_y = origin_in_lpxs.y + self.temp_y_shift * font_size_in_lpxs - self.rect_pos.y;
        self.rect_size = vec2(bounds_in_lpxs.size.width, bounds_in_lpxs.size.height);
        if let Some(color) = color {
            self.color = vec4(
                color.r as f32,
                color.g as f32,
                color.b as f32,
                color.a as f32,
            ) / 255.0;
        }
        self.texture_index = texture_index;
        self.atlas_plane = glyph.atlas_plane as f32;
        self.atlas_min = vec2(atlas_min.x as f32, atlas_min.y as f32);
        self.atlas_max = vec2(atlas_max.x as f32, atlas_max.y as f32);
        let slice = self.draw_vars.as_slice();

        output.extend_from_slice(slice);
        self.glyph_depth += 0.000001;
        self.char_index += 1.0;
    }

    /// Resets the character index counter to 0. Call this before drawing text
    /// when you want to track character positions for animation effects.
    pub fn reset_char_index(&mut self) {
        self.char_index = 0.0;
    }

    /// Sets the total_chars instance value on all instances in the area after drawing is complete.
    /// This allows the shader to know how many characters are in the buffer
    /// for fade-in animation effects.
    pub fn set_total_chars(&mut self, cx: &mut Cx, total: f32) {
        self.draw_vars
            .set_instance_on_area(cx, id!(total_chars), &[total]);
    }

    /// What this text drew (hit-tests and widget queries read it).
    pub fn area(&self) -> Area {
        self.draw_vars.area
    }

    #[track_caller]
    pub fn redraw_areas(&self, cx: &mut Cx) {
        self.draw_vars.area.redraw(cx);
    }

    #[track_caller]
    pub fn redraw(&self, cx: &mut Cx) {
        self.redraw_areas(cx);
    }

    pub fn new_draw_call(&mut self, cx: &mut Cx2d) {
        self.update_draw_vars(cx);
        cx.new_draw_call(&mut self.draw_vars);
    }

    pub fn append_to_draw_call(&mut self, cx: &mut Cx2d) {
        cx.append_to_draw_call(&mut self.draw_vars);
    }

    pub fn get_aa_pad_px(&self, cx: &mut Cx) -> f32 {
        let mut value = [0.0];
        self.draw_vars
            .get_uniform(cx, id!(aa_pad_px), &mut value);
        value[0]
    }
}


#[derive(Debug, Clone, Script, ScriptHook)]
pub struct TextStyle {
    #[live]
    pub font_family: FontFamily,
    #[live(10.0)]
    pub font_size: f32,
    #[live(1.0)]
    pub line_spacing: f32,
    /// A vertical offset applied when drawing text, as a fraction of the font size.
    /// Positive values shift text downward, useful for aligning baselines when
    /// mixing fonts with different vertical metrics (e.g., code font with regular text).
    #[live(0.0)]
    pub top_drop: f32,
}

#[derive(Debug, Clone, Script, ScriptHook)]
pub struct FontMember {
    #[live]
    pub res: Option<ScriptHandleRef>,
    #[live]
    pub asc: f32,
    #[live]
    pub desc: f32,
    /// Positive values map to the OpenType `wght` axis. `0.0` keeps the font default.
    #[live(0.0)]
    pub weight: f32,
    /// Any other variable-font axes, as `"wdth 125 slnt -8 GRAD 50"`
    /// (four-letter tag, value; axes the font lacks are ignored).
    #[live]
    pub axes: String,
    /// `1` = CJK and `2` = emoji. A glyph miss or explicit/default emoji
    /// presentation requests a lazy face. Zero keeps the ordinary eager behavior.
    #[live(0.0)]
    pub lazy: f32,
    /// An installed font by family name instead of a packaged `res`:
    /// `FontMember{system: "Menlo"}`, `"Segoe UI"`, or `"system-ui"` for the
    /// OS's own UI face. `weight` (CSS, 400 when 0) and `italic` pick the
    /// face. Not installed, the member is left out and the family draws
    /// with its other members.
    #[live]
    pub system: String,
    #[live]
    pub italic: bool,
    /// Look the `system` font up when text of this family is first drawn, instead of as soon as
    /// the family is applied: for a style most text never uses.
    #[live]
    pub on_demand: bool,
}

#[derive(Debug, Clone, Script)]
pub struct FontFamily {
    #[rust]
    id: LiveId,
    #[rust]
    members: Rc<[FontMemberDef]>,
    #[rust]
    diagnostic_role: Rc<str>,
    #[rust]
    diagnostic_set: Rc<str>,
    /// The family, fonts generation and resource generation we last found all our fonts loaded for,
    /// shared by every clone.
    #[rust]
    loaded_fonts_generation: Rc<Cell<Option<(FontFamilyId, u64, u64)>>>,
}

// `loaded_fonts_generation` is only a cache, so it never makes two families differ.
impl PartialEq for FontFamily {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.members == other.members
            && self.diagnostic_role == other.diagnostic_role
            && self.diagnostic_set == other.diagnostic_set
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FontMemberDef {
    preloaded: Option<FontId>,
    // The family can outlive the script object it was read from. Keep its
    // resource rooted until deferred loading and every later draw are done.
    handle: Option<ScriptHandleRef>,
    resource_path: String,
    id: String,
    asc: f32,
    desc: f32,
    weight: f32,
    /// Variable-axis values as (tag, value); `wght` rides in `weight`.
    variations: Vec<(u32, f32)>,
    lazy: Option<LazyFontFamily>,
    /// An installed face by family name (`resource_path` is then
    /// `system:<name>`, an id only).
    system: Option<SystemFaceKey>,
}

/// Axis values from `"wdth 125 slnt -8"`: pairs of a tag of up to four
/// characters (padded with spaces) and a number; malformed pairs are
/// skipped.
pub fn parse_font_axes(text: &str) -> Vec<(u32, f32)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    words
        .chunks(2)
        .filter_map(|pair| {
            let [tag, value] = pair else { return None };
            let b = tag.as_bytes();
            if b.is_empty() || b.len() > 4 {
                return None;
            }
            let mut t = [b' '; 4];
            t[..b.len()].copy_from_slice(b);
            let v: f32 = value.parse().ok()?;
            v.is_finite().then_some((u32::from_be_bytes(t), v))
        })
        .collect()
}

impl FontFamily {
    pub fn with_prepended_fonts(&self, ids: &[FontId]) -> FontFamily {
        if ids.is_empty() { return self.clone(); }
        let mut members: Vec<_> = ids.iter().map(|&id| FontMemberDef {
            preloaded: Some(id), id: format!("web:{id:?}"), ..Default::default()
        }).collect();
        members.extend_from_slice(&self.members);
        let mut out = self.clone();
        out.id = family_id_of(&members);
        out.members = members.into();
        out.loaded_fonts_generation = Default::default();
        out
    }

    fn to_font_family_id(&self) -> FontFamilyId {
        (self.id.0).into()
    }

    /// The first member's ascender adjustment (`asc`, in ems; negative
    /// raises the glyphs): where the layout puts the baseline against the
    /// font's own ascender, for drawing the same text another way (glyph
    /// outlines) in the same place.
    pub fn ascender_fudge_in_ems(&self) -> f32 {
        self.members.first().map_or(0.0, |member| member.asc)
    }

    /// This family read at other variable-axis values: every member takes
    /// `axes` (`(tag, value)`, e.g. `wdth` 125.0; a `wght` value is the
    /// member's weight), on top of its own. A font without an axis ignores
    /// it. The result is its own family (its own id and font cache), so a
    /// caller animating an axis should step its values (whole units) and
    /// keep the families it made.
    pub fn with_axes(&self, axes: &[(u32, f32)]) -> FontFamily {
        const WGHT: u32 = u32::from_be_bytes(*b"wght");
        let mut out = self.clone();
        // Its own family, so it keeps its own record of when its fonts were loaded.
        out.loaded_fonts_generation = Default::default();
        let mut members = out.members.to_vec();
        for member in &mut members {
            for &(tag, value) in axes {
                if !value.is_finite() {
                    continue;
                }
                if tag == WGHT {
                    member.weight = value;
                    continue;
                }
                match member.variations.iter_mut().find(|(t, _)| *t == tag) {
                    Some(slot) => slot.1 = value,
                    None => member.variations.push((tag, value)),
                }
            }
            member.variations.sort_by_key(|(t, _)| *t);
        }
        out.id = family_id_of(&members);
        out.members = members.into();
        out
    }

    /// Stable logical member names in fallback order.
    pub fn member_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.members.iter().map(|member| member.id.as_str())
    }

    fn update_font_definitions(&self, cx: &mut Cx, fonts: &mut Fonts) {
        let (mut font_ids, mut lazy_ids, system_first) = (Vec::new(), Vec::new(), cx.font_set().prefers_system_fonts());
        let mut expected_member_count = 0;
        let family_id = self.to_font_family_id();

        for member in self.members.iter() {
            if let Some(lazy) = member.lazy {
                if !fonts.lazy_font_is_requested(family_id, lazy) {
                    continue;
                }
            }
            let font_id = font_member_font_id(member);
            // A member whose resource this process can never read (a font
            // the build's font set leaves out, an asset missing from the
            // package) is out of the family for good. Counted, it would keep
            // the family incomplete, and an incomplete family is redefined
            // on every frame: the layout cache emptied, every text laid out
            // again, the missing asset opened again.
            if fonts.is_font_unavailable(font_id) {
                continue;
            }

            if let Some(id) = member.preloaded {
                if fonts.is_font_known(id) {
                    expected_member_count += 1;
                    font_ids.push(id);
                }
                continue;
            }
            if let Some(key) = &member.system {
                if !fonts.is_font_known(font_id) {
                    match system_faces::lookup(cx, key) {
                        // Counted: the family stays incomplete and is defined
                        // again on the redraw the answer brings.
                        SystemFaceState::Pending => {}
                        SystemFaceState::Missing => {
                            fonts.note_font_unavailable(font_id);
                            continue;
                        }
                        SystemFaceState::Found(face) => match HostBuf::from_file_mmap_or_read(&face.path) {
                            Ok(data) => fonts.define_font(
                                font_id,
                                FontDefinition {
                                    data,
                                    index: face.index,
                                    ascender_fudge_in_ems: member.asc,
                                    descender_fudge_in_ems: member.desc,
                                    weight: font_member_weight(member),
                                    variations: member.variations.clone(),
                                },
                            ),
                            Err(error) => {
                                if fonts.note_font_unavailable(font_id) {
                                    error!("system font {:?} ({}) cannot be read: {error}", key.name, face.path.display());
                                }
                                continue;
                            }
                        },
                    }
                }
                expected_member_count += 1;
                if fonts.is_font_known(font_id) {
                    font_ids.push(font_id);
                }
                continue;
            }

            if !fonts.is_font_known(font_id) {
                let font_data = if member.lazy.is_some() && font_files::OPENING_READS_THE_FILE {
                    match system_faces::open_file(cx, &member.resource_path) {
                        Poll::Ready(data) => data,
                        // Counted: the family is defined again on the redraw the file brings.
                        Poll::Pending => {
                            expected_member_count += 1;
                            continue;
                        }
                    }
                } else {
                    font_files::open(&member.resource_path).ok()
                }.or_else(|| cx.get_resource_font_bytes_by_path(&member.resource_path));
                crate::trace!(
                    "font",
                    "family={:?} member={} path={:?} bytes={:?}",
                    self.id.0,
                    member.id,
                    member.resource_path,
                    font_data.as_ref().map(|d| d.len())
                );

                if let Some(data) = font_data {
                    if std::env::var_os("MAKEPAD_TRACE_FONT_LOAD").is_some() {
                        log!("font load: member={} path={} id={:?} bytes={}", member.id, member.resource_path, font_id, data.len());
                    }
                    // A damaged or foreign file leaves the family like a missing
                    // one: said once and never opened again, instead of a panic
                    // where shaping first opens the face.
                    if FontFace::from_data_and_index(data.clone(), 0).is_none() {
                        if fonts.note_font_unavailable(font_id) && fonts.note_missing_font(&member.resource_path) {
                            error!(
                                "font {:?} (member {}) is not a readable font file; its text falls back to the family's other faces",
                                member.resource_path, member.id
                            );
                        }
                        continue;
                    }
                    // Text drawn away from the layout (model text materials,
                    // CAD lettering) reads the same file by its logical path.
                    if let Some(logical_path) = cx.script_data.resources.resources.borrow().iter()
                        .find(|res| res.abs_path == member.resource_path)
                        .and_then(|res| res.dependency_path.as_deref())
                    {
                        font_files::provide(logical_path, data.clone());
                    }
                    if let Some(family) = member.lazy {
                        log!("lazy font family loaded: {:?} ({}, {} bytes)", family, member.id, data.len());
                    }
                    fonts.define_font(
                        font_id,
                        FontDefinition {
                            data,
                            index: 0,
                            ascender_fudge_in_ems: member.asc,
                            descender_fudge_in_ems: member.desc,
                            weight: font_member_weight(member),
                            variations: member.variations.clone(),
                        },
                    );
                } else if cx.script_resource_unavailable(&member.resource_path) {
                    // Not packaged with this app: the family renders without
                    // it (dropped, not asked for again every frame), and it
                    // is said once, loudly, with the fix. A bundled CJK or
                    // emoji face a `Latin` or `System` font set leaves out is
                    // no fault: the OS draws those, or they stay missing.
                    let expected_absent = member.lazy.is_some()
                        && (cfg!(target_arch = "wasm32") || !cx.font_set().packages_lazy_fonts());
                    if fonts.note_font_unavailable(font_id)
                        && !expected_absent
                        && fonts.note_missing_font(&member.resource_path)
                    {
                        error!(
                            "font {:?} (member {}) is not packaged with this app, so its text will show as boxes. \
                            Declare it in `app_main!`, e.g. `font_assets: [MATH_VIEW_FONT_ASSET]`, \
                            `INTER_FONT_ASSET` or `ROBOTO_FLEX_FONT_ASSET`, or a literal resource path.",
                            member.resource_path, member.id
                        );
                    }
                    continue;
                }
                // Otherwise the registered resource is still pending. Keep it
                // in the expected count so the family is retried on redraw when
                // the web resource loader supplies its bytes or reports failure.
            }
            expected_member_count += 1;

            if fonts.is_font_known(font_id) {
                // Under a `System` set the OS faces go ahead of the lazy bundled ones.
                if member.lazy.is_some() && system_first { lazy_ids.push(font_id) } else { font_ids.push(font_id) }
            }
        }
        let after_system_fallbacks = lazy_ids.len();
        font_ids.append(&mut lazy_ids);

        crate::trace!(
            "font",
            "family={:?} defined with {}/{} members",
            self.id.0,
            font_ids.len(),
            expected_member_count
        );
        fonts.set_font_family_definition(
            family_id,
            FontFamilyDefinition {
                font_ids,
                expected_member_count,
                diagnostics: FontDiagnostics {
                    role: self.diagnostic_role.to_string(),
                    set: self.diagnostic_set.to_string(),
                    tried: self
                        .members
                        .iter()
                        .filter(|member| {
                            member
                                .lazy
                                .map_or(true, |lazy| fonts.lazy_font_is_requested(family_id, lazy))
                        })
                        .map(|member| member.id.clone())
                        .collect(),
                },
                after_system_fallbacks,
            },
        );
    }

    /// Loads whatever fonts of ours aren't loaded yet, and returns the fonts they go in.
    fn ensure_fonts_loaded(&self, cx: &mut Cx) -> Rc<RefCell<Fonts>> {
        CxDraw::lazy_construct_fonts(cx);

        let family_id = self.to_font_family_id();
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        // The generations go up whenever a family changes, a lazy font gets asked for or a resource
        // arrives, so we're still loaded if they haven't.
        let generation = fonts.borrow().font_family_generation();
        let resource_generation = cx.script_resource_generation();
        if self.loaded_fonts_generation.get() == Some((family_id, generation, resource_generation)) {
            return fonts;
        }
        fonts.borrow_mut().sync_unavailable_fonts(resource_generation);
        let expected_member_count = {
            let fonts_ref = fonts.borrow();
            self.members
                .iter()
                .filter(|member| {
                    member
                        .lazy
                        .map_or(true, |lazy| fonts_ref.lazy_font_is_requested(family_id, lazy))
                        && !fonts_ref.is_font_unavailable(font_member_font_id(member))
                        && !member.preloaded.is_some_and(|id| !fonts_ref.is_font_known(id))
                })
                .count()
        };

        if fonts.borrow().is_font_family_complete(family_id, expected_member_count) {
            self.loaded_fonts_generation.set(Some((family_id, generation, resource_generation)));
            return fonts;
        }

        let handles = {
            let fonts_ref = fonts.borrow();
            self.members
                .iter()
                .filter(|member| {
                    member.preloaded.is_none() && member.system.is_none()
                        && member
                            .lazy
                            .map_or(true, |lazy| fonts_ref.lazy_font_is_requested(family_id, lazy))
                })
                .map(|member| member.resource_path.as_str())
                .collect::<Vec<_>>()
        };
        for path in handles {
            load_font_resource(cx, path);
        }
        if fonts.borrow().is_font_family_complete(family_id, expected_member_count) {
            return fonts;
        }

        self.update_font_definitions(cx, &mut fonts.borrow_mut());
        fonts
    }

    /// Request emoji presentation before shaping, including when a text face already covers
    /// the base. The flag says this text awaits the OS's answer (a `System` set) or the emoji resource.
    pub(crate) fn ensure_fonts_for_text(&self, cx: &mut Cx, text: &str) -> (Rc<RefCell<Fonts>>, bool) {
        let fonts = self.ensure_fonts_loaded(cx);
        let id = self.to_font_family_id();
        let requested = fonts.borrow().lazy_font_is_requested(id, LazyFontFamily::Emoji);
        // Every emoji-presentation range and U+FE0F sit at U+231A or above, the keycap mark U+20E3
        // aside: other text (Latin with accents, say) skips the grapheme scan, which runs on each
        // layout until the emoji face has been asked for; under a `System` set on each, the OS asked first.
        self.request_text_face_for_symbols(cx, &fonts, id, requested, text);
        let settled = requested && !cx.font_set().prefers_system_fonts() && !fonts.borrow().is_font_family_loading(id);
        if settled || !text.chars().any(|c| c >= '\u{231A}' || c == '\u{20E3}') {
            return (fonts, false);
        }
        // The first emoji cluster; under a `System` set the first the OS has no colour face for.
        let (cluster, os_pending) = fonts.borrow_mut().request_system_emoji(id, text);
        let member = self.members.iter().find(|m| m.lazy == Some(LazyFontFamily::Emoji));
        let (Some(cluster), Some(member)) = (cluster, member) else {
            return (fonts, os_pending);
        };
        if !requested {
            // Not asked for: under a `System` set only what the OS has no colour face for.
            if !fonts.borrow_mut().take_lazy_font_request(id, LazyFontFamily::Emoji, cluster) {
                return (fonts, os_pending);
            }
            self.ensure_fonts_loaded(cx);
        }
        let font_id = font_member_font_id(member);
        let pending = os_pending || (!fonts.borrow().is_font_known(font_id) && !fonts.borrow().is_font_unavailable(font_id));
        (fonts, pending)
    }

    /// Asks for the CJK face when `text` has a plain symbol (U+261D) that only it and the emoji face
    /// draw, and the emoji face is in the family or about to be: the symbol then misses no glyph,
    /// so nothing else asks, and it would draw in colour until some other text opened the CJK face.
    fn request_text_face_for_symbols(&self, cx: &mut Cx, fonts: &Rc<RefCell<Fonts>>, id: FontFamilyId, emoji_requested: bool, text: &str) {
        let in_both = |ch: char| ch >= '\u{203C}' && LazyFontFamily::Cjk.contains(ch) && LazyFontFamily::Emoji.contains(ch);
        if !text.chars().any(in_both) || fonts.borrow().lazy_font_is_requested(id, LazyFontFamily::Cjk) {
            return;
        }
        if !emoji_requested && !text.graphemes(true).any(needs_emoji_presentation) {
            return;
        }
        let emoji = self.members.iter().find(|m| m.lazy == Some(LazyFontFamily::Emoji)).map(font_member_font_id);
        let family = fonts.borrow_mut().get_or_load_font_family(id);
        let symbols: String = text.graphemes(true)
            .filter(|cluster| !needs_emoji_presentation(cluster))
            .flat_map(str::chars)
            .filter(|&ch| in_both(ch) && !family.fonts().iter().any(|font| Some(font.id()) != emoji
                && font.with_ttf_parser_face(|face| face.glyph_index(ch).is_some())))
            .collect();
        if !symbols.is_empty() && fonts.borrow_mut().take_lazy_font_request(id, LazyFontFamily::Cjk, &symbols) {
            self.ensure_fonts_loaded(cx);
        }
    }

    /// Whether a lazy face was asked for (and, where the bytes are at hand,
    /// is in the family now).
    fn request_lazy_fonts_for_glyph_miss(
        &self,
        cx: &mut Cx,
        text: &str,
    ) -> bool {
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let family_id = self.to_font_family_id();
        let handles = {
            let mut fonts_ref = fonts.borrow_mut();
            self.members
                .iter()
                .filter_map(|member| {
                    let family = member.lazy?;
                    fonts_ref
                        .take_lazy_font_request(family_id, family, text)
                        .then_some(member.resource_path.as_str())
                })
                .collect::<Vec<_>>()
        };
        if handles.is_empty() {
            return false;
        }
        for path in handles {
            load_font_resource(cx, path);
        }

        self.update_font_definitions(cx, &mut fonts.borrow_mut());
        // Native file reads may have completed above; wasm will redraw again
        // when the HTTP response populates the resource.
        cx.redraw_all();
        true
    }
}

/// Every family ends with the platform's CJK and emoji faces
/// (`LAZY_FONT_FALLBACKS`), unless it names one of that family or that face
/// itself: a family picked for its Latin face (a code font, a terminal's)
/// draws Chinese and emoji like the rest of the UI instead of empty boxes.
/// They are lazy members: nothing is opened until a CJK or emoji glyph misses
/// in the family's own faces, so a family that never meets one costs nothing.
/// The theme's text chains carry their own lazy tails (bold CJK for the bold
/// roles) and keep them.
fn append_lazy_fallbacks(vm: &mut ScriptVm, members: &mut Vec<FontMemberDef>) {
    if members.is_empty() {
        return;
    }
    use crate::makepad_platform::script::res::crate_resource_abs_path;
    for fallback in LAZY_FONT_FALLBACKS {
        if members.iter().any(|member| member.lazy == Some(fallback.family)) {
            continue;
        }
        let named = LAZY_FONT_FACES
            .iter()
            .filter(|face| face.family == fallback.family)
            .filter_map(|face| crate_resource_abs_path(vm, face.asset.resource_path))
            .find_map(|path| members.iter().position(|member| member.resource_path == path));
        if let Some(index) = named {
            // A custom chain can pick its own fallback weight. When the
            // package omits the fallback faces, defer it just like the
            // default tail. A primary face is always an explicit request.
            if index != 0 && !vm.cx().font_set().packages_lazy_fonts() {
                members[index].lazy = Some(fallback.family);
            }
            continue;
        }
        let Some(resource_path) = crate_resource_abs_path(vm, fallback.asset.resource_path) else {
            continue;
        };
        members.push(FontMemberDef {
            preloaded: None,
            handle: None,
            resource_path,
            id: fallback.asset.id.to_string(),
            asc: fallback.asset.ascender,
            desc: fallback.asset.descender,
            weight: fallback.asset.weight,
            variations: Vec::new(),
            lazy: Some(fallback.family),
            system: None,
        });
    }
}

fn font_member_weight(member: &FontMemberDef) -> Option<f32> {
    if member.weight.is_finite() && member.weight > 0.0 {
        Some(member.weight)
    } else {
        None
    }
}

/// A family's id from its complete ordered members (resources, metrics and
/// axis values), so identical families share a cache and different ones
/// never alias.
fn family_id_of(members: &[FontMemberDef]) -> LiveId {
    let mut hasher = DefaultHasher::new();
    for member in members {
        font_member_font_id(member).hash(&mut hasher);
        (member.lazy.map(|v| v as u32)).hash(&mut hasher);
    }
    LiveId(hasher.finish())
}

fn font_member_font_id(member: &FontMemberDef) -> FontId {
    if let Some(id) = member.preloaded { return id; }
    let mut hasher = DefaultHasher::new();
    member.resource_path.hash(&mut hasher);
    member.asc.to_bits().hash(&mut hasher);
    member.desc.to_bits().hash(&mut hasher);
    member.weight.to_bits().hash(&mut hasher);
    for (tag, value) in &member.variations {
        tag.hash(&mut hasher);
        value.to_bits().hash(&mut hasher);
    }
    if let Some(key) = &member.system {
        key.hash(&mut hasher);
    }
    FontId::from(hasher.finish())
}

fn row_span_x_bounds_in_lpxs(
    row: &LaidoutRow,
    is_first_row: bool,
    _is_last_row: bool,
) -> (f32, f32) {
    let start_x_in_lpxs = if is_first_row {
        row.glyphs
            .first()
            .map(|glyph| glyph.origin_in_lpxs.x)
            .unwrap_or(row.width_in_lpxs)
    } else {
        0.0
    };
    let end_x_in_lpxs = row.width_without_hanging_in_lpxs();
    (start_x_in_lpxs, end_x_in_lpxs.max(start_x_in_lpxs))
}

impl TextStyle {
    pub fn font_family_id(&self) -> FontFamilyId {
        self.font_family.to_font_family_id()
    }

    pub fn ensure_fonts_loaded(&self, cx: &mut Cx) {
        self.font_family.ensure_fonts_loaded(cx);
    }

    /// Returns the hyphen the layouter draws where a row wraps right after a soft hyphen.
    pub fn get_hyphen(&self, cx: &mut Cx) -> &'static str {
        let fonts = self.font_family.ensure_fonts_loaded(cx);
        let font_family = fonts.borrow_mut().get_or_load_font_family(self.font_family_id());
        get_hyphen(&font_family)
    }

    /// Shapes `text` like the layouter does, sharing its cache, without laying it out.
    pub fn get_or_shape(&self, cx: &mut Cx, text: &str) -> Rc<ShapedText> {
        let (fonts, _) = self.font_family.ensure_fonts_for_text(cx, text);
        let font_family = fonts.borrow_mut().get_or_load_font_family(self.font_family_id());
        font_family.get_or_shape(text.into())
    }
}

impl ScriptHook for FontFamily {
    fn on_custom_apply(
        &mut self,
        vm: &mut ScriptVm,
        _apply: &Apply,
        _scope: &mut Scope,
        value: ScriptValue,
    ) -> bool {
        let Some(obj) = value.as_object() else {
            return false;
        };

        let mut members = Vec::new();
        let selected_set = vm.cx().font_set().as_str().into();
        let map = vm.heap().map_entries(obj);
        self.diagnostic_role = map
            .iter().find(|e| e.key == id!(_font_role).into())
            .and_then(|entry| entry.value.as_id())
            .and_then(|id| id.as_string(|name| name.map(Rc::from)))
            .unwrap_or_else(|| "custom".into());
        self.diagnostic_set = map
            .iter().find(|e| e.key == id!(_font_set).into())
            .and_then(|entry| entry.value.as_id())
            .and_then(|id| id.as_string(|name| name.map(Rc::from)))
            .unwrap_or(selected_set);

        let len = vm.heap().vec_len(obj);
        for i in 0..len {
            let kv = vm.heap().vec_key_value(obj, i, NoTrap);
            let member = FontMember::script_from_value(vm, kv.value);
            if let Some(ref handle_ref) = member.res {
                let heap_key = vm.heap_key();
                let Some(resource_path) = vm.cx().script_data.resources
                    .path_for_handle(heap_key, handle_ref.as_handle()) else {
                    error!("Font resource is not registered in its owning script heap");
                    continue;
                };
                members.push(FontMemberDef {
                    preloaded: None,
                    handle: Some(handle_ref.clone()),
                    resource_path,
                    id: kv
                        .key
                        .as_id()
                        .and_then(|id| id.as_string(|name| name.map(str::to_owned)))
                        .unwrap_or_else(|| format!("resource_{}", handle_ref.as_handle().index())),
                    asc: member.asc,
                    desc: member.desc,
                    weight: member.weight,
                    variations: {
                        let mut v: Vec<(u32, f32)> = parse_font_axes(&member.axes).into_iter().filter(|(t, _)| *t != u32::from_be_bytes(*b"wght")).collect();
                        v.sort_by_key(|(t, _)| *t);
                        v
                    },
                    lazy: match member.lazy as u32 {
                        1 => Some(LazyFontFamily::Cjk),
                        2 => Some(LazyFontFamily::Emoji),
                        _ => None,
                    },
                    system: None,
                });
            } else if !member.system.trim().is_empty() {
                let key = SystemFaceKey::new(&member.system, member.weight, member.italic);
                // Looked up from now on, in the background: by the first
                // frame the answer is usually in (and taken in there).
                if !member.on_demand {
                    system_faces::start_lookup(vm.cx_mut(), &key);
                }
                members.push(FontMemberDef {
                    preloaded: None,
                    handle: None,
                    resource_path: format!("system:{}", key.name),
                    id: kv
                        .key
                        .as_id()
                        .and_then(|id| id.as_string(|name| name.map(str::to_owned)))
                        .unwrap_or_else(|| key.name.clone()),
                    asc: member.asc,
                    desc: member.desc,
                    weight: member.weight,
                    variations: {
                        let mut v: Vec<(u32, f32)> = parse_font_axes(&member.axes).into_iter().filter(|(t, _)| *t != u32::from_be_bytes(*b"wght")).collect();
                        v.sort_by_key(|(t, _)| *t);
                        v
                    },
                    lazy: None,
                    system: Some(key),
                });
            } else {
                crate::trace!("font", "family={:?} member {} dropped: res is None", self.id.0, i);
            }
        }

        append_lazy_fallbacks(vm, &mut members);

        // Object and handle indices are local to a script heap. Font caches
        // belong to Cx, so identify the complete ordered family by its actual
        // resources and metrics. Identical families can safely share a cache
        // across isolates, while different ones can never alias by index.
        self.id = family_id_of(&members);
        self.members = members.into();

        // Don't eagerly register fonts here. Font registration is deferred
        // to ensure_fonts_loaded() which is called at draw time.
        // This avoids redundant work when the same FontFamily is applied
        // to hundreds of widgets.

        true
    }
}

#[cfg(test)]
mod axes_tests {
    use super::*;

    #[test]
    fn axes_parse_and_make_their_own_family() {
        let wdth = u32::from_be_bytes(*b"wdth");
        let grad = u32::from_be_bytes(*b"GRAD");
        assert_eq!(parse_font_axes("wdth 125 GRAD -50 bad x toolong 3"), vec![(wdth, 125.0), (grad, -50.0)]);
        let member = FontMemberDef { resource_path: "a.ttf".into(), weight: 400.0, ..Default::default() };
        let family = FontFamily { id: family_id_of(&[member.clone()]), members: Rc::from([member]), diagnostic_role: "".into(), diagnostic_set: "".into(), loaded_fonts_generation: Default::default() };
        let wide = family.with_axes(&[(wdth, 125.0), (u32::from_be_bytes(*b"wght"), 900.0)]);
        assert_ne!(wide.id, family.id);
        assert_eq!(wide.members[0].weight, 900.0);
        assert_eq!(wide.members[0].variations, vec![(wdth, 125.0)]);
        assert_eq!(family.with_axes(&[(wdth, 125.0), (u32::from_be_bytes(*b"wght"), 900.0)]).id, wide.id, "the same values give the same family");
        assert_ne!(font_member_font_id(&wide.members[0]), font_member_font_id(&family.members[0]));
    }
}

#[cfg(test)]
mod tests {
    use super::{DrawText, FontFamily, FontMemberDef, TextOverflow};
    use crate::{
        cx_2d::Cx2d,
        cx_draw::CxDraw,
        makepad_platform::{dvec2, Cx, DrawEvent, Inset, LazyFontFamily, ScriptNew},
        turtle::{FitBound, Layout, Size, Walk},
    };
    use std::rc::Rc;
    use crate::makepad_platform::{id, vec4, LiveId, ScriptVmCx};

    #[test]
    fn draw_text_size_stays_16_byte_aligned() {
        assert_eq!(std::mem::size_of::<DrawText>() % 16, 0);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn small_native_outlines_use_coverage_on_both_backends() {
        use super::{prepare_glyph, PreparedGlyph};
        use crate::makepad_platform::{hal_font_wire::kind, makepad_hal::{info_flags, HalInfo}, DrawPass};
        for flags in [0, info_flags::PREFER_SDF_TEXT] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            cx.hal_attach_session(HalInfo { flags, ..Default::default() });
            let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
            let resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
            let members = ["IBMPlexSans-Text.ttf", "NotoColorEmoji.ttf"].map(|file| FontMemberDef {
                resource_path: resources.join(file).to_string_lossy().into_owned(), id: file.into(), ..Default::default()
            });
            draw.text_style.font_family = FontFamily {
                id: LiveId(0xE002), members: Rc::from(members), diagnostic_role: "regular".into(),
                diagnostic_set: "test".into(), loaded_fonts_generation: Default::default(),
            };
            let text = draw.layout(&mut cx, 0.0, 0.0, None, false, Default::default(), "e😀");
            let glyphs = &text.rows[0].glyphs;
            let pass = DrawPass::new(&mut cx);
            let event = DrawEvent::default();
            let mut frame = CxDraw::new(&mut cx, &event);
            let mut cx = Cx2d::new(&mut frame);
            cx.begin_pass(&pass, Some(1.0));
            for (px, size) in [(12.0, 12.0), (20.0, 20.0), (20.000002, 20.0), (21.0, 21.0), (32.0, 32.0)] {
                let Some(PreparedGlyph::Raster(g)) = prepare_glyph(&mut cx, &glyphs[0], px, false).0 else { panic!("expected coverage") };
                assert_eq!((g.source.kind, g.dpxs_per_em), (kind::COVERAGE, size));
                assert_eq!(g.source.dpxs_bits, size.to_bits());
            }
            assert!(matches!(prepare_glyph(&mut cx, &glyphs[0], 12.0, true).0, Some(PreparedGlyph::Slug(_))));
            let Some(PreparedGlyph::Raster(g)) = prepare_glyph(&mut cx, &glyphs[1], 12.0, false).0 else { panic!("expected a bitmap") };
            assert_ne!(g.source.kind, kind::COVERAGE);
            assert_eq!(g.atlas_image_padding, makepad_font_core::raster::COLOR_PADDING);
            cx.end_pass(&pass);
            cx.begin_pass(&pass, Some(1.5));
            draw.text_style.font_size = 12.8;
            draw.font_scale = 1.25;
            let run = draw.prepare_single_line_run(&mut cx, "T").unwrap();
            let scaled = draw.layout(&mut cx, 0.0, 0.0, None, false, Default::default(), "T");
            let direct = draw.resolve_glyph(&mut cx, &scaled.rows[0].glyphs[0]).unwrap();
            for glyph in [direct, run.glyphs[0].glyph] {
                let PreparedGlyph::Raster(g) = glyph else { panic!("expected scaled coverage") };
                assert_eq!((g.source.kind, g.dpxs_per_em), (kind::COVERAGE, 32.0));
            }
            cx.end_pass(&pass);
            cx.begin_pass(&pass, Some(2.0));
            if flags == 0 {
                assert!(matches!(prepare_glyph(&mut cx, &glyphs[0], 12.0, false).0, Some(PreparedGlyph::Slug(_))));
            } else {
                let Some(PreparedGlyph::Raster(g)) = prepare_glyph(&mut cx, &glyphs[0], 21.0, false).0 else { panic!("expected a field") };
                assert_eq!(g.dpxs_per_em, 32.0);
            }
            cx.end_pass(&pass);
        }
    }

    #[test]
    fn a_named_fallback_obeys_the_font_set_without_deferring_a_primary_face() {
        use crate::makepad_platform::{script::res::crate_resource_abs_path, FontSet};
        for set in [FontSet::Latin, FontSet::System, FontSet::International] {
            let mut cx = Cx::new(Box::new(|_, _| {}));
            assert!(cx.set_font_set(set));
            cx.with_vm(|vm| {
                vm.register_crate_manifest("makepad_widgets", concat!(env!("CARGO_MANIFEST_DIR"), "/../widgets"));
                let path = crate_resource_abs_path(vm, "makepad_widgets/resources/LXGWWenKaiBold.ttf").unwrap();
                let bold = FontMemberDef { resource_path: path, ..Default::default() };
                let mut family = vec![FontMemberDef::default(), bold.clone()];
                super::append_lazy_fallbacks(vm, &mut family);
                assert_eq!(family[1].lazy, (!set.packages_lazy_fonts()).then_some(LazyFontFamily::Cjk));
                assert_eq!(family.len(), 3, "only the emoji tail is missing");
                let mut primary = vec![bold];
                super::append_lazy_fallbacks(vm, &mut primary);
                assert_eq!(primary[0].lazy, None);
            });
        }
    }

    #[test]
    fn lazy_fonts_load_once_something_asks_for_them() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let resources =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
        let get_member = |file: &str, lazy| FontMemberDef {
            resource_path: resources.join(file).to_string_lossy().into_owned(),
            id: file.into(),
            lazy,
            ..Default::default()
        };
        let family = FontFamily {
            id: crate::makepad_platform::LiveId(0xFA17),
            members: Rc::from([
                get_member("IBMPlexSans-Text.ttf", None),
                get_member("LXGWWenKaiRegular.ttf", Some(LazyFontFamily::Cjk)),
            ]),
            diagnostic_role: "custom".into(),
            diagnostic_set: "test".into(),
            loaded_fonts_generation: Default::default(),
        };
        let family_id = family.to_font_family_id();
        // The second time, the family finds all its fonts loaded.
        family.ensure_fonts_loaded(&mut cx);
        let fonts = family.ensure_fonts_loaded(&mut cx);
        assert_eq!(fonts.borrow_mut().get_or_load_font_family(family_id).fonts().len(), 1);
        // LabelCache asks for a lazy font itself, and then loads the family's fonts.
        let is_new_request =
            fonts.borrow_mut().take_lazy_font_request(family_id, LazyFontFamily::Cjk, "\u{4E2D}");
        assert!(is_new_request);
        family.ensure_fonts_loaded(&mut cx);
        assert_eq!(fonts.borrow_mut().get_or_load_font_family(family_id).fonts().len(), 2);
    }

    #[test]
    fn emoji_presentation_prefers_color_in_a_lazy_family() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        let resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
        let member = |file: &str, lazy| FontMemberDef {
            resource_path: resources.join(file).to_string_lossy().into_owned(),
            id: file.into(),
            lazy,
            ..Default::default()
        };
        let plex = member("IBMPlexSans-Text.ttf", None);
        let wenkai = member("LXGWWenKaiRegular.ttf", None);
        let noto = member("NotoColorEmoji.ttf", Some(LazyFontFamily::Emoji));
        let [ui, cjk, emoji] = [&plex, &wenkai, &noto].map(super::font_member_font_id);
        draw.text_style.font_family = FontFamily {
            id: LiveId(0xE001),
            members: Rc::from([plex, wenkai, noto]),
            diagnostic_role: "regular".into(),
            diagnostic_set: "test".into(),
            loaded_fonts_generation: Default::default(),
        };
        let layout = |cx: &mut Cx, text: &str| {
            draw.layout(cx, 0.0, 0.0, None, false, Default::default(), text)
        };
        let plain = layout(&mut cx, "☝→");
        let plain_faces: Vec<_> = plain.rows[0].glyphs.iter().map(|g| g.font.id()).collect();
        assert_eq!(plain_faces, [cjk, ui], "plain symbols follow the text chain");
        let fonts = draw.text_style.font_family.ensure_fonts_loaded(&mut cx);
        assert!(!fonts.borrow().is_font_known(emoji), "plain symbols keep the emoji face cold");
        let cold = fonts.borrow_mut().get_or_load_font_family(draw.text_style.font_family_id());
        assert_eq!(cold.get_or_shape("❌".into()).glyphs[0].font.id(), ui,
            "without the colour face the existing text glyph wins");

        // The first cluster needs its selector to request Noto: '#' alone is outside
        // the lazy emoji ranges. The rest exercise overlapping glyphs in both text faces.
        let cases = [("#️⃣", emoji), ("☝️", emoji), ("❌", emoji), ("⚾", emoji), ("☝", cjk), ("→", ui)];
        let text: String = cases.iter().map(|(cluster, _)| *cluster).collect();
        let shaped = layout(&mut cx, &text);
        assert!(fonts.borrow().is_font_known(emoji), "layout loads the lazy colour face");
        let mut glyphs = shaped.rows[0].glyphs.iter().peekable();
        let mut offset = 0;
        for (cluster, expected) in cases {
            let first = glyphs.next().expect("a glyph for every cluster");
            assert_eq!((first.cluster, first.font.id()), (offset, expected), "{cluster}");
            assert_ne!(first.id, 0, "{cluster} must be covered");
            while let Some(g) = glyphs.next_if(|g| g.cluster == offset) {
                assert_eq!(g.font.id(), expected, "{cluster}");
                assert_ne!(g.id, 0, "{cluster} must be covered");
            }
            offset += cluster.len();
        }
        assert!(glyphs.next().is_none());
    }

    #[test]
    fn ellipsis_fit_bound_keeps_the_below_ellipsis_relocation_path() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw_text = cx.with_vm(|vm| {
            crate::script_mod(vm);
            DrawText::script_new_with_default(vm)
        });
        draw_text.text_overflow = TextOverflow::Ellipsis;
        draw_text.font_scale = 1.0;

        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_root_turtle(dvec2(300.0, 100.0), Layout::default());
        cx.begin_turtle(
            Walk {
                width: Size::Fit {
                    min: None,
                    max: Some(FitBound::Abs(120.0)),
                },
                height: Size::fit(),
                ..Default::default()
            },
            Layout::default().with_padding_left(5.0).with_padding_right(5.0),
        );

        // Label folds its padding into this margin before forwarding the walk.
        let walk = Walk {
            margin: Inset {
                left: 10.0,
                right: 10.0,
                ..Default::default()
            },
            width: Size::Fit {
                min: None,
                max: Some(FitBound::Abs(100.0)),
            },
            height: Size::fit(),
            ..Default::default()
        };
        assert_eq!(draw_text.max_layout_width_for_walk(&mut cx, walk), None);
        // The Size::Fit max is a margin-box limit: walk_max_width removes the
        // 20px label margin, then the enclosing turtle's padding is removed once.
        assert_eq!(
            draw_text.fit_layout_width_for_walk(&cx, walk, Some(60.0)),
            Some(70.0)
        );
        // Leaving this unbounded is what keeps the enclosing flow's relocation
        // and hide-then-ellipsis behavior reachable.
        assert_eq!(
            draw_text.fit_layout_width_for_walk(&cx, walk, Some(80.0)),
            None
        );

        let current_bound_fallback = Walk::fit();
        assert_eq!(
            draw_text.fit_layout_width_for_walk(&cx, current_bound_fallback, None),
            Some(110.0)
        );
        cx.end_turtle();
        cx.end_turtle();
    }

    fn read_instance(draw_vars: &super::DrawVars, cx: &mut Cx, id: LiveId) -> [f32; 4] {
        let mut value = [0.0; 4];
        draw_vars.get_instance(cx, id, &mut value);
        value
    }

    #[test]
    fn many_instances_batches_without_redundant_update_draw_vars() {
        use crate::{draw_list_2d::{DrawList2d, DrawListExt}, makepad_platform::{Area, DrawPass}};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| {
            crate::script_mod(vm);
            DrawText::script_new_with_default(vm)
        });
        let resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
        draw.text_style.font_family = FontFamily {
            id: LiveId(0xD7A1),
            members: Rc::from([FontMemberDef {
                resource_path: resources.join("IBMPlexSans-Text.ttf").to_string_lossy().into_owned(),
                id: "IBMPlexSans-Text.ttf".into(),
                ..Default::default()
            }]),
            diagnostic_role: "regular".into(),
            diagnostic_set: "test".into(),
            loaded_fonts_generation: Default::default(),
        };
        draw.text_style.font_size = 12.0;
        let size = dvec2(200.0, 100.0);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);
        // Three runs in one batch. `per_run_update` replays the update every run used to do.
        let mut batch = |cx: &mut Cx, per_run_update: bool| {
            let event = DrawEvent::default();
            let mut cx_draw = CxDraw::new(cx, &event);
            let mut cx = Cx2d::new(&mut cx_draw);
            cx.begin_pass(&pass, None);
            list.begin_always(&mut cx);
            cx.begin_root_turtle(size, Layout::flow_down());
            draw.begin_many_instances(&mut cx);
            // A batch numbers its glyphs on from the last; start both batches at zero.
            draw.char_index = 0.0;
            let pad = draw.get_aa_pad_px(cx.cx);
            assert_eq!(draw.cached_aa_pad_px, pad, "the batch caches aa_pad_px");
            // update_draw_vars rewrites this slot; a run inside the batch must leave it.
            draw.draw_vars.dyn_uniforms[0] = -7.0;
            for (i, text) in ["Hello", "web", "text"].into_iter().enumerate() {
                if per_run_update {
                    draw.update_draw_vars(&mut cx);
                }
                draw.draw_abs(&mut cx, dvec2(10.0, 20.0 + 20.0 * i as f64), text);
            }
            let skipped = draw.draw_vars.dyn_uniforms[0] == -7.0;
            draw.end_many_instances(&mut cx);
            let Area::Instance(area) = draw.draw_vars.area else { panic!("the batch drew nothing") };
            let item = &cx.draw_lists[area.draw_list_id].draw_items[area.draw_item_id];
            let slots = item.kind.draw_call().unwrap().total_instance_slots;
            let start = area.instance_offset;
            let instances = item.instances.as_ref().unwrap()[start..start + area.instance_count * slots].to_vec();
            cx.end_pass_sized_turtle();
            list.end(&mut cx);
            cx.end_pass(&pass);
            (instances, pad, skipped)
        };
        let (before, before_pad, _) = batch(&mut cx, true);
        let (after, after_pad, skipped) = batch(&mut cx, false);
        assert!(skipped, "draw_text inside a batch ran update_draw_vars again");
        assert!(!after.is_empty(), "the runs drew glyph instances");
        assert_eq!(after, before, "the batch's instances changed without the per-run update");
        assert_eq!((after_pad, before_pad), (1.0, 1.0), "the default aa_pad_px pads both");
    }

    /// The glyphs of a wrapped run go to the list that drew it, not to the next run's.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_wrapped_run_leaves_its_glyphs_with_its_own_list() {
        use crate::{draw_list_2d::{DrawList2d, DrawListExt}, makepad_platform::DrawPass};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| {
            crate::script_mod(vm);
            DrawText::script_new_with_default(vm)
        });
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/IBMPlexSans-Text.ttf");
        draw.text_style.font_family = FontFamily {
            id: LiveId(0xD7A2),
            members: Rc::from([FontMemberDef {
                resource_path: path.to_string_lossy().into_owned(),
                id: "IBMPlexSans-Text.ttf".into(),
                ..Default::default()
            }]),
            diagnostic_role: "regular".into(),
            diagnostic_set: "test".into(),
            loaded_fonts_generation: Default::default(),
        };
        draw.text_style.font_size = 12.0;
        let size = dvec2(60.0, 200.0);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut list = DrawList2d::new(&mut cx);
        let event = DrawEvent::default();
        let mut cx_draw = CxDraw::new(&mut cx, &event);
        let mut cx = Cx2d::new(&mut cx_draw);
        cx.begin_pass(&pass, None);
        list.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout { flow: crate::turtle::Flow::right_wrap(), ..Default::default() });
        let mut rows = 0;
        draw.draw_walk_resumable_with(&mut cx, "wrapped over several rows", |_, _, _| rows += 1);
        assert!(rows > 1, "the run wraps");
        assert!(!cx.draw_lists[list.id()].glyph_uses.is_empty(), "the list does not know its glyphs");
        cx.end_pass_sized_turtle();
        list.end(&mut cx);
        cx.end_pass(&pass);
    }

    #[test]
    fn draw_text_color_is_visible_through_instance_slice() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            crate::script_mod(vm);
            let mut draw_text = DrawText::script_new_with_default(vm);
            draw_text.color = vec4(0.11, 0.22, 0.33, 0.44);

            let packed =
                vm.with_cx_mut(|cx| read_instance(&draw_text.draw_vars, cx, id!(color)));

            assert_eq!(packed, [0.11, 0.22, 0.33, 0.44]);
        });
    }

}

/// The International set opens its CJK and emoji faces lazily (`FontPolicy::lazy_chain`).
/// These pin that the lazy tails draw what the eager chain drew, from the bundled fonts.
#[cfg(test)]
mod lazy_policy_tests {
    use super::{font_member_font_id, family_id_of, DrawText, FontFamily, FontMemberDef};
    use crate::{
        makepad_platform::{Cx, FontAsset, FontRole, FontSet, HostBuf, LazyFontFamily, ScriptNew},
        text::{font_face::FontFace, fonts::Fonts, layouter::LaidoutText, system_fallback::reports_miss},
    };
    use std::{cell::RefCell, collections::BTreeSet, path::PathBuf, rc::Rc};

    fn resource(file: &str) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources").join(file).to_string_lossy().into_owned()
    }

    fn member(asset: &FontAsset, lazy: Option<LazyFontFamily>) -> FontMemberDef {
        FontMemberDef {
            resource_path: resource(asset.resource_path.rsplit('/').next().unwrap()),
            id: asset.id.into(),
            asc: asset.ascender,
            desc: asset.descender,
            weight: asset.weight,
            lazy,
            ..Default::default()
        }
    }

    fn family(members: Vec<FontMemberDef>) -> FontFamily {
        FontFamily {
            id: family_id_of(&members),
            members: members.into(),
            diagnostic_role: "test".into(),
            diagnostic_set: "International".into(),
            loaded_fonts_generation: Default::default(),
        }
    }

    /// A text role of the International theme as the widgets build it: the eager chain, then
    /// its lazy tail; `eager_tail` loads the tail with the chain, as before the tails were lazy.
    fn international(role: FontRole, eager_tail: bool) -> FontFamily {
        let policy = FontSet::International.policy();
        family(
            policy.chain(role).members.iter().map(|asset| member(asset, None))
                .chain(policy.lazy_chain(role).iter().map(|lazy| member(&lazy.asset, (!eager_tail).then_some(lazy.family))))
                .collect(),
        )
    }

    fn layout(cx: &mut Cx, draw: &DrawText, text: &str) -> Rc<LaidoutText> {
        draw.layout(cx, 0.0, 0.0, None, false, Default::default(), text)
    }

    fn fonts(cx: &mut Cx) -> Rc<RefCell<Fonts>> {
        cx.get_global::<Rc<RefCell<Fonts>>>().clone()
    }

    /// Codepoints a face maps to a real glyph.
    fn coverage(file: &str) -> BTreeSet<u32> {
        let data = HostBuf::from_file_mmap_or_read(resource(file)).unwrap();
        let face = FontFace::from_data_and_index(data, 0).unwrap();
        face.with_ttf_parser_face(|face| {
            let mut out = BTreeSet::new();
            for subtable in face.tables().cmap.unwrap().subtables {
                if subtable.is_unicode() {
                    subtable.codepoints(|code| {
                        if subtable.glyph_index(code).is_some_and(|glyph| glyph.0 != 0) {
                            out.insert(code);
                        }
                    });
                }
            }
            out
        })
    }

    /// Whether a miss of each character asks for the face that drew it in the eager
    /// International chain (IBM Plex, then LXGW WenKai, then Noto Color Emoji), and
    /// whether a pictograph only the colour face draws leaves the CJK face closed.
    #[test]
    fn lazy_family_ranges_follow_the_bundled_faces() {
        let union = |files: &[&str]| files.iter().flat_map(|file| coverage(file)).collect::<BTreeSet<_>>();
        let plex = union(&["IBMPlexSans-Text.ttf", "IBMPlexSans-SemiBold.ttf", "IBMPlexSans-Italic.ttf", "IBMPlexSans-BoldItalic.ttf"]);
        let lxgw = union(&["LXGWWenKaiRegular.ttf", "LXGWWenKaiBold.ttf"]);
        let emoji = coverage("NotoColorEmoji.ttf");
        assert!(lxgw.len() > 30_000 && emoji.len() > 1_000 && plex.len() > 500);
        // Private-use code points mean something else in every face.
        let drawn = |code: &u32| {
            char::from_u32(*code).filter(|&ch| reports_miss(ch) && !matches!(code, 0xE000..=0xF8FF | 0xF0000..))
        };
        let unclaimed: Vec<String> = lxgw.difference(&plex).filter_map(drawn)
            .filter(|&ch| !LazyFontFamily::Cjk.contains(ch)).map(|ch| format!("U+{:04X}", ch as u32)).collect();
        assert!(unclaimed.is_empty(), "LXGW WenKai draws these, but a miss does not open it: {unclaimed:?}");
        let colour_only: Vec<_> = emoji.difference(&plex).filter(|code| !lxgw.contains(code)).filter_map(drawn).collect();
        let wrong: Vec<String> = colour_only.iter()
            .filter(|&&ch| !LazyFontFamily::Emoji.contains(ch) || LazyFontFamily::Cjk.contains(ch))
            .map(|&ch| format!("U+{:04X}", ch as u32)).collect();
        assert!(wrong.is_empty(), "only the colour face draws these, but a miss opens the wrong family: {wrong:?}");
    }

    /// Latin text draws with IBM Plex alone, laid out exactly as with the old eager chain,
    /// and opens neither large face.
    #[test]
    fn latin_text_lays_out_alike_and_opens_no_lazy_face() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        let texts = ["Hello, world 0123", "Ça déjà vu — naïve façade, Ærøskøbing «€»"];
        draw.text_style.font_family = international(FontRole::Regular, false);
        let lazy: Vec<_> = texts.iter().map(|text| layout(&mut cx, &draw, text)).collect();
        let lazy_id = draw.text_style.font_family_id();
        let fonts = fonts(&mut cx);
        for family in [LazyFontFamily::Cjk, LazyFontFamily::Emoji] {
            assert!(!fonts.borrow().lazy_font_is_requested(lazy_id, family), "{family:?}");
        }
        let tail: Vec<_> = draw.text_style.font_family.members[1..].iter().map(font_member_font_id).collect();
        assert!(tail.iter().all(|&id| !fonts.borrow().is_font_known(id)), "no CJK or emoji face opened");
        // Laid out again: still nothing to open.
        assert!(!layout(&mut cx, &draw, texts[1]).has_missing_glyph);
        assert!(tail.iter().all(|&id| !fonts.borrow().is_font_known(id)));

        draw.text_style.font_family = international(FontRole::Regular, true);
        for (lazy, text) in lazy.iter().zip(texts) {
            let eager = layout(&mut cx, &draw, text);
            assert!(!lazy.has_missing_glyph && !eager.has_missing_glyph, "{text}");
            assert_eq!(lazy.size_in_lpxs, eager.size_in_lpxs, "{text}");
            assert_eq!(lazy.rows.len(), eager.rows.len());
            for (a, b) in lazy.rows.iter().zip(&eager.rows) {
                let metrics = |row: &crate::text::layouter::LaidoutRow| {
                    (row.width_in_lpxs, row.ascender_in_lpxs, row.descender_in_lpxs, row.line_gap_in_lpxs, row.cap_height_in_lpxs)
                };
                assert_eq!(metrics(a), metrics(b), "{text}");
                let glyphs = |row: &crate::text::layouter::LaidoutRow| {
                    row.glyphs.iter().map(|g| (g.font.id(), g.id, g.cluster, g.origin_in_lpxs.x, g.advance_in_ems)).collect::<Vec<_>>()
                };
                assert_eq!(glyphs(a), glyphs(b), "{text}");
            }
        }
    }

    /// Mixed CJK weights, fullwidth punctuation, text and emoji presentation, keycaps and
    /// ZWJ sequences each draw from the face the eager chain used, on the first layout and
    /// on the second, which asks for nothing more.
    #[test]
    fn cjk_and_emoji_draw_from_the_eager_faces_on_first_and_second_layout() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        let regular = international(FontRole::Regular, false);
        let bold = international(FontRole::Bold, false);
        let [plex, lxgw, emoji] = [0, 1, 2].map(|i| font_member_font_id(&regular.members[i]));
        let lxgw_bold = font_member_font_id(&bold.members[1]);
        assert_ne!(lxgw, lxgw_bold, "bold CJK is LXGW WenKai Bold");
        let cases: [(&FontFamily, &str, _); 9] = [
            (&regular, "Text 中文", vec![plex, plex, plex, plex, lxgw, lxgw]),
            (&bold, "中文", vec![lxgw_bold, lxgw_bold]),
            (&regular, "\u{FF01}\u{FF0C}\u{3001}\u{3002}", vec![lxgw; 4]),
            (&regular, "\u{261D}", vec![lxgw]),
            (&regular, "\u{261D}\u{FE0F}", vec![emoji]),
            (&regular, "\u{26A1}\u{FE0E}", vec![emoji]),
            (&regular, "1\u{FE0F}\u{20E3}", vec![emoji]),
            (&regular, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", vec![emoji]),
            (&bold, "\u{2B06}\u{2605}", vec![lxgw_bold, lxgw_bold]),
        ];
        for (family, text, expected) in cases {
            draw.text_style.font_family = family.clone();
            let id = draw.text_style.font_family_id();
            let faces = |laidout: &LaidoutText| {
                let mut clusters: Vec<_> = Vec::new();
                for glyph in &laidout.rows[0].glyphs {
                    assert_ne!(glyph.id, 0, "{text:?} is covered");
                    if clusters.last().map_or(true, |&(cluster, _)| cluster != glyph.cluster) {
                        clusters.push((glyph.cluster, glyph.font.id()));
                    } else {
                        assert_eq!(clusters.last().unwrap().1, glyph.font.id(), "{text:?}: one face per cluster");
                    }
                }
                clusters.into_iter().filter(|&(cluster, _)| !text[cluster..].starts_with(' ')).map(|(_, font)| font).collect::<Vec<_>>()
            };
            let first = layout(&mut cx, &draw, text);
            assert!(!first.has_missing_glyph, "{text:?}");
            assert_eq!(faces(&first), expected, "{text:?}");
            let fonts = fonts(&mut cx);
            let state = |fonts: &Fonts| {
                let requested = [LazyFontFamily::Cjk, LazyFontFamily::Emoji].map(|lazy| fonts.lazy_font_is_requested(id, lazy));
                (fonts.font_family_generation(), requested)
            };
            let after_first = state(&fonts.borrow());
            let second = layout(&mut cx, &draw, text);
            assert_eq!(faces(&second), expected, "{text:?}");
            assert_eq!(state(&fonts.borrow()), after_first, "{text:?}: the second layout asks for nothing more");
        }
    }

    /// A plain symbol both lazy faces draw keeps the text face when the emoji face came first, and
    /// one the eager face covers opens no CJK face.
    #[test]
    fn a_plain_symbol_draws_from_the_text_face_after_an_emoji() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        for symbol in ["\u{261D}", "\u{24C2}"] {
            // A family of its own: nothing asked for yet.
            let mut members = international(FontRole::Regular, false).members.to_vec();
            members[0].asc += symbol.chars().next().unwrap() as u32 as f32 * 1e-6;
            draw.text_style.font_family = family(members);
            let id = draw.text_style.font_family_id();
            let [lxgw, emoji] = [1, 2].map(|i| font_member_font_id(&draw.text_style.font_family.members[i]));
            let face = |laidout: &LaidoutText| laidout.rows[0].glyphs[0].font.id();
            assert_eq!(face(&layout(&mut cx, &draw, "\u{1F600}")), emoji);
            layout(&mut cx, &draw, "\u{2122} \u{2192}");
            assert!(!fonts(&mut cx).borrow().lazy_font_is_requested(id, LazyFontFamily::Cjk), "the text face has these");
            for _ in 0..2 {
                assert_eq!(face(&layout(&mut cx, &draw, symbol)), lxgw, "{symbol:?}");
            }
        }
    }

    /// A system font marked `on_demand` is looked up by the first text of its family, not by the apply.
    #[test]
    fn an_on_demand_system_font_is_looked_up_when_its_family_draws() {
        use crate::{makepad_platform::{makepad_script::script_eval, *}, text::system_faces::lookups_started};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| {
            crate::script_mod(vm);
            DrawText::script_new(vm)
        });
        for on_demand in [false, true] {
            let before = lookups_started(&mut cx);
            draw.text_style.font_family = cx.with_vm(|vm| {
                let value = script_eval!(vm, {
                    use mod.text.*
                    FontFamily{face := FontMember{system: "MakepadNoSuchFace" italic: #(on_demand) on_demand: #(on_demand)}}
                });
                FontFamily::script_from_value(vm, value)
            });
            assert_eq!(lookups_started(&mut cx) - before, usize::from(!on_demand), "on_demand: {on_demand}");
            layout(&mut cx, &draw, "a");
            assert_eq!(lookups_started(&mut cx) - before, 1, "on_demand: {on_demand}");
        }
    }

    /// A symbol no face draws asks for the face its range names once; later layouts find the
    /// family complete and ask for nothing (no load on every frame).
    #[test]
    fn an_uncovered_symbol_opens_its_lazy_face_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        draw.text_style.font_family = international(FontRole::Regular, false);
        let id = draw.text_style.font_family_id();
        let lxgw = font_member_font_id(&draw.text_style.font_family.members[1]);
        // Unassigned, in the fullwidth block the CJK face claims.
        let text = "a\u{FFEF}";
        assert!(layout(&mut cx, &draw, text).has_missing_glyph);
        let fonts = fonts(&mut cx);
        assert!(fonts.borrow().lazy_font_is_requested(id, LazyFontFamily::Cjk));
        assert!(!fonts.borrow().lazy_font_is_requested(id, LazyFontFamily::Emoji));
        assert!(fonts.borrow().is_font_known(lxgw));
        for _ in 0..2 {
            assert!(layout(&mut cx, &draw, text).has_missing_glyph);
            let generation = fonts.borrow().font_family_generation();
            assert_eq!(
                draw.text_style.font_family.loaded_fonts_generation.get(),
                Some((id, generation, cx.script_resource_generation())),
                "the family is complete: nothing is read again"
            );
            for lazy in [LazyFontFamily::Cjk, LazyFontFamily::Emoji] {
                assert!(!fonts.borrow_mut().take_lazy_font_request(id, lazy, text));
            }
        }
    }

    /// A lazy face whose file is missing or is not a font leaves the family without a panic,
    /// once: the family completes without it and later layouts read nothing again.
    #[test]
    fn a_missing_or_damaged_lazy_face_degrades_once() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut draw = cx.with_vm(|vm| DrawText::script_new(vm));
        let plex = &FontSet::International.policy().regular.members[0];
        let missing = FontMemberDef { resource_path: resource("NoSuchFace.ttf"), id: "missing".into(), lazy: Some(LazyFontFamily::Cjk), ..Default::default() };
        let damaged = FontMemberDef {
            resource_path: concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into(),
            id: "damaged".into(),
            lazy: Some(LazyFontFamily::Emoji),
            ..Default::default()
        };
        let [missing_id, damaged_id] = [&missing, &damaged].map(font_member_font_id);
        draw.text_style.font_family = family(vec![member(plex, None), missing, damaged]);
        let id = draw.text_style.font_family_id();
        let text = "a\u{4E2D}\u{1F600}";
        let mut settled = None;
        for round in 0..3 {
            let laidout = layout(&mut cx, &draw, text);
            assert!(laidout.has_missing_glyph);
            assert_ne!(laidout.rows[0].glyphs[0].id, 0, "the Latin face still draws");
            let fonts = fonts(&mut cx);
            for (lazy, font) in [(LazyFontFamily::Cjk, missing_id), (LazyFontFamily::Emoji, damaged_id)] {
                assert!(fonts.borrow().lazy_font_is_requested(id, lazy));
                assert!(fonts.borrow().is_font_unavailable(font) && !fonts.borrow().is_font_known(font));
                assert!(!fonts.borrow_mut().take_lazy_font_request(id, lazy, text));
            }
            let generation = fonts.borrow().font_family_generation();
            if round > 0 {
                assert_eq!(settled, Some(generation), "nothing asked for or defined again");
                assert_eq!(
                    draw.text_style.font_family.loaded_fonts_generation.get(),
                    Some((id, generation, cx.script_resource_generation())),
                    "the family is complete without them"
                );
            }
            settled = Some(generation);
        }
    }
}

pub fn register_font_bytes(cx: &mut Cx, id: FontId, bytes: Vec<u8>) -> bool {
    register_font_bytes_with_variations(cx, id, HostBuf::from_vec(bytes), None, Vec::new())
}

/// [`register_font_bytes`] for an instance of a variable font: `weight` sets its `wght` axis
/// (`None` keeps the default) and `variations` its other axes, as `(tag, value)`; axes the font
/// lacks are ignored. `data` is shared, so several instances of one font hold one copy.
pub fn register_font_bytes_with_variations(
    cx: &mut Cx,
    id: FontId,
    data: HostBuf,
    weight: Option<f32>,
    variations: Vec<(u32, f32)>,
) -> bool {
    CxDraw::lazy_construct_fonts(cx);
    let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
    let def = FontDefinition {
        data,
        index: 0,
        ascender_fudge_in_ems: 0.0,
        descender_fudge_in_ems: 0.0,
        weight,
        variations,
    };
    let registered = fonts.borrow_mut().try_define_font(id, def);
    registered
}
pub fn unregister_font(cx: &mut Cx, id: FontId) -> bool {
    cx.get_global_ref::<Rc<RefCell<Fonts>>>().cloned().is_some_and(|fonts| fonts.borrow_mut().undefine_font(id))
}

/// Reads a font member's resource unless `get_resource_font_bytes_by_path` can map it.
/// Local files and stored Android assets bypass the resource table's duplicate heap copy.
fn load_font_resource(cx: &mut Cx, path: &str) {
    #[cfg(not(target_arch = "wasm32"))]
    if std::path::Path::new(path).is_file() {
        return;
    }
    #[cfg(target_os = "android")]
    if cx.get_resource_font_asset_bytes_by_path(path).is_some() {
        return;
    }
    cx.load_script_resource_by_path(path);
}
