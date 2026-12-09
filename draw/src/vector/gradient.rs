//! GPU gradient texture encoding, `RGBA32F` metadata layout, and CPU mirror evaluation.
//!
//! Each row of `DrawVector::gradient_texture` is [`GRADIENT_TEX_WIDTH`] (`260`) `RGBA32F` texels
//! (~4.16 KiB/row, 8x smaller than the old 2048-texel rows):
//! - Texels `0..256`: premultiplied RGBA color ramp sampled with manual 2-tap lerp in the shader.
//! - Texel `256` (`m0`): `(inv_a, inv_b, inv_c, inv_d)` inverse linear 2x2 matrix into normalized
//!   gradient space.
//! - Texel `257` (`m1`): `(origin_x, origin_y, spread_mode, alpha)` where `origin` is the exact
//!   `f32` content-space anchor (`p0` for linear, `c` for radial), `spread_mode` is `0=Pad`,
//!   `1=Repeat`, `2=Reflect`, and `alpha` is `fill_opacity * opacity` (or `stroke_opacity * opacity`).
//! - Texel `258` (`m2`):
//!   - Linear: `(degenerate_t, 0.0, 0.0, 0.0)`.
//!   - Radial: `(r_norm, fr_norm, fx_norm, fy_norm)` with center at `(0, 0)`.
//! - Texel `259` (`m3`): `(mode, 0.0, 0.0, 0.0)` where `0 = legacy vertex params`, `1 = metadata
//!   linear`, `2 = metadata radial`.

use crate::makepad_platform::*;
use makepad_svg::document::Transform2d;
use makepad_svg::paint::GradientStop;
use makepad_svg::values::SpreadMethod;

/// Color ramp width per gradient texture row.
pub const GRADIENT_RAMP_WIDTH: usize = 256;
/// Trailing `RGBA32F` metadata texels per gradient texture row.
pub const GRADIENT_META_TEXELS: usize = 4;
/// Total width of `gradient_texture` in RGBA32F texels.
pub const GRADIENT_TEX_WIDTH: usize = GRADIENT_RAMP_WIDTH + GRADIENT_META_TEXELS;
/// Maximum finite magnitude written into legacy f16 vertex preview params so coordinates
/// exceeding 65,504 never pack to `Inf`/`NaN` in `VectorVertexPacked`.
pub const GRADIENT_PARAM_CLAMP: f32 = 60_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpuGradientKind {
    Legacy,
    Linear {
        degenerate_t: f32,
    },
    Radial {
        r_norm: f32,
        fr_norm: f32,
        fx_norm: f32,
        fy_norm: f32,
    },
}

/// Exact `f32` per-gradient geometry, spread mode, and opacity metadata stored in `gradient_texture`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuGradientMeta {
    /// 2x2 inverse linear matrix `(a, b, c, d)` mapping `(p - origin)` to normalized gradient space.
    pub inv_linear: [f32; 4],
    /// Exact `f32` content-space origin (`p0` for linear, `c` for radial).
    pub origin: [f32; 2],
    pub spread: SpreadMethod,
    pub alpha: f32,
    pub kind: GpuGradientKind,
}

impl Default for GpuGradientMeta {
    fn default() -> Self {
        Self {
            inv_linear: [0.0; 4],
            origin: [0.0; 2],
            spread: SpreadMethod::Pad,
            alpha: 1.0,
            kind: GpuGradientKind::Legacy,
        }
    }
}

impl GpuGradientMeta {
    /// Builds exact `f32` metadata for a linear gradient from `(x1, y1)` to `(x2, y2)` in gradient
    /// space mapped to content space by `grad_to_content`.
    pub fn from_linear(
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        grad_to_content: &Transform2d,
        spread: SpreadMethod,
        alpha: f32,
    ) -> Self {
        let alpha = if alpha.is_finite() { alpha.clamp(0.0, 1.0) } else { 0.0 };
        let (x1, y1, x2, y2) = (f64::from(x1), f64::from(y1), f64::from(x2), f64::from(y2));
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len2 = dx * dx + dy * dy;
        if !(len2.is_finite() && len2 > 1e-12 && grad_to_content.is_finite()) {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Linear { degenerate_t: 1.0 },
            };
        }

