#![forbid(unsafe_code)]
//! Pixel kernels & buffer helpers for SVG `<filter>` primitives:
//! - Separable sliding extrema for rectangular `feMorphology` kernels.
//! - 3x3 Sobel alpha-bump normals + `feDistantLight` / `fePointLight` / `feSpotLight`.
//! - Reference Perlin `feTurbulence` (Filter Effects 1 §15.26), color-space conversion, transfer functions, compositing, blending.

use super::software_blend::blend;
use super::{Px, Space};
use super::software_fx::blur;
use makepad_svg::filter::{
    BlendMode as SvgBlendMode, ColorInterp, CompOp, EdgeMode, LightSource, TransferFunc, TurbulenceType,
};
use makepad_web_types::{BlendMode, Rect, Size, MAX_FILTER_REACH_PX};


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
        let (p00, p10) = (self.get(x0, y0), self.get(x0.saturating_add(1), y0));
        let (p01, p11) = (self.get(x0, y0.saturating_add(1)), self.get(x0.saturating_add(1), y0.saturating_add(1)));
        std::array::from_fn(|k| {
            let a = p00[k] + (p10[k] - p00[k]) * tx;
            let b = p01[k] + (p11[k] - p01[k]) * tx;
            a + (b - a) * ty
        })
    }

    pub(super) fn into_interp(mut self, target: ColorInterp) -> Self {
        if self.interp != target {
            // Solid fills and expanded morphology regions often have long
            // runs. Evaluate the transfer curve just once per colour change.
            let mut last = [0.; 4];
            let mut converted = last;
            for p in &mut self.px {
                if *p != last {
                    last = *p;
                    converted = convert_px(last, self.interp, target);
                }
                *p = converted;
            }
            self.interp = target;
        }
        self
    }

    /// Extend only real input edges. The stitched halo around interior tiles
    /// already contains the neighbouring samples. Work one line at a time
    /// so a very large sigma cannot allocate a two-dimensional border.
    pub(super) fn blur(&mut self, sigma: Size, edge: EdgeMode) {
        let (w, h) = self.size();
        if self.px.is_empty() { return; }
        if edge == EdgeMode::None {
            blur(&mut self.px, w, h, sigma);
            return;
        }
        let mut line = Vec::new();
        for (axis, len, count, step, stride, s) in [(0, w, h, 1, w, sigma.width), (1, h, w, w, 1, sigma.height)] {
            if s <= 0. { continue; }
            let start = self.bounds[axis];
            let lo = self.subregion[axis];
            let hi = self.subregion[axis + 2];
            if lo >= hi { continue; }
            let n = (3. * s + 1.).ceil().min(MAX_FILTER_REACH_PX) as i32;
            let left = if start <= lo { n } else { 0 };
            let right = if self.bounds[axis + 2] >= hi { n } else { 0 };
            let line_len = (left + right) as usize + len;
            for row in 0..count {
                line.clear();
                let base = row * stride;
                for i in -left..len as i32 + right {
                    let coord = start + i;
                    let mapped = match edge {
                        EdgeMode::Duplicate => coord.clamp(lo, hi - 1),
                        EdgeMode::Wrap => lo + (coord - lo).rem_euclid(hi - lo),
                        EdgeMode::None => coord,
                    };
                    let at = (mapped - start) as usize;
                    line.push(if at < len { self.px[base + at * step] } else { [0.; 4] });
                }
                blur(&mut line, line_len, 1, Size::new(s, 0.));
                for i in 0..len { self.px[base + i * step] = line[left as usize + i]; }
            }
        }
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

pub fn svg_blend_to_web(mode: SvgBlendMode) -> BlendMode {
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
    let (ow, _) = out.size();
    let first = (sub[1] - out.bounds[1]) as usize * ow + (sub[0] - out.bounds[0]) as usize;
    for (x, column) in tmp.chunks_exact(h).enumerate() {
        morphology_line(column, ry, dilate, &mut result[..h], &mut prefix[..h]);
        let mut at = first + x;
        for &pixel in &result[t..b] {
            out.px[at] = pixel;
            at += ow;
        }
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
            let (n, z) = alpha_bump_normal(inp, x, y, out.subregion, surface_scale);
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

/// The lattice of the reference Perlin turbulence of Filter Effects 1 §15.26: a shuffled
/// selector and four channels of unit gradients, drawn from the seeded Park–Miller generator.
struct PerlinLattice {
    selector: [usize; 2 * 256 + 2],
    gradient: [[[f64; 2]; 2 * 256 + 2]; 4],
}

impl PerlinLattice {
    fn new(seed: f32) -> Self {
        const M: i64 = 2_147_483_647;
        let random = |s: i64| {
            let r = 16_807 * (s % 127_773) - 2_836 * (s / 127_773);
            if r <= 0 { r + M } else { r }
        };
        // The seed is truncated toward zero, then brought into the generator's range.
        let mut seed = seed.trunc() as i64;
        if seed <= 0 {
            seed = -(seed % (M - 1)) + 1;
        }
        seed = seed.min(M - 1);
        let mut lat = Self { selector: [0; 2 * 256 + 2], gradient: [[[0.0; 2]; 2 * 256 + 2]; 4] };
        for k in 0..4 {
            for i in 0..256 {
                lat.selector[i] = i;
                for j in 0..2 {
                    seed = random(seed);
                    lat.gradient[k][i][j] = ((seed % 512) - 256) as f64 / 256.0;
                }
                let g = lat.gradient[k][i];
                let len = (g[0] * g[0] + g[1] * g[1]).sqrt();
                if len > 0.0 {
                    lat.gradient[k][i] = [g[0] / len, g[1] / len];
                }
            }
        }
        for i in (1..256).rev() {
            seed = random(seed);
            lat.selector.swap(i, (seed % 256) as usize);
        }
        for i in 0..258 {
            lat.selector[256 + i] = lat.selector[i];
            for k in 0..4 {
                lat.gradient[k][256 + i] = lat.gradient[k][i];
            }
        }
        lat
    }

    /// Gradient noise of channel `ch` at `v`: 0 on every lattice point.
    fn noise2(&self, ch: usize, v: [f64; 2], period: [f64; 2], origin: [f64; 2]) -> f64 {
        let axis = |k: usize| {
            let t = v[k] + 4096.0;
            let base = t.floor();
            let index = |i: f64| {
                let b = if period[k] > 0.0 {
                    let start = origin[k].floor() + 4096.0;
                    start + (i - start).rem_euclid(period[k])
                } else { i };
                (b as i64 & 255) as usize
            };
            let r0 = t - base;
            (index(base), index(base + 1.), r0, r0 - 1.0)
        };
        let (bx0, bx1, rx0, rx1) = axis(0);
        let (by0, by1, ry0, ry1) = axis(1);
        let (i, j) = (self.selector[bx0], self.selector[bx1]);
        let g = &self.gradient[ch];
        let dot = |b: usize, rx: f64, ry: f64| rx * g[b][0] + ry * g[b][1];
        let curve = |t: f64| t * t * (3.0 - 2.0 * t);
        let lerp = |t: f64, a: f64, b: f64| a + t * (b - a);
        let (sx, sy) = (curve(rx0), curve(ry0));
        let a = lerp(sx, dot(self.selector[i + by0], rx0, ry0), dot(self.selector[j + by0], rx1, ry0));
        let b = lerp(sx, dot(self.selector[i + by1], rx0, ry1), dot(self.selector[j + by1], rx1, ry1));
        lerp(sy, a, b)
    }
}

/// `feTurbulence` by the reference algorithm of Filter Effects 1 §15.26, sampled at pixel centres in the primitive's user space. Each channel is the
/// octave sum, `(sum + 1) / 2` for fractal noise, straight colour premultiplied by its alpha.
#[allow(clippy::too_many_arguments)]
pub(super) fn eval_turbulence(
    sub_bounds: [i32; 4], bfx: f32, bfy: f32, octaves: u32, seed: f32, kind: TurbulenceType, sp: Space, stitch: Option<Rect>, out: &mut FilterBuf,
) {
    let [fx0, fy0, fx1, _] = out.bounds;
    let fw = (fx1 - fx0) as usize;
    let [sx0, sy0, sx1, sy1] = sub_bounds;
    let lattice = PerlinLattice::new(seed);
    let fractal = kind == TurbulenceType::FractalNoise;
    // Snap to an integer lattice period with the smaller relative frequency change.
    let mut frequency = [f64::from(bfx), f64::from(bfy)];
    let mut period = [0.; 2];
    let mut origin = [0.; 2];
    if let Some(tile) = stitch {
        for (k, (pos, size)) in [(tile.x, tile.width), (tile.y, tile.height)].into_iter().enumerate() {
            if size <= 0. || frequency[k] <= 0. { continue; }
            let n = frequency[k] * f64::from(size);
            period[k] = if n / n.floor() < n.ceil() / n { n.floor() } else { n.ceil() };
            frequency[k] = period[k] / f64::from(size);
            origin[k] = f64::from(pos) * frequency[k];
        }
    }
    for y in sy0..sy1 {
        for x in sx0..sx1 {
            let p = sp.local(x as f32 + 0.5, y as f32 + 0.5);
            let mut ch = [0.0f32; 4];
            for (c_idx, slot) in ch.iter_mut().enumerate() {
                let (mut sum, mut ratio) = (0.0f64, 1.0f64);
                let mut v = [f64::from(p.x) * frequency[0], f64::from(p.y) * frequency[1]];
                for _ in 0..octaves {
                    let n = lattice.noise2(c_idx, v, period.map(|n| n * ratio), origin.map(|x| x * ratio));
                    sum += if fractal { n } else { n.abs() } / ratio;
                    v = [v[0] * 2.0, v[1] * 2.0];
                    ratio *= 2.0;
                }
                *slot = (if fractal { (sum + 1.0) * 0.5 } else { sum }).clamp(0.0, 1.0) as f32;
            }
            let a = ch[3];
            out.px[(y - fy0) as usize * fw + (x - fx0) as usize] = [ch[0] * a, ch[1] * a, ch[2] * a, a];
        }
    }
}
