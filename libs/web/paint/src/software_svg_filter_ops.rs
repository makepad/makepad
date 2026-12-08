//! Pixel kernels & buffer helpers for SVG `<filter>` primitives:
//! - Separable sliding extrema for rectangular `feMorphology` kernels.
//! - 3x3 Sobel alpha-bump normals + `feDistantLight` / `fePointLight` / `feSpotLight`.
//! - Value-noise `feTurbulence`, color-space conversion, transfer functions, compositing, blending.

use super::software_blend::blend;
use super::{Layer, Px, Space};
use makepad_svg::filter::{
    BlendMode as SvgBlendMode, ColorInterp, CompOp, LightSource, TransferFunc, TurbulenceType,
};
use makepad_web_types::BlendMode;


#[derive(Clone)]
pub(super) struct FilterBuf {
    pub(super) bounds: [i32; 4],
    pub(super) subregion: [i32; 4],
    pub(super) interp: ColorInterp,
    pub(super) tainted: bool,
    pub(super) px: Vec<Px>,
}

impl FilterBuf {
    pub(super) fn new(bounds: [i32; 4], subregion: [i32; 4], interp: ColorInterp) -> Self {
        let w = (bounds[2] - bounds[0]).max(0) as usize;
        let h = (bounds[3] - bounds[1]).max(0) as usize;
        Self { bounds, subregion, interp, tainted: false, px: vec![[0.0; 4]; w * h] }
    }

    pub(super) fn size(&self) -> (usize, usize) {
        ((self.bounds[2] - self.bounds[0]).max(0) as usize, (self.bounds[3] - self.bounds[1]).max(0) as usize)
    }

    pub(super) fn get(&self, x: i32, y: i32) -> Px {
        let [x0, y0, x1, y1] = self.bounds;
        if x < x0 || y < y0 || x >= x1 || y >= y1 { return [0.0; 4]; }
        self.px[(y - y0) as usize * (x1 - x0) as usize + (x - x0) as usize]
    }

    pub(super) fn sample_bilinear(&self, x: f32, y: f32) -> Px {
        let (fx, fy) = (x - 0.5, y - 0.5);
        let (x0, y0) = (fx.floor() as i32, fy.floor() as i32);
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let (p00, p10) = (self.get(x0, y0), self.get(x0 + 1, y0));
        let (p01, p11) = (self.get(x0, y0 + 1), self.get(x0 + 1, y0 + 1));
        std::array::from_fn(|k| {
            let a = p00[k] + (p10[k] - p00[k]) * tx;
            let b = p01[k] + (p11[k] - p01[k]) * tx;
            a + (b - a) * ty
        })
    }

    pub(super) fn into_interp(mut self, target: ColorInterp) -> Self {
        if self.interp != target {
            for p in &mut self.px { *p = convert_px(*p, self.interp, target); }
            self.interp = target;
        }
        self
    }

    pub(super) fn into_layer(self, domain: [i32; 4]) -> Layer {
        let srgb = self.into_interp(ColorInterp::Srgb);
        Layer { bounds: srgb.bounds, domain: union_bounds(srgb.bounds, domain), px: srgb.px, alpha: 1.0 }
    }
}