        let (ga, gb, gc, gd, ge, gf) = (
            f64::from(grad_to_content.a),
            f64::from(grad_to_content.b),
            f64::from(grad_to_content.c),
            f64::from(grad_to_content.d),
            f64::from(grad_to_content.e),
            f64::from(grad_to_content.f),
        );
        let ox = (ga * x1 + gc * y1 + ge) as f32;
        let oy = (gb * x1 + gd * y1 + gf) as f32;

        // L = G * [[dx, -dy], [dy, dx]] maps (1, 0) -> G*(dx, dy) and (0, 1) -> G*(-dy, dx).
        let la = ga * dx + gc * dy;
        let lc = -ga * dy + gc * dx;
        let lb = gb * dx + gd * dy;
        let ld = -gb * dy + gd * dx;
        let det = la * ld - lb * lc;
        if !(det.is_finite() && det.abs() > 1e-18 && ox.is_finite() && oy.is_finite()) {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Linear { degenerate_t: 1.0 },
            };
        }
        let inv = [
            (ld / det) as f32,
            (-lb / det) as f32,
            (-lc / det) as f32,
            (la / det) as f32,
        ];
        if !inv.iter().all(|v| v.is_finite()) {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Linear { degenerate_t: 1.0 },
            };
        }
        Self {
            inv_linear: inv,
            origin: [ox, oy],
            spread,
            alpha,
            kind: GpuGradientKind::Linear { degenerate_t: 0.0 },
        }
    }

    /// Builds exact `f32` metadata for an SVG 2 two-circle radial gradient `(cx, cy, r)` and
    /// focal circle `(fx, fy, fr)` in gradient space mapped to content space by `grad_to_content`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_radial(
        cx: f32,
        cy: f32,
        r: f32,
        fx: f32,
        fy: f32,
        fr: f32,
        grad_to_content: &Transform2d,
        spread: SpreadMethod,
        alpha: f32,
    ) -> Self {
        let alpha = if alpha.is_finite() { alpha.clamp(0.0, 1.0) } else { 0.0 };
        let r64 = if r.is_finite() { f64::from(r).max(0.0) } else { 0.0 };
        let fr64 = if fr.is_finite() { f64::from(fr).max(0.0) } else { 0.0 };
        let scale = r64.max(fr64);
        if !(scale.is_finite() && scale > 1e-12 && grad_to_content.is_finite()) {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Radial {
                    r_norm: 0.0,
                    fr_norm: 0.0,
                    fx_norm: 0.0,
                    fy_norm: 0.0,
                },
            };
        }

        let cx64 = f64::from(cx);
        let cy64 = f64::from(cy);
        let mut fx64 = f64::from(fx);
        let mut fy64 = f64::from(fy);
        // Clamp focal point inside 0.999 * r of center when fr == 0 per SVG 1.1 §13.2.3.
        if fr64 <= 1e-6 && r64 > 1e-6 {
            let fxc = fx64 - cx64;
            let fyc = fy64 - cy64;
            let dist = fxc.hypot(fyc);
            let max_dist = r64 * 0.999;
            if dist >= max_dist && dist > 0.0 {
                let k = max_dist / dist;
                fx64 = cx64 + fxc * k;
                fy64 = cy64 + fyc * k;
            }
        }

        let (ga, gb, gc, gd, ge, gf) = (
            f64::from(grad_to_content.a),
            f64::from(grad_to_content.b),
            f64::from(grad_to_content.c),
            f64::from(grad_to_content.d),
            f64::from(grad_to_content.e),
            f64::from(grad_to_content.f),
        );
        let ox = (ga * cx64 + gc * cy64 + ge) as f32;
        let oy = (gb * cx64 + gd * cy64 + gf) as f32;

        let la = ga * scale;
        let lc = gc * scale;
        let lb = gb * scale;
        let ld = gd * scale;
        let det = la * ld - lb * lc;
        if !(det.is_finite() && det.abs() > 1e-18 && ox.is_finite() && oy.is_finite()) {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Radial {
                    r_norm: 0.0,
                    fr_norm: 0.0,
                    fx_norm: 0.0,
                    fy_norm: 0.0,
                },
            };
        }
        let inv = [
            (ld / det) as f32,
            (-lb / det) as f32,
            (-lc / det) as f32,
            (la / det) as f32,
        ];
        let r_norm = (r64 / scale) as f32;
        let fr_norm = (fr64 / scale) as f32;
        let fx_norm = ((fx64 - cx64) / scale) as f32;
        let fy_norm = ((fy64 - cy64) / scale) as f32;
        if !inv.iter().all(|v| v.is_finite())
            || !(r_norm.is_finite() && fr_norm.is_finite() && fx_norm.is_finite() && fy_norm.is_finite())
        {
            return Self {
                inv_linear: [0.0; 4],
                origin: [0.0; 2],
                spread,
                alpha,
                kind: GpuGradientKind::Radial {
                    r_norm: 0.0,
                    fr_norm: 0.0,
                    fx_norm: 0.0,
                    fy_norm: 0.0,
                },
            };
        }
        Self {
            inv_linear: inv,
            origin: [ox, oy],
            spread,
            alpha,
            kind: GpuGradientKind::Radial {
                r_norm,
                fr_norm,
                fx_norm,
                fy_norm,
            },
        }
    }

    pub fn to_texels(&self) -> [[f32; 4]; GRADIENT_META_TEXELS] {
        let spread = match self.spread {
            SpreadMethod::Pad => 0.0,
            SpreadMethod::Repeat => 1.0,
            SpreadMethod::Reflect => 2.0,
        };
        let m0 = self.inv_linear;
        let m1 = [self.origin[0], self.origin[1], spread, self.alpha];
        let (m2, mode) = match self.kind {
            GpuGradientKind::Legacy => ([0.0; 4], 0.0),
            GpuGradientKind::Linear { degenerate_t } => ([degenerate_t, 0.0, 0.0, 0.0], 1.0),
            GpuGradientKind::Radial {
                r_norm,
                fr_norm,
                fx_norm,
                fy_norm,
            } => ([r_norm, fr_norm, fx_norm, fy_norm], 2.0),
        };
        let m3 = [mode, 0.0, 0.0, 0.0];
        [m0, m1, m2, m3]
    }

    /// Exact bit-level deduplication key for a gradient's metadata.
    pub fn dedup_bits(&self) -> [u32; 16] {
        let t = self.to_texels();
        let mut out = [0u32; 16];
        for (i, texel) in t.iter().enumerate() {
            for (j, &v) in texel.iter().enumerate() {
                out[i * 4 + j] = v.to_bits();
            }
        }
        out
    }
}

/// Clamps a legacy f16 preview parameter to prevent `f16` overflow to `Inf`/`NaN`.
#[inline]
pub fn clamp_gradient_preview_param(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-GRADIENT_PARAM_CLAMP, GRADIENT_PARAM_CLAMP)
    } else {
        0.0
    }
}

/// Sample multi-stop gradient at parameter `t` in `[0, 1]`. Stops must be sorted by offset;
/// stop colors are premultiplied RGBA.
pub fn sample_gradient_stops(stops: &[GradientStop], t: f32) -> (f32, f32, f32, f32) {
    if stops.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    if stops.len() == 1 || t <= stops[0].offset {
        let c = &stops[0].color;
        return (c[0], c[1], c[2], c[3]);
    }
    let last = stops.len() - 1;
    if t >= stops[last].offset {
        let c = &stops[last].color;
        return (c[0], c[1], c[2], c[3]);
    }
    for i in 1..stops.len() {
        if t <= stops[i].offset {
            let range = stops[i].offset - stops[i - 1].offset;
            let seg_t = if range > 1e-6 {
                (t - stops[i - 1].offset) / range
            } else {
                0.0
            };
            let a = &stops[i - 1].color;
            let b = &stops[i].color;
            return (
                a[0] + (b[0] - a[0]) * seg_t,
                a[1] + (b[1] - a[1]) * seg_t,
                a[2] + (b[2] - a[2]) * seg_t,
                a[3] + (b[3] - a[3]) * seg_t,
            );
        }
    }
    let c = &stops[last].color;
    (c[0], c[1], c[2], c[3])
}

/// Appends one `GRADIENT_TEX_WIDTH` (`260`) row of `RGBA32F` data: 256 ramp texels + 4 metadata texels.
pub fn encode_gradient_row(
    stops: &[GradientStop],
    meta: Option<&GpuGradientMeta>,
    out: &mut Vec<f32>,
) {
    out.reserve(GRADIENT_TEX_WIDTH * 4);
    for i in 0..GRADIENT_RAMP_WIDTH {
        let t = i as f32 / (GRADIENT_RAMP_WIDTH - 1) as f32;
        let (r, g, b, a) = sample_gradient_stops(stops, t);
        let c = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
        out.extend_from_slice(&[c(r), c(g), c(b), a.clamp(0.0, 1.0)]);
    }
    let texels = meta.copied().unwrap_or_default().to_texels();
    for texel in texels {
        out.extend_from_slice(&texel);
    }
}