pub(super) fn union_bounds(a: [i32; 4], b: [i32; 4]) -> [i32; 4] {
    if a[0] >= a[2] || a[1] >= a[3] { return b; }
    if b[0] >= b[2] || b[1] >= b[3] { return a; }
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn srgb_to_lin(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

fn lin_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

pub(super) fn convert_px(p: Px, from: ColorInterp, to: ColorInterp) -> Px {
    if from == to || p[3] <= 0.0 { return p; }
    let a = p[3];
    let f = if to == ColorInterp::LinearRgb { srgb_to_lin } else { lin_to_srgb };
    [f(p[0] / a) * a, f(p[1] / a) * a, f(p[2] / a) * a, a]
}

pub(super) fn svg_blend_to_web(mode: SvgBlendMode) -> BlendMode {
    match mode {
        SvgBlendMode::Normal => BlendMode::Normal,
        SvgBlendMode::Multiply => BlendMode::Multiply,
        SvgBlendMode::Screen => BlendMode::Screen,
        SvgBlendMode::Overlay => BlendMode::Overlay,
        SvgBlendMode::Darken => BlendMode::Darken,
        SvgBlendMode::Lighten => BlendMode::Lighten,
        SvgBlendMode::ColorDodge => BlendMode::ColorDodge,
        SvgBlendMode::ColorBurn => BlendMode::ColorBurn,
        SvgBlendMode::HardLight => BlendMode::HardLight,
        SvgBlendMode::SoftLight => BlendMode::SoftLight,
        SvgBlendMode::Difference => BlendMode::Difference,
        SvgBlendMode::Exclusion => BlendMode::Exclusion,
        SvgBlendMode::Hue => BlendMode::Hue,
        SvgBlendMode::Saturation => BlendMode::Saturation,
        SvgBlendMode::Color => BlendMode::Color,
        SvgBlendMode::Luminosity => BlendMode::Luminosity,
    }
}

pub(super) fn eval_transfer(f: &TransferFunc, c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    match f {
        TransferFunc::Identity => c,
        TransferFunc::Table(vals) => {
            if vals.is_empty() { c } else if vals.len() == 1 || c >= 1.0 { *vals.last().unwrap() } else {
                let n = (vals.len() - 1) as f32;
                let k = ((c * n).floor() as usize).min(vals.len() - 2);
                vals[k] + (vals[k + 1] - vals[k]) * (c * n - k as f32)
            }
        }
        TransferFunc::Discrete(vals) => {
            if vals.is_empty() { c } else { vals[((c * vals.len() as f32).floor() as usize).min(vals.len() - 1)] }
        }
        TransferFunc::Linear { slope, intercept } => slope * c + intercept,
        TransferFunc::Gamma { amp, exp, offset } => amp * c.powf(*exp) + offset,
    }
    .clamp(0.0, 1.0)
}

pub(super) fn composite_px(op: CompOp, src: Px, dst: Px) -> Px {
    let (sa, da) = (src[3], dst[3]);
    match op {
        CompOp::Over => std::array::from_fn(|k| (src[k] + dst[k] * (1.0 - sa)).clamp(0.0, 1.0)),
        CompOp::In => std::array::from_fn(|k| (src[k] * da).clamp(0.0, 1.0)),
        CompOp::Out => std::array::from_fn(|k| (src[k] * (1.0 - da)).clamp(0.0, 1.0)),
        CompOp::Atop => std::array::from_fn(|k| (src[k] * da + dst[k] * (1.0 - sa)).clamp(0.0, 1.0)),
        CompOp::Xor => std::array::from_fn(|k| (src[k] * (1.0 - da) + dst[k] * (1.0 - sa)).clamp(0.0, 1.0)),
        CompOp::Lighter => std::array::from_fn(|k| (src[k] + dst[k]).clamp(0.0, 1.0)),
        CompOp::Arithmetic(k1, k2, k3, k4) => {
            let mut out: Px = std::array::from_fn(|k| (k1 * src[k] * dst[k] + k2 * src[k] + k3 * dst[k] + k4).clamp(0.0, 1.0));
            let a = out[3];
            for c in &mut out[..3] { *c = (*c).min(a); }
            out
        }
    }
}

pub(super) fn blend_px(mode: BlendMode, src: Px, dst: Px) -> Px {
    let (sa, da) = (src[3], dst[3]);
    if sa <= 0.0 { return dst; }
    if da <= 0.0 { return src; }
    let bl = blend(mode, [dst[0] / da, dst[1] / da, dst[2] / da], [src[0] / sa, src[1] / sa, src[2] / sa]);
    [
        ((1.0 - da) * src[0] + (1.0 - sa) * dst[0] + sa * da * bl[0]).clamp(0.0, 1.0),
        ((1.0 - da) * src[1] + (1.0 - sa) * dst[1] + sa * da * bl[1]).clamp(0.0, 1.0),
        ((1.0 - da) * src[2] + (1.0 - sa) * dst[2] + sa * da * bl[2]).clamp(0.0, 1.0),
        (sa + da - sa * da).clamp(0.0, 1.0),
    ]
}

/// van Herk sliding extrema: a window crosses at most two blocks of window length.
/// Forward prefix and backward suffix extrema give each output with one combine.
fn morphology_line(line: &[Px], radius: usize, dilate: bool, result: &mut [Px], prefix: &mut [Px]) {
    if radius == 0 {
        result.copy_from_slice(line);
        return;
    }
    let n = line.len();
    let combine = |a: Px, b: Px| -> Px {
        if dilate { [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2]), a[3].max(b[3])] }
        else { [a[0].min(b[0]), a[1].min(b[1]), a[2].min(b[2]), a[3].min(b[3])] }
    };
    if line.iter().all(|p| *p == line[0]) {
        result.fill(line[0]);
    } else {
        let win = 2 * radius + 1;
        for (src, dst) in line.chunks(win).zip(prefix.chunks_mut(win)) {
            let mut value = src[0];
            for (p, out) in src.iter().zip(dst) {
                value = combine(value, *p);
                *out = value;
            }
        }
        // Prefix-only windows at the left edge.
        for (i, dst) in result.iter_mut().take(radius).enumerate() {
            *dst = prefix[(i + radius).min(n - 1)];
        }
        for start in (0..n).step_by(win) {
            let end = (start + win).min(n);
            let mut suffix = line[end - 1];
            for j in (start..end).rev() {
                suffix = combine(suffix, line[j]);
                if j + radius >= n { continue; }
                let right = (j + 2 * radius).min(n - 1);
                result[j + radius] = if right >= end { combine(suffix, prefix[right]) } else { suffix };
            }
        }
    }
    // Outside the input the premultiplied samples are transparent black.
    if !dilate {
        result[..radius].fill([0.0; 4]);
        result[n - radius..].fill([0.0; 4]);
    }
}

pub(super) fn morphology_separable(inp: &FilterBuf, sub: [i32; 4], rx: usize, ry: usize, dilate: bool, out: &mut FilterBuf) {
    let (w, h) = inp.size();
    if w == 0 || h == 0 { return; }
    let (rx, ry) = (rx.min(w), ry.min(h));
    if !dilate && (2 * rx >= w || 2 * ry >= h) { return; }
    let [x0, y0, _, _] = inp.bounds;
    let [l, t, r, b] = sub;
    if r <= l || b <= t { return; }
    let (l, t, r, b) = ((l - x0) as usize, (t - y0) as usize, (r - x0) as usize, (b - y0) as usize);
    let mut tmp = vec![[0.0; 4]; (r - l) * h];
    let mut prefix = vec![[0.0; 4]; w.max(h)];
    let mut result = vec![[0.0; 4]; w.max(h)];
    for (y, row) in inp.px.chunks_exact(w).enumerate() {
        morphology_line(row, rx, dilate, &mut result[..w], &mut prefix[..w]);
        for x in l..r { tmp[(x - l) * h + y] = result[x]; }
    }
    for (x, column) in tmp.chunks_exact(h).enumerate() {
        morphology_line(column, ry, dilate, &mut result[..h], &mut prefix[..h]);
        for y in t..b { out.px[y * w + x + l] = result[y]; }
    }
}