/// Exact CPU mirror of `DrawVector`'s fragment shader gradient evaluation for a metadata row
/// in `gradient_texture_data`. Useful for verifying uploaded GPU texture data in unit tests.
pub fn eval_gpu_gradient_row(tex_data: &[f32], row: usize, pos: [f32; 2]) -> [f32; 4] {
    let row_base = row * GRADIENT_TEX_WIDTH * 4;
    if row_base + GRADIENT_TEX_WIDTH * 4 > tex_data.len() {
        return [0.0; 4];
    }
    let fetch = |col: usize| -> [f32; 4] {
        let idx = row_base + col * 4;
        [tex_data[idx], tex_data[idx + 1], tex_data[idx + 2], tex_data[idx + 3]]
    };
    let sample_ramp = |t: f32| -> [f32; 4] {
        let tc = t.clamp(0.0, 1.0) * (GRADIENT_RAMP_WIDTH - 1) as f32;
        let i0 = tc.floor() as usize;
        let i1 = (i0 + 1).min(GRADIENT_RAMP_WIDTH - 1);
        let f = tc - i0 as f32;
        let c0 = fetch(i0);
        let c1 = fetch(i1);
        [
            c0[0] + (c1[0] - c0[0]) * f,
            c0[1] + (c1[1] - c0[1]) * f,
            c0[2] + (c1[2] - c0[2]) * f,
            c0[3] + (c1[3] - c0[3]) * f,
        ]
    };
    let apply_spread = |t: f32, spread: f32| -> f32 {
        if spread > 1.5 {
            let m = t - 2.0 * (t * 0.5).floor();
            if m > 1.0 { 2.0 - m } else { m }
        } else if spread > 0.5 {
            t - t.floor()
        } else {
            t.clamp(0.0, 1.0)
        }
    };

    let m0 = fetch(256);
    let m1 = fetch(257);
    let m2 = fetch(258);
    let m3 = fetch(259);
    let qx = pos[0] - m1[0];
    let qy = pos[1] - m1[1];
    let alpha = m1[3];

    if m3[0] > 1.5 {
        // Metadata radial
        let r = m2[0];
        let fr = m2[1];
        if r <= 1e-6 && fr <= 1e-6 {
            let c = sample_ramp(1.0);
            return [c[0] * alpha, c[1] * alpha, c[2] * alpha, c[3] * alpha];
        }
        let gpx = m0[0] * qx + m0[2] * qy;
        let gpy = m0[1] * qx + m0[3] * qy;
        let fx = m2[2];
        let fy = m2[3];
        let dcx = -fx;
        let dcy = -fy;
        let dpx = gpx - fx;
        let dpy = gpy - fy;
        let dr = r - fr;
        let qa = dcx * dcx + dcy * dcy - dr * dr;
        let qb = dpx * dcx + dpy * dcy + fr * dr;
        let qc = dpx * dpx + dpy * dpy - fr * fr;
        let mut t = 0.0f32;
        let mut valid = false;
        if qa.abs() < 1e-7 {
            if qb.abs() > 1e-7 {
                let lin_t = qc / (2.0 * qb);
                if fr + lin_t * dr >= -1e-5 {
                    t = lin_t;
                    valid = true;
                }
            }
        } else {
            let disc = qb * qb - qa * qc;
            if disc >= -1e-6 {
                let sq = disc.max(0.0).sqrt();
                let t0 = (qb + sq) / qa;
                let t1 = (qb - sq) / qa;
                let v0 = (fr + t0 * dr) >= -1e-5;
                let v1 = (fr + t1 * dr) >= -1e-5;
                if v0 && v1 {
                    t = t0.max(t1);
                    valid = true;
                } else if v0 {
                    t = t0;
                    valid = true;
                } else if v1 {
                    t = t1;
                    valid = true;
                }
            }
        }
        if !valid {
            return [0.0; 4];
        }
        let st = apply_spread(t, m1[2]);
        let c = sample_ramp(st);
        [c[0] * alpha, c[1] * alpha, c[2] * alpha, c[3] * alpha]
    } else if m3[0] > 0.5 {
        // Metadata linear
        let t = m0[0] * qx + m0[2] * qy + m2[0];
        let st = apply_spread(t, m1[2]);
        let c = sample_ramp(st);
        [c[0] * alpha, c[1] * alpha, c[2] * alpha, c[3] * alpha]
    } else {
        sample_ramp(0.0)
    }
}