fn alpha_bump_normal(inp: &FilterBuf, x: i32, y: i32, sub: [i32; 4], surface_scale: f32) -> ([f32; 3], f32) {
    let [sx0, sy0, sx1, sy1] = sub;
    let a = |px: i32, py: i32| inp.get(px.clamp(sx0, sx1 - 1), py.clamp(sy0, sy1 - 1))[3];
    let dx = (-a(x - 1, y - 1) + a(x + 1, y - 1) - 2.0 * a(x - 1, y) + 2.0 * a(x + 1, y) - a(x - 1, y + 1) + a(x + 1, y + 1)) * 0.25;
    let dy = (-a(x - 1, y - 1) - 2.0 * a(x, y - 1) - a(x + 1, y - 1) + a(x - 1, y + 1) + 2.0 * a(x, y + 1) + a(x + 1, y + 1)) * 0.25;
    let (nx, ny, nz) = (-surface_scale * dx, -surface_scale * dy, 1.0f32);
    let inv = 1.0 / (nx * nx + ny * ny + nz * nz).sqrt().max(1e-6);
    ([nx * inv, ny * inv, nz * inv], a(x, y) * surface_scale)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_lighting(
    inp: &FilterBuf, sub_bounds: [i32; 4], specular: bool, lc: Px,
    surface_scale: f32, k: f32, exp: f32, light: LightSource, prim_scale: (f32, f32), sp: Space, out: &mut FilterBuf,
) {
    let [fx0, fy0, fx1, _] = out.bounds;
    let fw = (fx1 - fx0) as usize;
    let [sx0, sy0, sx1, sy1] = sub_bounds;
    let scale_z = if (prim_scale.0 - 1.0).abs() < 1e-6 && (prim_scale.1 - 1.0).abs() < 1e-6 {
        1.0
    } else {
        prim_scale.0.hypot(prim_scale.1) * std::f32::consts::FRAC_1_SQRT_2
    };
    let norm3 = |x: f32, y: f32, z: f32| {
        let inv = 1.0 / (x * x + y * y + z * z).sqrt().max(1e-6);
        [x * inv, y * inv, z * inv]
    };
    let distant_l = if let LightSource::Distant { azimuth_deg, elevation_deg } = light {
        let ((s_az, c_az), (s_el, c_el)) = (azimuth_deg.to_radians().sin_cos(), elevation_deg.to_radians().sin_cos());
        Some([c_az * c_el, s_az * c_el, s_el])
    } else { None };
    for y in sy0..sy1 {
        for x in sx0..sx1 {
            let (n, z) = alpha_bump_normal(inp, x, y, sub_bounds, surface_scale);
            let (l, atten) = match light {
                LightSource::Distant { .. } => (distant_l.unwrap(), 1.0f32),
                LightSource::Point { x: px, y: py, z: pz } => {
                    let pt = sp.local(x as f32 + 0.5, y as f32 + 0.5);
                    (norm3(px * prim_scale.0 - pt.x, py * prim_scale.1 - pt.y, pz * scale_z - z), 1.0)
                }
                LightSource::Spot { x: px, y: py, z: pz, points_at_x, points_at_y, points_at_z, specular_exponent, limiting_cone_angle } => {
                    let pt = sp.local(x as f32 + 0.5, y as f32 + 0.5);
                    let (lx, ly, lz) = (px * prim_scale.0, py * prim_scale.1, pz * scale_z);
                    let lv = norm3(lx - pt.x, ly - pt.y, lz - z);
                    let s = norm3(points_at_x * prim_scale.0 - lx, points_at_y * prim_scale.1 - ly, points_at_z * scale_z - lz);
                    let cos_a = -(lv[0] * s[0] + lv[1] * s[1] + lv[2] * s[2]);
                    let att = if cos_a <= 0.0 || limiting_cone_angle.is_some_and(|deg| cos_a < deg.to_radians().cos()) {
                        0.0
                    } else { cos_a.powf(specular_exponent) };
                    (lv, att)
                }
            };
            let factor = if atten <= 0.0 { 0.0 } else if specular {
                let h = norm3(l[0], l[1], l[2] + 1.0);
                (k * (n[0] * h[0] + n[1] * h[1] + n[2] * h[2]).max(0.0).powf(exp) * atten).clamp(0.0, 1.0)
            } else {
                (k * (n[0] * l[0] + n[1] * l[1] + n[2] * l[2]).max(0.0) * atten).clamp(0.0, 1.0)
            };
            let (r, g, b) = ((lc[0] * factor).clamp(0.0, 1.0), (lc[1] * factor).clamp(0.0, 1.0), (lc[2] * factor).clamp(0.0, 1.0));
            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = if specular { [r, g, b, r.max(g).max(b)] } else { [r, g, b, 1.0] };
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_turbulence(
    sub_bounds: [i32; 4], bfx: f32, bfy: f32, octaves: u32, seed: f32, kind: TurbulenceType, sp: Space, out: &mut FilterBuf,
) {
    let [fx0, fy0, fx1, _] = out.bounds;
    let fw = (fx1 - fx0) as usize;
    let [sx0, sy0, sx1, sy1] = sub_bounds;
    let hash = |ix: i32, iy: i32, ch: u32, s: u32| -> f32 {
        let mut h = (ix as u32).wrapping_mul(374_761_393) ^ (iy as u32).wrapping_mul(668_265_263)
            ^ ch.wrapping_mul(2_246_822_519) ^ s.wrapping_mul(3_266_489_917);
        h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
        ((h ^ (h >> 16)) & 0xFFFF) as f32 / 32767.5 - 1.0
    };
    let noise2d = |x: f32, y: f32, ch: u32, s: u32| -> f32 {
        let (ix, iy) = (x.floor() as i32, y.floor() as i32);
        let (tx, ty) = (x - ix as f32, y - iy as f32);
        let (ux, uy) = (tx * tx * (3.0 - 2.0 * tx), ty * ty * (3.0 - 2.0 * ty));
        let a = hash(ix, iy, ch, s) + (hash(ix + 1, iy, ch, s) - hash(ix, iy, ch, s)) * ux;
        let b = hash(ix, iy + 1, ch, s) + (hash(ix + 1, iy + 1, ch, s) - hash(ix, iy + 1, ch, s)) * ux;
        a + (b - a) * uy
    };
    let (seed_u, octs) = (seed.round() as i32 as u32, octaves.clamp(1, 16));
    for y in sy0..sy1 {
        for x in sx0..sx1 {
            let p = sp.local(x as f32 + 0.5, y as f32 + 0.5);
            let mut ch = [0.0f32; 4];
            for (c_idx, slot) in ch.iter_mut().enumerate() {
                let (mut sum, mut fx, mut fy, mut amp) = (0.0f32, bfx, bfy, 1.0f32);
                for o in 0..octs {
                    let v = noise2d(p.x * fx, p.y * fy, c_idx as u32, seed_u.wrapping_add(o));
                    sum += match kind { TurbulenceType::FractalNoise => v * amp, TurbulenceType::Turbulence => v.abs() * amp };
                    fx *= 2.0; fy *= 2.0; amp *= 0.5;
                }
                *slot = match kind {
                    TurbulenceType::FractalNoise => (sum * 0.5 + 0.5).clamp(0.0, 1.0),
                    TurbulenceType::Turbulence => sum.clamp(0.0, 1.0),
                };
            }
            let a = ch[3];
            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = [ch[0] * a, ch[1] * a, ch[2] * a, a];
        }
    }
}