/// Records that indices from `first` on pick as `id` (see `CxGeometry::pick_ranges`). Before
/// the first run the id is 0, the draw call's own.
pub fn push_pick_run(ranges: &mut Vec<[u32; 2]>, first: u32, id: u32) {
    if ranges.last().map_or(0, |run| run[1]) == id {
        return;
    }
    if ranges.last().is_some_and(|run| run[0] == first) {
        let last = ranges.len() - 1;
        ranges[last][1] = id;
        let before = if last == 0 { 0 } else { ranges[last - 1][1] };
        if before == id {
            ranges.pop();
        }
    } else {
        ranges.push([first, id]);
    }
}

/// Swap upload storage back into the session scratch buffer. Each geometry
/// slot reuses its textures and their CPU storage on subsequent redraws.
pub(crate) fn upload_feather_texture(cx: &mut Cx, texture: &mut Option<Texture>, values: &mut Vec<f32>) {
    let texels = values.len() / 4;
    let width = texels.clamp(1, 2048);
    let height = texels.div_ceil(width).max(1);
    let texture = texture.get_or_insert_with(|| {
        Texture::new_with_format(
            cx,
            TextureFormat::VecRGBAf32 {
                width,
                height,
                data: None,
                updated: TextureUpdated::Empty,
            },
        )
    });
    let format = texture.get_format(cx);
    let recycled = match format {
        TextureFormat::VecRGBAf32 { data, .. } => data.take().unwrap_or_default(),
        _ => unreachable!("feather textures use RGBA32F"),
    };
    let mut upload = std::mem::replace(values, recycled);
    upload.resize(width * height * 4, 0.0);
    *format = TextureFormat::VecRGBAf32 {
        width,
        height,
        data: Some(upload),
        updated: TextureUpdated::Full,
    };
    values.clear();
}

/// Converts a `VectorPaint` and optional effect bbox into `(grad_type, grad_params, vertex_color)`,
/// clamping legacy f16 preview coordinates so values > 65,504 never overflow to `Inf`/`NaN`.
pub(crate) fn paint_to_vertex_params(
    paint: &makepad_svg::paint::VectorPaint,
    effect_bbox: Option<[f32; 4]>,
) -> (f32, [f32; 4], [f32; 4]) {
    match paint {
        makepad_svg::paint::VectorPaint::Solid { color } => (0.0, effect_bbox.unwrap_or([0.0; 4]), *color),
        makepad_svg::paint::VectorPaint::LinearGradient { x0, y0, x1, y1, stops } => {
            let c0 = stops.first().map_or([1.0; 4], |s| s.color);
            (
                1.0,
                [
                    clamp_gradient_preview_param(*x0),
                    clamp_gradient_preview_param(*y0),
                    clamp_gradient_preview_param(*x1),
                    clamp_gradient_preview_param(*y1),
                ],
                c0,
            )
        }
        makepad_svg::paint::VectorPaint::RadialGradient { cx, cy, rx, ry, stops } => {
            let c0 = stops.first().map_or([1.0; 4], |s| s.color);
            (
                2.0,
                [
                    clamp_gradient_preview_param(*cx),
                    clamp_gradient_preview_param(*cy),
                    clamp_gradient_preview_param(*rx),
                    clamp_gradient_preview_param(*ry),
                ],
                c0,
            )
        }
    }
}

/// Uploads accumulated gradient rows into `gradient_texture` and rewrites gradient vertex
/// `param5` row indices into normalized texture V coordinates.
pub(crate) fn upload_gradient_texture(
    cx: &mut Cx,
    gradient_row_count: usize,
    gradient_texture_data: &mut Vec<f32>,
    gradient_texture: &mut Option<Texture>,
    acc_verts: &mut [f32],
    texture_slot_0: &mut Option<Texture>,
) {
    use crate::vector::VECTOR_FLOATS_PER_VERTEX;
    if gradient_row_count == 0 {
        *gradient_texture = None;
        *texture_slot_0 = None;
        return;
    }
    let height = gradient_row_count;
    let tex = gradient_texture.get_or_insert_with(|| {
        Texture::new_with_format(
            cx,
            TextureFormat::VecRGBAf32 {
                width: GRADIENT_TEX_WIDTH,
                height,
                data: None,
                updated: TextureUpdated::Empty,
            },
        )
    });
    let format = tex.get_format(cx);
    *format = TextureFormat::VecRGBAf32 {
        width: GRADIENT_TEX_WIDTH,
        height,
        data: Some(std::mem::take(gradient_texture_data)),
        updated: TextureUpdated::Full,
    };
    *texture_slot_0 = Some(tex.clone());

    let num_verts = acc_verts.len() / VECTOR_FLOATS_PER_VERTEX;
    for vi in 0..num_verts {
        let base = vi * VECTOR_FLOATS_PER_VERTEX;
        let sm = acc_verts[base + 8];
        if sm < -0.5 && sm > -1.5 {
            continue;
        }
        let grad_type = acc_verts[base + 11];
        let p5 = &mut acc_verts[base + 16];
        if grad_type > 0.5 && *p5 >= 0.0 {
            *p5 = (*p5 + 0.5) / height as f32;
        } else if *p5 < 0.0 {
            *p5 = 0.0;
        }
    }
}

/// Appends one rounded-rect shadow quad to `acc_verts` / `acc_indices`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_shadow_quad(
    acc_verts: &mut Vec<f32>,
    acc_indices: &mut Vec<u32>,
    color: [f32; 4],
    shape_id: f32,
    zbias: f32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    corner: f32,
    blur: f32,
    offset_x: f32,
    offset_y: f32,
) -> Result<(), crate::vector::GeometryFull> {
    use crate::vector::{vector_mesh_fits, GeometryFull, VECTOR_FLOATS_PER_VERTEX};
    let cx = x + w * 0.5 + offset_x;
    let cy = y + h * 0.5 + offset_y;
    let hx = w * 0.5;
    let hy = h * 0.5;
    let pad = blur * 3.0;
    let (x0, y0, x1, y1) = (cx - hx - pad, cy - hy - pad, cx + hx + pad, cy + hy + pad);
    let had = acc_verts.len() / VECTOR_FLOATS_PER_VERTEX;
    let full = GeometryFull { vertices: had + 4, indices: acc_indices.len() + 6 };
    if !vector_mesh_fits(full.vertices, full.indices)
        || acc_verts.try_reserve(4 * VECTOR_FLOATS_PER_VERTEX).is_err()
        || acc_indices.try_reserve(6).is_err()
    {
        return Err(full);
    }
    let base = had as u32;
    for &(vx, vy) in &[(x0, y0), (x1, y0), (x1, y1), (x0, y1)] {
        acc_verts.extend_from_slice(&[
            vx, vy, 0.5, 1.0,
            color[0], color[1], color[2], color[3],
            -1.0, 0.0, shape_id,
            cx, cy, hx, hy, corner, blur,
            0.0, zbias,
        ]);
    }
    acc_indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::push_pick_run;

    #[test]
    fn pick_ids_record_only_changes() {
        let mut ranges = Vec::new();
        push_pick_run(&mut ranges, 0, 0);
        assert!(ranges.is_empty(), "a leading id 0 adds nothing");
        push_pick_run(&mut ranges, 0, 5);
        assert_eq!(ranges, vec![[0, 5]], "a first nonzero id starts a run");
        push_pick_run(&mut ranges, 4, 5);
        assert_eq!(ranges, vec![[0, 5]], "the same id adds nothing");
        push_pick_run(&mut ranges, 6, 7);
        assert_eq!(ranges, vec![[0, 5], [6, 7]], "a new id after indices starts another run");
        push_pick_run(&mut ranges, 6, 8);
        assert_eq!(ranges, vec![[0, 5], [6, 8]], "a change with no indices since overwrites");
        push_pick_run(&mut ranges, 6, 5);
        assert_eq!(ranges, vec![[0, 5]], "an overwrite equal to the run before merges");
        push_pick_run(&mut ranges, 10, 0);
        assert_eq!(ranges, vec![[0, 5], [10, 0]], "id 0 restores the draw call id after a labelled run");
        push_pick_run(&mut ranges, 10, 3);
        assert_eq!(ranges, vec![[0, 5], [10, 3]], "a change with no indices overwrites the call id run");

        let mut ranges = Vec::new();
        push_pick_run(&mut ranges, 0, 4);
        assert_eq!(ranges, vec![[0, 4]], "a fresh table records its first nonzero id");
        push_pick_run(&mut ranges, 0, 0);
        assert!(ranges.is_empty(), "overwriting back to the call id leaves no table");
    }
}
