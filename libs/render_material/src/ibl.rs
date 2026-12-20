//! Environments for image-based lighting: HDR equirectangular maps from
//! Radiance `.hdr` files or procedural presets, prefiltered for the GPU
//! into one roughness atlas plus 9 spherical-harmonic irradiance
//! coefficients.
//!
//! # Conventions
//!
//! Directions are world space, right-handed, **y up**. An equirect map's
//! row 0 is straight up (+y) and its last row straight down; `v = acos(y) /
//! π`. Longitude runs so that `u = 0.5` looks down **-z** (a default camera's
//! view direction), `u = 0.75` looks at +x, `u = 0.25` at -x and `u = 0` /
//! `u = 1` at +z:
//!
//! ```text
//! u = 0.5 + atan2(x, -z) / 2π      v = acos(y) / π
//! dir = (sin θ sin φ, cos θ, -sin θ cos φ)   φ = (u - 0.5)·2π, θ = v·π
//! ```
//!
//! Pixels are linear RGB radiance (alpha 1 unless carrying keyless luminance).
//! Everything here is a pure function of its inputs: the same map prefilters
//! to the same bits.

use makepad_draw::makepad_platform::resource_resolver::DecodeBudget;
use std::f32::consts::{PI, TAU};
use std::sync::{atomic::{AtomicBool, Ordering}, Mutex};

fn hash64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Uniform 0..1 from a seed and an index.
fn rand01(seed: u64, index: u64) -> f32 {
    ((hash64(seed ^ hash64(index)) >> 40) as f32) / ((1u64 << 24) as f32)
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn normalize_or_up(a: [f32; 3]) -> [f32; 3] {
    let l = dot3(a, a).sqrt();
    if l > 1e-20 && l.is_finite() { [a[0] / l, a[1] / l, a[2] / l] } else { [0.0, 1.0, 0.0] }
}

fn any_perpendicular(n: [f32; 3]) -> [f32; 3] {
    let helper = if n[1].abs() < 0.9 { [0.0, 1.0, 0.0] } else { [1.0, 0.0, 0.0] };
    normalize_or_up(cross3(helper, n))
}

/// Hand each row to at most one invocation, releasing its lock before work.
/// `run` joins all invocations before the borrowed output is used again.
fn spread_rows<T: Send>(data: &mut [T], width: usize, run: &dyn Fn(usize, &(dyn Fn(usize) + Sync)), row: &(dyn Fn(usize, &mut [T]) + Sync)) {
    let rows: Vec<_> = data.chunks_mut(width).map(|slice| Mutex::new(Some(slice))).collect();
    run(rows.len(), &|y| {
        let slice = rows[y].lock().unwrap().take();
        if let Some(slice) = slice {
            row(y, slice);
        }
    });
}

/// A linear HDR equirectangular environment (`height = width / 2` for maps
/// this module makes; loaded files keep their own size). Row-major, row 0 up.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvMap {
    pub width: usize,
    pub height: usize,
    pub data: Vec<[f32; 4]>,
}

/// The key's colour at unit luminance and how well that colour fits its light.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KeyTint {
    /// The colour of full minus keyless, summed over the sphere, at unit luminance.
    pub k: [f32; 3],
    /// The mean chroma error of taking the key out in colour `k`, as a share of the keyless light under it.
    pub eps: f64,
    /// 1 while eps is at most 1%, 0 from 4% (smoothstep between): the shader's weight on `k`.
    pub fit: f32,
}

impl KeyTint {
    /// `(k, fit)`, the shader's `key_tint`.
    pub fn uniform(&self) -> [f32; 4] {
        [self.k[0], self.k[1], self.k[2], self.fit]
    }
}

/// Direction (need not be unit) to equirect uv (see the module docs).
pub fn dir_to_equirect_uv(dir: [f32; 3]) -> [f32; 2] {
    let d = normalize_or_up(dir);
    let u = 0.5 + d[0].atan2(-d[2]) / TAU;
    let v = d[1].clamp(-1.0, 1.0).acos() / PI;
    [u.rem_euclid(1.0), v]
}

/// Equirect uv of the direction at `azimuth_deg`, the angle `atan2(x, -z)`
/// in degrees (0 looks down -z, 90 at +x), and `elevation_deg` above the
/// horizon (held to -90..=90): the module's mapping in angles, where it is
/// linear, `u = 0.5 + azimuth / 360` (folded into 0..1) and `v = 0.5 -
/// elevation / 180`. Unlike a direction, an angle pair keeps its azimuth at
/// the poles, so a point an editor holds at the top row stays where it is.
pub fn az_el_to_equirect_uv(azimuth_deg: f32, elevation_deg: f32) -> [f32; 2] {
    let u = 0.5 + azimuth_deg / 360.0;
    [u - u.floor(), 0.5 - elevation_deg.clamp(-90.0, 90.0) / 180.0]
}

/// The angles at equirect `uv`, `[azimuth, elevation]` in degrees, as
/// [`az_el_to_equirect_uv`] takes them: the azimuth is -180..180 for u in
/// 0..1 (any u maps, so a point dragged past the seam keeps going).
pub fn equirect_uv_to_az_el(uv: [f32; 2]) -> [f32; 2] {
    [(uv[0] - 0.5) * 360.0, (0.5 - uv[1]) * 180.0]
}

/// Equirect uv to a unit direction (the inverse of [`dir_to_equirect_uv`]).
pub fn equirect_uv_to_dir(uv: [f32; 2]) -> [f32; 3] {
    let phi = (uv[0] - 0.5) * TAU;
    let theta = uv[1] * PI;
    let (st, ct) = theta.sin_cos();
    [st * phi.sin(), ct, -st * phi.cos()]
}

/// Rec. 709 luminance weights used by the keyed atlas alpha and the shader's keyless share.
pub const LUMINANCE: [f32; 3] = [0.2126, 0.7152, 0.0722];

#[inline]
fn luminance(c: [f32; 4]) -> f32 {
    LUMINANCE[0] * c[0] + LUMINANCE[1] * c[1] + LUMINANCE[2] * c[2]
}

impl EnvMap {
    /// A constant-colour map (`width` x `width / 2`).
    pub fn constant(width: usize, color: [f32; 3]) -> Self {
        let width = width.max(2);
        let height = (width / 2).max(1);
        Self { width, height, data: vec![[color[0], color[1], color[2], 1.0]; width * height] }
    }

    /// Fill a `width` x `width / 2` map by evaluating `f(dir)` at every texel
    /// centre.
    pub fn from_fn(width: usize, mut f: impl FnMut([f32; 3]) -> [f32; 3]) -> Self {
        let width = width.max(2);
        let height = (width / 2).max(1);
        let mut data = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                let d = equirect_uv_to_dir([(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32]);
                let c = f(d);
                data.push([c[0], c[1], c[2], 1.0]);
            }
        }
        Self { width, height, data }
    }

    #[inline]
    fn texel(&self, x: i64, y: i64) -> [f32; 4] {
        let x = x.rem_euclid(self.width as i64) as usize;
        let y = y.clamp(0, self.height as i64 - 1) as usize;
        self.data[y * self.width + x]
    }

    /// Bilinear sample at uv (u wraps, v clamps).
    pub fn sample_uv(&self, uv: [f32; 2]) -> [f32; 4] {
        let fx = uv[0] * self.width as f32 - 0.5;
        let fy = uv[1] * self.height as f32 - 0.5;
        let x0 = fx.floor();
        let y0 = fy.floor();
        let (tx, ty) = (fx - x0, fy - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let a = self.texel(x0, y0);
        let b = self.texel(x0 + 1, y0);
        let c = self.texel(x0, y0 + 1);
        let d = self.texel(x0 + 1, y0 + 1);
        let mut out = [0.0; 4];
        for k in 0..4 {
            let top = a[k] + (b[k] - a[k]) * tx;
            let bot = c[k] + (d[k] - c[k]) * tx;
            out[k] = top + (bot - top) * ty;
        }
        out
    }

    /// Bilinear radiance seen along `dir`.
    pub fn sample(&self, dir: [f32; 3]) -> [f32; 4] {
        self.sample_uv(dir_to_equirect_uv(dir))
    }

    /// Solid angle of a texel in row `y`, steradians.
    fn texel_solid_angle(&self, y: usize) -> f32 {
        let theta = (y as f32 + 0.5) / self.height as f32 * PI;
        (TAU / self.width as f32) * (PI / self.height as f32) * theta.sin()
    }

    /// Solid-angle weighted mean radiance (rgb).
    pub fn mean(&self) -> [f32; 3] {
        let mut sum = [0.0f64; 3];
        let mut w = 0.0f64;
        for y in 0..self.height {
            let sa = self.texel_solid_angle(y) as f64;
            for x in 0..self.width {
                let c = self.data[y * self.width + x];
                for k in 0..3 {
                    sum[k] += c[k] as f64 * sa;
                }
                w += sa;
            }
        }
        [(sum[0] / w) as f32, (sum[1] / w) as f32, (sum[2] / w) as f32]
    }

    /// Area-averaged resample to `width` x `width / 2` (box filter when
    /// shrinking, bilinear when growing).
    pub fn resized(&self, width: usize) -> EnvMap {
        self.resized_spread(width, &|n, f| (0..n).for_each(f))
    }

    /// Writes `src`'s luminance into alpha (rgb untouched): the keyed atlas's Lk.
    /// Matching texels are read directly; other sizes are sampled at texel centres.
    pub fn set_alpha_luminance_of_spread(&mut self, src: &EnvMap, run: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) {
        let (width, height) = (self.width, self.height);
        let same_size = width == src.width && height == src.height;
        spread_rows(&mut self.data, width, run, &|y, row| {
            for (x, c) in row.iter_mut().enumerate() {
                c[3] = luminance(if same_size {
                    src.data[y * width + x]
                } else {
                    src.sample_uv([(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32])
                });
            }
        });
    }

    /// Fits the full-minus-keyless light: removing it gives exact keyless colour
    /// for a key that is one colour (`D = s(texel) * k` everywhere), luminance
    /// only otherwise, by the measured fit. Per-row f64 sums run in parallel
    /// and reduce serially in row order, so scheduling cannot change the bits.
    pub fn key_tint_spread(&self, keyless: &EnvMap, run: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) -> KeyTint {
        let (width, height) = (self.width, self.height);
        let same_size = width == keyless.width && height == keyless.height;
        let base = |x: usize, y: usize| {
            if same_size {
                keyless.data[y * width + x]
            } else {
                keyless.sample_uv([(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32])
            }
        };
        let lum = |c: [f64; 3]| LUMINANCE[0] as f64 * c[0] + LUMINANCE[1] as f64 * c[1] + LUMINANCE[2] as f64 * c[2];
        let mut rows = vec![[0.0f64; 3]; height];
        spread_rows(&mut rows, 1, run, &|y, row| {
            let w = self.texel_solid_angle(y) as f64;
            for x in 0..width {
                let full = self.data[y * width + x];
                let base = base(x, y);
                for c in 0..3 {
                    row[0][c] += w * (full[c] as f64 - base[c] as f64);
                }
            }
        });
        let mut sum = [0.0f64; 3];
        for row in rows {
            for c in 0..3 {
                sum[c] += row[c];
            }
        }
        let l = lum(sum);
        if l <= 0.0 || !l.is_finite() {
            return KeyTint { k: [0.0; 3], eps: f64::INFINITY, fit: 0.0 };
        }
        let k = sum.map(|c| c / l);
        let mut rows = vec![[0.0f64; 2]; height];
        spread_rows(&mut rows, 1, run, &|y, row| {
            let w = self.texel_solid_angle(y) as f64;
            for x in 0..width {
                let full = self.data[y * width + x];
                let base = base(x, y);
                let d = std::array::from_fn(|c| full[c] as f64 - base[c] as f64);
                let l = lum(d);
                row[0][0] += w * ((d[0] - l * k[0]).abs() + (d[1] - l * k[1]).abs() + (d[2] - l * k[2]).abs());
                if d.iter().any(|&c| c != 0.0) {
                    row[0][1] += w * lum([base[0] as f64, base[1] as f64, base[2] as f64]);
                }
            }
        });
        let (mut num, mut den) = (0.0f64, 0.0f64);
        for row in rows {
            num += row[0];
            den += row[1];
        }
        let eps = if num == 0.0 { 0.0 } else if den > 0.0 { num / den } else { f64::INFINITY };
        let t = ((eps - 0.01) / (0.04 - 0.01)).clamp(0.0, 1.0);
        KeyTint { k: k.map(|c| c as f32), eps, fit: (1.0 - t * t * (3.0 - 2.0 * t)) as f32 }
    }

    /// [`Self::resized`] with independent output rows assigned by `run`.
    /// The runner must finish all rows before returning. Per-texel sums keep
    /// their serial order, so scheduling never changes the result's bits.
    pub fn resized_spread(&self, width: usize, run: &dyn Fn(usize, &(dyn Fn(usize) + Sync))) -> EnvMap {
        let width = width.max(2);
        let height = (width / 2).max(1);
        if width == self.width && height == self.height {
            return self.clone();
        }
        let mut data = vec![[0.0; 4]; width * height];
        let sx = self.width as f32 / width as f32;
        let sy = self.height as f32 / height as f32;
        spread_rows(&mut data, width, run, &|y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                if sx <= 1.0 && sy <= 1.0 {
                    *out = self.sample_uv([(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / height as f32]);
                    continue;
                }
                let x0 = (x as f32 * sx).floor() as usize;
                let x1 = (((x + 1) as f32 * sx).ceil() as usize).clamp(x0 + 1, self.width);
                let y0 = (y as f32 * sy).floor() as usize;
                let y1 = (((y + 1) as f32 * sy).ceil() as usize).clamp(y0 + 1, self.height);
                let mut acc = [0.0f32; 4];
                let mut n = 0.0;
                // Weighted by solid angle: rows near the poles cover less.
                for yy in y0..y1 {
                    let w = self.texel_solid_angle(yy);
                    for xx in x0..x1 {
                        let c = self.data[yy * self.width + xx];
                        for k in 0..4 {
                            acc[k] += c[k] * w;
                        }
                        n += w;
                    }
                }
                *out = [acc[0] / n, acc[1] / n, acc[2] / n, acc[3] / n];
            }
        });
        EnvMap { width, height, data }
    }

    /// The direction of the brightest region (luminance, after averaging
    /// down to 64 x 32 so a single hot pixel does not win): where to put an
    /// automatic key light for an HDRI.
    pub fn brightest_direction(&self) -> [f32; 3] {
        let small = self.resized(64.min(self.width.max(2)));
        let mut best = (f32::MIN, 0usize);
        for (i, c) in small.data.iter().enumerate() {
            let l = luminance(*c);
            if l > best.0 {
                best = (l, i);
            }
        }
        let (x, y) = (best.1 % small.width, best.1 / small.width);
        equirect_uv_to_dir([(x as f32 + 0.5) / small.width as f32, (y as f32 + 0.5) / small.height as f32])
    }

    /// Flat RGBA f32 texels, row-major, for `TextureFormat::VecRGBAf32`.
    pub fn to_rgba_f32(&self) -> Vec<f32> {
        self.data.iter().flat_map(|c| c.iter().copied()).collect()
    }

    /// A procedural environment `width` x `width / 2`, radiance scaled by
    /// `intensity` (1 = the preset's own level) and turned `rotation_deg`
    /// about +y (positive turns the lights counter-clockwise seen from above).
    pub fn procedural(preset: &EnvPreset, width: usize, intensity: f32, rotation_deg: f32) -> EnvMap {
        let (s, c) = (rotation_deg * PI / 180.0).sin_cos();
        EnvMap::from_fn(width, |d| {
            // Evaluate the preset at the direction turned back by the rotation.
            let local = [c * d[0] - s * d[2], d[1], s * d[0] + c * d[2]];
            let v = preset.radiance(local);
            [v[0] * intensity, v[1] * intensity, v[2] * intensity]
        })
    }
}

// ---------------------------------------------------------------------------
// Presets.
// ---------------------------------------------------------------------------

/// Built-in procedural environments (`environment: Environment{preset: @studio}`).
#[derive(Clone, Debug, PartialEq)]
pub enum EnvPreset {
    /// Dark grey cyclorama, a large key softbox front-left, a fill right, a
    /// top box and a tall rim strip behind: the classic product-shot look.
    Studio,
    /// One big soft key and a dim fill on neutral grey.
    Softbox,
    /// Deep blue zenith, orange horizon, an HDR sun disc 5° up with a halo.
    Sunset,
    /// Bright even grey sky, darker ground.
    Overcast,
    /// Dark blue night with a moon, stars and a faint horizon glow.
    Night,
    /// Near-black with magenta and cyan light strips.
    Neon,
    /// A three-stop vertical gradient (linear colours).
    Gradient { top: [f32; 3], horizon: [f32; 3], bottom: [f32; 3] },
}

impl EnvPreset {
    /// Preset names as authored (`@studio`, ...), for messages.
    pub const NAMES: &'static [&'static str] = &["studio", "softbox", "sunset", "overcast", "night", "neon", "gradient"];

    /// A preset by name (`gradient` gets a neutral default ramp).
    pub fn by_name(name: &str) -> Option<EnvPreset> {
        Some(match name {
            "studio" => EnvPreset::Studio,
            "softbox" => EnvPreset::Softbox,
            "sunset" => EnvPreset::Sunset,
            "overcast" => EnvPreset::Overcast,
            "night" => EnvPreset::Night,
            "neon" => EnvPreset::Neon,
            "gradient" => EnvPreset::Gradient { top: [0.6, 0.7, 0.9], horizon: [0.9, 0.9, 0.9], bottom: [0.2, 0.2, 0.2] },
            _ => return None,
        })
    }

    /// Radiance along unit direction `d` (unrotated, intensity 1).
    pub fn radiance(&self, d: [f32; 3]) -> [f32; 3] {
        match self {
            EnvPreset::Studio => {
                // Cyclorama: floor darker, walls brighter near the horizon.
                let y = d[1];
                let wall = 0.10 + 0.06 * (1.0 - y.abs()).powf(3.0);
                let base = if y < 0.0 { 0.05 + 0.04 * (1.0 + y) } else { wall };
                let mut c = [base, base, base * 1.02];
                // Key: front-left, above.
                add(&mut c, softbox(d, dir_deg(-40.0, 30.0), 0.45, 0.35, [9.0, 8.8, 8.4]));
                // Fill: right, lower, dimmer.
                add(&mut c, softbox(d, dir_deg(55.0, 12.0), 0.35, 0.3, [2.4, 2.5, 2.7]));
                // Top box.
                add(&mut c, softbox(d, dir_deg(0.0, 80.0), 0.5, 0.5, [4.5, 4.5, 4.5]));
                // Tall rim strip behind.
                add(&mut c, softbox(d, dir_deg(160.0, 15.0), 0.08, 0.7, [6.0, 6.0, 6.2]));
                c
            }
            EnvPreset::Softbox => {
                let g = 0.18 + 0.05 * d[1];
                let mut c = [g, g, g];
                add(&mut c, softbox(d, dir_deg(-30.0, 35.0), 0.7, 0.55, [7.0, 7.0, 7.0]));
                add(&mut c, softbox(d, dir_deg(70.0, 5.0), 0.5, 0.5, [0.9, 0.9, 0.95]));
                c
            }
            EnvPreset::Sunset => {
                let y = d[1];
                let c = if y >= 0.0 {
                    let t = y.powf(0.45);
                    lerp3([1.4, 0.62, 0.26], [0.08, 0.13, 0.34], t)
                } else {
                    lerp3([0.35, 0.18, 0.1], [0.04, 0.03, 0.03], (-y).powf(0.5))
                };
                let sun = dir_deg(0.0, 5.0);
                let cosang = dot3(d, sun).clamp(-1.0, 1.0);
                let ang = cosang.acos();
                let mut c = c;
                // Disc (radius ~0.6°) and a soft halo.
                let disc = smoothstep(0.0125, 0.0095, ang);
                add(&mut c, [300.0 * disc, 190.0 * disc, 90.0 * disc]);
                let halo = (-ang * 9.0).exp();
                add(&mut c, [2.5 * halo, 1.2 * halo, 0.4 * halo]);
                c
            }
            EnvPreset::Overcast => {
                let y = d[1];
                if y >= 0.0 {
                    let t = y;
                    let v = 0.85 + 0.25 * t;
                    [v, v, v * 1.03]
                } else {
                    let v = 0.25 + 0.1 * (1.0 + y);
                    [v, v * 0.97, v * 0.93]
                }
            }
            EnvPreset::Night => {
                let y = d[1];
                let mut c = if y >= 0.0 { lerp3([0.035, 0.04, 0.08], [0.008, 0.01, 0.03], y.powf(0.5)) } else { [0.006, 0.006, 0.008] };
                // Horizon city glow.
                let glow = (-(y.abs()) * 18.0).exp();
                add(&mut c, [0.12 * glow, 0.07 * glow, 0.05 * glow]);
                // Moon.
                let moon = dir_deg(-60.0, 40.0);
                let ang = dot3(d, moon).clamp(-1.0, 1.0).acos();
                let disc = smoothstep(0.03, 0.022, ang);
                add(&mut c, [14.0 * disc, 14.0 * disc, 16.0 * disc]);
                add(&mut c, [0.15 * (-ang * 12.0).exp(), 0.15 * (-ang * 12.0).exp(), 0.2 * (-ang * 12.0).exp()]);
                // Stars: a hashed lattice on the upper hemisphere.
                if y > 0.05 {
                    let uv = dir_to_equirect_uv(d);
                    let (gx, gy) = ((uv[0] * 160.0).floor(), (uv[1] * 80.0).floor());
                    let k = hash64((gx as i64 as u64) ^ ((gy as i64 as u64) << 20));
                    if k % 23 == 0 {
                        let cx = (gx + 0.5) / 160.0;
                        let cy = (gy + 0.5) / 80.0;
                        let dd = ((uv[0] - cx) * 160.0).powi(2) + ((uv[1] - cy) * 80.0).powi(2);
                        let s = (-dd * 30.0).exp() * (0.5 + rand01(k, 1) * 2.0);
                        add(&mut c, [s, s, s * 1.1]);
                    }
                }
                c
            }
            EnvPreset::Neon => {
                let mut c = [0.015, 0.012, 0.025];
                add(&mut c, softbox(d, dir_deg(-70.0, 10.0), 0.05, 0.9, [4.0, 0.3, 2.6]));
                add(&mut c, softbox(d, dir_deg(70.0, 10.0), 0.05, 0.9, [0.3, 3.0, 4.0]));
                add(&mut c, softbox(d, dir_deg(180.0, 30.0), 0.9, 0.04, [3.0, 0.4, 2.2]));
                add(&mut c, softbox(d, dir_deg(0.0, 60.0), 0.6, 0.05, [0.4, 2.6, 3.4]));
                c
            }
            EnvPreset::Gradient { top, horizon, bottom } => {
                let y = d[1];
                if y >= 0.0 {
                    lerp3(*horizon, *top, y)
                } else {
                    lerp3(*horizon, *bottom, -y)
                }
            }
        }
    }
}

#[inline]
fn add(c: &mut [f32; 3], v: [f32; 3]) {
    c[0] += v[0];
    c[1] += v[1];
    c[2] += v[2];
}

#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Direction at `yaw` degrees (0 = -z, positive toward +x) and `pitch`
/// degrees above the horizon.
fn dir_deg(yaw: f32, pitch: f32) -> [f32; 3] {
    let (sy, cy) = (yaw * PI / 180.0).sin_cos();
    let (sp, cp) = (pitch * PI / 180.0).sin_cos();
    [cp * sy, sp, -cp * cy]
}

/// A soft-edged rectangular light facing the origin from `center`, half
/// sizes in tangent units (gnomonic projection), radiance `color`.
fn softbox(d: [f32; 3], center: [f32; 3], half_w: f32, half_h: f32, color: [f32; 3]) -> [f32; 3] {
    let c = dot3(d, center);
    if c <= 0.0 {
        return [0.0; 3];
    }
    let mut right = cross3([0.0, 1.0, 0.0], center);
    if dot3(right, right) < 1e-8 {
        right = any_perpendicular(center);
    }
    let right = normalize_or_up(right);
    let up = cross3(center, right);
    let x = dot3(d, right) / c;
    let y = dot3(d, up) / c;
    let edge = 0.06;
    let mx = smoothstep(half_w + edge, half_w - edge, x.abs());
    let my = smoothstep(half_h + edge, half_h - edge, y.abs());
    let m = mx * my;
    [color[0] * m, color[1] * m, color[2] * m]
}

// ---------------------------------------------------------------------------
// Radiance .hdr (RGBE).
// ---------------------------------------------------------------------------

/// Load a Radiance RGBE `.hdr` file: new-style RLE and flat scanlines,
/// `FORMAT=32-bit_rle_rgbe`, `EXPOSURE=` (divided back out), and the
/// resolution orientations `-Y h +X w` (standard), `+Y`, `-X`.
/// Decode a Radiance `.hdr`. The size its header claims is multiplied out
/// with checked arithmetic, checked against the pixel data the file can hold
/// and charged to `budget` before any pixel buffer is allocated.
pub fn load_hdr(bytes: &[u8], budget: &mut DecodeBudget) -> Result<EnvMap, String> {
    let mut pos = 0usize;
    let next_line = |pos: &mut usize| -> Option<String> {
        if *pos >= bytes.len() {
            return None;
        }
        let start = *pos;
        while *pos < bytes.len() && bytes[*pos] != b'\n' {
            *pos += 1;
        }
        let line = String::from_utf8_lossy(&bytes[start..*pos]).trim_end_matches('\r').to_string();
        *pos += 1;
        Some(line)
    };
    let first = next_line(&mut pos).ok_or("empty .hdr file")?;
    if !first.starts_with("#?") {
        return Err(format!("not a Radiance .hdr file (first line `{}`; expected `#?RADIANCE`)", first.chars().take(40).collect::<String>()));
    }
    let mut exposure = 1.0f32;
    loop {
        let line = next_line(&mut pos).ok_or(".hdr header has no blank line before the resolution")?;
        if line.is_empty() {
            break;
        }
        if let Some(f) = line.strip_prefix("FORMAT=") {
            if f.trim() != "32-bit_rle_rgbe" {
                return Err(format!(".hdr format `{}` is not supported (only 32-bit_rle_rgbe; XYZE is not)", f.trim()));
            }
        } else if let Some(e) = line.strip_prefix("EXPOSURE=") {
            if let Ok(v) = e.trim().parse::<f32>() {
                if v > 0.0 && v.is_finite() {
                    exposure *= v;
                }
            }
        }
    }
    let res = next_line(&mut pos).ok_or(".hdr has no resolution line")?;
    let parts: Vec<&str> = res.split_whitespace().collect();
    if parts.len() != 4 {
        return Err(format!(".hdr resolution line `{res}` is not like `-Y 512 +X 1024`"));
    }
    let (flip_y, flip_x) = match (parts[0], parts[2]) {
        ("-Y", "+X") => (false, false),
        ("+Y", "+X") => (true, false),
        ("-Y", "-X") => (false, true),
        ("+Y", "-X") => (true, true),
        _ => return Err(format!(".hdr orientation `{res}` is not supported (only Y-major: -Y/+Y h ±X w)")),
    };
    let height: usize = parts[1].parse().map_err(|_| format!(".hdr height `{}` is not a number", parts[1]))?;
    let width: usize = parts[3].parse().map_err(|_| format!(".hdr width `{}` is not a number", parts[3]))?;
    let pixels = width.checked_mul(height).filter(|&n| width != 0 && height != 0 && n <= 64 * 1024 * 1024);
    let Some(pixels) = pixels else {
        return Err(format!(".hdr size {width}x{height} is out of range"));
    };
    // Every scanline takes at least 4 bytes (an RLE header, or one flat
    // pixel) plus 2 per 128-pixel run of each channel: a tiny file claiming
    // a huge image is refused here, not after allocating for it.
    let min_scanline = if (8..=0x7fff).contains(&width) { 4 + 8 * width.div_ceil(128) } else { 4 * width };
    if height.checked_mul(min_scanline).is_none_or(|need| need > bytes.len() - pos.min(bytes.len())) {
        return Err(format!(".hdr claims {width}x{height} pixels but the file is too short to hold them"));
    }
    // RGBE staging (4 B) + a scanline (4 B/px) + the float image (16 B/px).
    let staging = DecodeBudget::image_bytes(pixels as u64, 1, 4).map_err(|e| e.to_string())?;
    let scanline = DecodeBudget::image_bytes(width as u64, 1, 4).map_err(|e| e.to_string())?;
    let image = DecodeBudget::image_bytes(pixels as u64, 1, 16).map_err(|e| e.to_string())?;
    budget.charge(staging + scanline, "the .hdr staging buffers").map_err(|e| e.to_string())?;
    budget.charge(image, "the decoded .hdr").map_err(|e| {
        budget.release(staging + scanline);
        e.to_string()
    })?;
    let result = decode_hdr_pixels(bytes, pos, width, height, flip_x, flip_y, exposure);
    budget.release(staging + scanline);
    if result.is_err() {
        budget.release(image);
    }
    result
}

fn decode_hdr_pixels(bytes: &[u8], mut pos: usize, width: usize, height: usize, flip_x: bool, flip_y: bool, exposure: f32) -> Result<EnvMap, String> {
    let mut rgbe = vec![[0u8; 4]; width * height];
    let mut scan = vec![[0u8; 4]; width];
    for y in 0..height {
        read_scanline(bytes, &mut pos, &mut scan).map_err(|e| format!(".hdr scanline {y}: {e}"))?;
        rgbe[y * width..(y + 1) * width].copy_from_slice(&scan);
    }
    let inv = 1.0 / exposure;
    let mut data = vec![[0.0f32; 4]; width * height];
    for y in 0..height {
        let sy = if flip_y { height - 1 - y } else { y };
        for x in 0..width {
            let sx = if flip_x { width - 1 - x } else { x };
            let c = rgbe_to_float(rgbe[sy * width + sx]);
            data[y * width + x] = [c[0] * inv, c[1] * inv, c[2] * inv, 1.0];
        }
    }
    Ok(EnvMap { width, height, data })
}

fn read_scanline(bytes: &[u8], pos: &mut usize, out: &mut [[u8; 4]]) -> Result<(), String> {
    let width = out.len();
    let take = |pos: &mut usize| -> Result<u8, String> {
        let b = *bytes.get(*pos).ok_or("file ends inside the pixel data")?;
        *pos += 1;
        Ok(b)
    };
    let new_rle = (8..=0x7fff).contains(&width)
        && bytes.get(*pos) == Some(&2)
        && bytes.get(*pos + 1) == Some(&2)
        && bytes.get(*pos + 2).is_some_and(|b| b & 0x80 == 0);
    if !new_rle {
        for px in out.iter_mut() {
            *px = [take(pos)?, take(pos)?, take(pos)?, take(pos)?];
        }
        return Ok(());
    }
    *pos += 2;
    let w = ((take(pos)? as usize) << 8) | take(pos)? as usize;
    if w != width {
        return Err(format!("RLE scanline width {w} != image width {width}"));
    }
    for ch in 0..4 {
        let mut x = 0;
        while x < width {
            let count = take(pos)? as usize;
            if count > 128 {
                let n = count - 128;
                if x + n > width {
                    return Err("RLE run overflows the scanline".into());
                }
                let v = take(pos)?;
                for px in &mut out[x..x + n] {
                    px[ch] = v;
                }
                x += n;
            } else {
                if count == 0 || x + count > width {
                    return Err("bad RLE literal count".into());
                }
                for px in &mut out[x..x + count] {
                    px[ch] = take(pos)?;
                }
                x += count;
            }
        }
    }
    Ok(())
}

/// RGBE bytes to linear radiance.
pub fn rgbe_to_float(p: [u8; 4]) -> [f32; 3] {
    if p[3] == 0 {
        return [0.0; 3];
    }
    let f = 2f32.powi(p[3] as i32 - 136);
    [p[0] as f32 * f, p[1] as f32 * f, p[2] as f32 * f]
}

/// Linear radiance to RGBE bytes (for tests and writers).
pub fn float_to_rgbe(c: [f32; 3]) -> [u8; 4] {
    let m = c[0].max(c[1]).max(c[2]);
    if m < 1e-32 {
        return [0; 4];
    }
    let e = m.log2().floor() as i32 + 1;
    let scale = 256.0 / 2f32.powi(e);
    [
        (c[0] * scale).clamp(0.0, 255.0) as u8,
        (c[1] * scale).clamp(0.0, 255.0) as u8,
        (c[2] * scale).clamp(0.0, 255.0) as u8,
        (e + 128).clamp(0, 255) as u8,
    ]
}

// ---------------------------------------------------------------------------
// Prefiltering.
// ---------------------------------------------------------------------------

/// The roughness atlas the GPU samples for specular IBL: `levels` equirect
/// maps of `width` x `width / 2` stacked vertically, level k at roughness
/// `k / (levels - 1)` (level 0 = the sharp environment). To sample
/// roughness r along `dir`: `uv = dir_to_equirect_uv(dir)`,
/// `lf = r * (levels - 1)`, sample levels `floor(lf)` and `ceil(lf)` at
/// `v_atlas = (k + clamp(v, 0.5/h, 1 - 0.5/h)) / levels` (the clamp keeps the
/// bilinear filter from bleeding across levels) and blend by `fract(lf)`.
/// Levels `0..key_levels` read the full source. When `key_levels > 0`, alpha
/// is keyless luminance: the first source's alpha prefiltered alongside RGB
/// in keyed levels, and the texel's own RGB luminance in the remaining levels.
/// With `key_levels == 0`, alpha carries no information.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvAtlas {
    pub width: usize,
    /// `levels * level_height`.
    pub height: usize,
    pub levels: usize,
    pub key_levels: usize,
    pub level_height: usize,
    pub data: Vec<[f32; 4]>,
}

impl EnvAtlas {
    /// One level as an [`EnvMap`] (copied).
    pub fn level(&self, k: usize) -> EnvMap {
        let k = k.min(self.levels - 1);
        let n = self.width * self.level_height;
        EnvMap { width: self.width, height: self.level_height, data: self.data[k * n..(k + 1) * n].to_vec() }
    }

    /// Flat RGBA f32 texels, row-major, for `TextureFormat::VecRGBAf32`.
    pub fn to_rgba_f32(&self) -> Vec<f32> {
        self.data.iter().flat_map(|c| c.iter().copied()).collect()
    }
}

/// A box-filtered mip chain of an equirect map, sampled trilinearly.
struct Pyramid {
    levels: Vec<EnvMap>,
}

impl Pyramid {
    fn new(env: &EnvMap, max_width: usize) -> Self {
        let mut w = env.width.min(max_width).max(4);
        // Round down to a power of two so halving stays exact.
        w = 1usize << (usize::BITS - 1 - w.leading_zeros());
        let mut levels = vec![env.resized(w)];
        while levels.last().unwrap().width > 4 {
            let next = levels.last().unwrap().resized(levels.last().unwrap().width / 2);
            levels.push(next);
        }
        Self { levels }
    }

    fn sample(&self, uv: [f32; 2], lod: f32) -> [f32; 4] {
        let max = (self.levels.len() - 1) as f32;
        let lod = lod.clamp(0.0, max);
        let l0 = lod.floor() as usize;
        let l1 = (l0 + 1).min(self.levels.len() - 1);
        let f = lod - l0 as f32;
        let a = self.levels[l0].sample_uv(uv);
        if f <= 0.0 || l0 == l1 {
            return a;
        }
        let b = self.levels[l1].sample_uv(uv);
        [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f, a[3] + (b[3] - a[3]) * f]
    }
}

/// Deterministic 2D low-discrepancy point i of n.
fn hammersley(i: u32, n: u32) -> [f32; 2] {
    let bits = i.reverse_bits();
    [(i as f32 + 0.5) / n as f32, bits as f32 * (1.0 / 4_294_967_296.0)]
}

/// Tangent-space GGX samples for roughness `r` (N = V = +z): direction,
/// NdotL weight and pyramid lod (filtered importance sampling).
fn ggx_samples(r: f32, count: u32, texel_solid_angle: f32) -> Vec<([f32; 3], f32, f32)> {
    let a = (r * r).max(1e-4);
    let a2 = a * a;
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let [u1, u2] = hammersley(i, count);
        let phi = TAU * u1;
        let cos_t = ((1.0 - u2) / (1.0 + (a2 - 1.0) * u2)).max(0.0).sqrt();
        let sin_t = (1.0 - cos_t * cos_t).max(0.0).sqrt();
        let h = [sin_t * phi.cos(), sin_t * phi.sin(), cos_t];
        // L = reflect(-V, H) with V = +z.
        let l = [2.0 * cos_t * h[0], 2.0 * cos_t * h[1], 2.0 * cos_t * h[2] - 1.0];
        let ndl = l[2];
        if ndl <= 0.0 {
            continue;
        }
        let d = {
            let x = cos_t * cos_t * (a2 - 1.0) + 1.0;
            a2 / (PI * x * x)
        };
        // pdf(L) = D * NdotH / (4 VdotH) = D / 4 with N = V.
        let pdf = (d / 4.0).max(1e-8);
        let sa_sample = 1.0 / (count as f32 * pdf);
        let lod = (0.5 * (sa_sample / texel_solid_angle).log2() + 1.0).max(0.0);
        out.push((l, ndl, lod));
    }
    out
}

/// The N.L-weighted mean of `pyr` over a GGX lobe from [`ggx_samples`] about
/// `frame` = (normal, tangent, bitangent), each sample read at its lod but
/// never finer than `base_lod`.
fn lobe_mean(pyr: &Pyramid, lobe: &[([f32; 3], f32, f32)], frame: [[f32; 3]; 3], base_lod: f32) -> [f32; 4] {
    let [n, t, b] = frame;
    let mut acc = [0.0f32; 4];
    let mut wsum = 0.0f32;
    for (l, w, lod) in lobe {
        let d = [
            t[0] * l[0] + b[0] * l[1] + n[0] * l[2],
            t[1] * l[0] + b[1] * l[1] + n[1] * l[2],
            t[2] * l[0] + b[2] * l[1] + n[2] * l[2],
        ];
        let c = pyr.sample(dir_to_equirect_uv(d), lod.max(base_lod));
        for (a, c) in acc.iter_mut().zip(c) {
            *a += c * w;
        }
        wsum += w;
    }
    let inv = 1.0 / wsum.max(1e-8);
    acc.map(|a| a * inv)
}

/// Prefilter `env` into an [`EnvAtlas`] of `levels` roughness levels, each
/// `base_width` x `base_width / 2` (base_width >= 8, levels 1..=10). GGX
/// lobes (split-sum, N = V = R) importance-sampled with a fixed Hammersley
/// set over a box-filtered pyramid of the source (at most 512 wide), so the
/// result is noise-free enough at 64 samples and deterministic.
pub fn prefilter(env: &EnvMap, base_width: usize, levels: usize) -> EnvAtlas {
    prefilter_until(env, base_width, levels, &|| false).expect("a prefilter nobody stops runs to its end")
}

/// [`prefilter`] that asks `stop` before each level and gives up (`None`)
/// once it says so: a background preparation whose environment was replaced
/// stops within a level instead of finishing an atlas nobody will use. The
/// same atlas as [`prefilter`] while `stop` says no.
pub fn prefilter_until(env: &EnvMap, base_width: usize, levels: usize, stop: &(dyn Fn() -> bool + Sync)) -> Option<EnvAtlas> {
    prefilter_spread(env, base_width, levels, stop, &|n, f| (0..n).for_each(f))
}

/// [`prefilter`] with each level's rows assigned by `run`, which must run
/// every row and join before returning. Rows write disjoint output slices;
/// the per-texel arithmetic and sample order are identical to the serial
/// prefilter. `stop` is shared by workers and asked before each level and
/// row. Once any call says yes, no further rows start and no atlas is returned.
pub fn prefilter_spread(
    env: &EnvMap,
    base_width: usize,
    levels: usize,
    stop: &(dyn Fn() -> bool + Sync),
    run: &dyn Fn(usize, &(dyn Fn(usize) + Sync)),
) -> Option<EnvAtlas> {
    let pyr = Pyramid::new(env, 512);
    prefilter_pyramids_spread(&pyr, &pyr, 0, base_width, levels, stop, run)
}

/// [`prefilter_spread`] with two sources: levels below `split` read `first`,
/// the rest read `second`. Each level is built once, through the same row
/// path as the single-source prefilter, with bit-identical RGB to that source's
/// level. `first`'s alpha must hold keyless luminance, written with
/// [`EnvMap::set_alpha_luminance_of_spread`]; keyed levels then carry Lk in alpha.
/// The extra cost is one source pyramid (at most 512 wide) and an alpha accumulator.
pub fn prefilter_split_spread(
    first: &EnvMap,
    second: &EnvMap,
    split: usize,
    base_width: usize,
    levels: usize,
    stop: &(dyn Fn() -> bool + Sync),
    run: &dyn Fn(usize, &(dyn Fn(usize) + Sync)),
) -> Option<EnvAtlas> {
    let first = Pyramid::new(first, 512);
    let second = Pyramid::new(second, 512);
    prefilter_pyramids_spread(&first, &second, split, base_width, levels, stop, run)
}

fn prefilter_pyramids_spread(
    first: &Pyramid,
    second: &Pyramid,
    split: usize,
    base_width: usize,
    levels: usize,
    stop: &(dyn Fn() -> bool + Sync),
    run: &dyn Fn(usize, &(dyn Fn(usize) + Sync)),
) -> Option<EnvAtlas> {
    let width = base_width.max(8);
    let level_height = width / 2;
    let levels = levels.clamp(1, 10);
    let mut data = vec![[0.0; 4]; width * level_height * levels];
    // Per-texel directions and tangent frames, shared by every level.
    let mut frames = Vec::with_capacity(width * level_height);
    for y in 0..level_height {
        for x in 0..width {
            let uv = [(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / level_height as f32];
            let n = equirect_uv_to_dir(uv);
            let t = any_perpendicular(n);
            let b = cross3(n, t);
            frames.push((uv, n, t, b));
        }
    }
    let cancelled = AtomicBool::new(false);
    for k in 0..levels {
        if stop() {
            return None;
        }
        let pyr = if k < split { first } else { second };
        let w0 = pyr.levels[0].width as f32;
        let texel_sa = 4.0 * PI / (w0 * w0 * 0.5);
        let base_lod = (w0 / width as f32).log2().max(0.0);
        let r = if levels == 1 { 0.0 } else { k as f32 / (levels - 1) as f32 };
        let samples = if k == 0 || r <= 0.0 { Vec::new() } else { ggx_samples(r, 64, texel_sa) };
        let level = &mut data[k * width * level_height..(k + 1) * width * level_height];
        spread_rows(level, width, run, &|y, row| {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            if stop() {
                cancelled.store(true, Ordering::Relaxed);
                return;
            }
            for (out, (uv, n, t, b)) in row.iter_mut().zip(&frames[y * width..(y + 1) * width]) {
                if k == 0 || r <= 0.0 {
                    *out = pyr.sample(*uv, base_lod);
                    continue;
                }
                let m = lobe_mean(pyr, &samples, [*n, *t, *b], base_lod);
                *out = [m[0], m[1], m[2], 1.0];
                if split > 0 {
                    out[3] = if k < split { m[3] } else { luminance(*out) };
                }
            }
        });
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
    }
    Some(EnvAtlas { width, height: level_height * levels, levels, key_levels: split.min(levels), level_height, data })
}

// ---------------------------------------------------------------------------
// Spherical-harmonic irradiance.
// ---------------------------------------------------------------------------

/// Real SH basis (bands 0..2) at unit `d`, in the order
/// `Y00, Y1-1(y), Y10(z), Y11(x), Y2-2(xy), Y2-1(yz), Y20, Y21(xz), Y22`.
pub fn sh9_basis(d: [f32; 3]) -> [f32; 9] {
    let (x, y, z) = (d[0], d[1], d[2]);
    [
        0.282_095,
        0.488_603 * y,
        0.488_603 * z,
        0.488_603 * x,
        1.092_548 * x * y,
        1.092_548 * y * z,
        0.315_392 * (3.0 * z * z - 1.0),
        1.092_548 * x * z,
        0.546_274 * (x * x - y * y),
    ]
}

/// Irradiance SH of `env`: the radiance projected on [`sh9_basis`] and
/// already convolved with the clamped cosine (band factors π, 2π/3, π/4),
/// so irradiance along a unit normal n is `E(n) = Σ c_i · Y_i(n)` (see
/// [`sh9_irradiance`]) and Lambert diffuse is `albedo · E(n) / π`.
/// A constant radiance L gives `E = π L` everywhere.
pub fn sh9(env: &EnvMap) -> [[f32; 3]; 9] {
    let src = if env.width > 256 { env.resized(256) } else { env.clone() };
    let mut c = [[0.0f64; 3]; 9];
    for y in 0..src.height {
        let sa = src.texel_solid_angle(y) as f64;
        for x in 0..src.width {
            let d = equirect_uv_to_dir([(x as f32 + 0.5) / src.width as f32, (y as f32 + 0.5) / src.height as f32]);
            let basis = sh9_basis(d);
            let px = src.data[y * src.width + x];
            for (i, b) in basis.iter().enumerate() {
                for k in 0..3 {
                    c[i][k] += px[k] as f64 * *b as f64 * sa;
                }
            }
        }
    }
    let band = [PI, TAU / 3.0, TAU / 3.0, TAU / 3.0, PI / 4.0, PI / 4.0, PI / 4.0, PI / 4.0, PI / 4.0];
    let mut out = [[0.0f32; 3]; 9];
    for i in 0..9 {
        for k in 0..3 {
            out[i][k] = (c[i][k] * band[i] as f64) as f32;
        }
    }
    out
}

/// Irradiance along unit normal `n` from [`sh9`] coefficients.
pub fn sh9_irradiance(c: &[[f32; 3]; 9], n: [f32; 3]) -> [f32; 3] {
    let b = sh9_basis(n);
    let mut e = [0.0f32; 3];
    for i in 0..9 {
        for k in 0..3 {
            e[k] += c[i][k] * b[i];
        }
    }
    e
}

/// The render lane's IBL texture (see `builtin.rs`): one meta row holding
/// the nine SH9 irradiance coefficients (texels 0..8) and `(levels,
/// level_height, intensity, rotation)` in texel 9, then the prefiltered
/// atlas rows. [`pack_local_probes`] adds the local probes: their count and
/// slot rows in texel 10, their records from texel 16, their slots below
/// the atlas. RGBA f32, row-major, for `TextureFormat::VecRGBAf32`.
#[derive(Clone, Debug, PartialEq)]
pub struct IblTexture {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

/// Build the lane texture for an environment. `intensity` scales both the
/// specular and the diffuse term; `rotation_deg` turns the environment
/// about +Y.
pub fn ibl_texture(env: &EnvMap, intensity: f32, rotation_deg: f32) -> IblTexture {
    let atlas = prefilter(env, 256, 6);
    pack_ibl(&atlas, &sh9(env), intensity, rotation_deg)
}

/// An environment's prefiltered atlas and irradiance, kept for the process
/// by `key` (a name for this one map's content): every scene lighting with
/// the same map shares one CPU prefilter, which takes a large part of a
/// second (more on a browser's UI thread). A host can run it ahead of the
/// first draw, behind its loader, on a worker: the store is taken with
/// `try_lock` and a spin (held for a map lookup), never a wait, which a
/// browser's main thread may not do.
pub fn prefiltered(key: u64, env: &EnvMap) -> std::sync::Arc<(EnvAtlas, [[f32; 3]; 9])> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
    type Kept = Option<HashMap<u64, Arc<(EnvAtlas, [[f32; 3]; 9])>>>;
    static KEPT: Mutex<Kept> = Mutex::new(None);
    fn kept() -> MutexGuard<'static, Kept> {
        loop {
            match KEPT.try_lock() {
                Ok(guard) => return guard,
                Err(TryLockError::Poisoned(error)) => return error.into_inner(),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        }
    }
    if let Some(kept) = kept().as_ref().and_then(|kept| kept.get(&key)) {
        return kept.clone();
    }
    let made = Arc::new((prefilter(env, 256, 6), sh9(env)));
    kept().get_or_insert_with(HashMap::new).insert(key, made.clone());
    made
}

/// [`ibl_texture`] for a map named by `key`, its prefilter shared through
/// [`prefiltered`].
pub fn ibl_texture_kept(key: u64, env: &EnvMap, intensity: f32, rotation_deg: f32) -> IblTexture {
    let kept = prefiltered(key, env);
    pack_ibl(&kept.0, &kept.1, intensity, rotation_deg)
}

pub fn pack_ibl(atlas: &EnvAtlas, sh: &[[f32; 3]; 9], intensity: f32, rotation_deg: f32) -> IblTexture {
    let width = atlas.width.max(10);
    let height = atlas.height + 1;
    let mut data = vec![0.0f32; width * height * 4];
    for (i, c) in sh.iter().enumerate() {
        data[i * 4..i * 4 + 4].copy_from_slice(&[c[0], c[1], c[2], 1.0]);
    }
    let intensity = if intensity.is_finite() { intensity.max(0.0) } else { 0.0 };
    let rotation = if rotation_deg.is_finite() { rotation_deg.to_radians() } else { 0.0 };
    data[36..40].copy_from_slice(&[atlas.levels as f32, atlas.level_height as f32, intensity, rotation]);
    for y in 0..atlas.height {
        for x in 0..atlas.width {
            let c = atlas.data[y * atlas.width + x];
            let o = ((y + 1) * width + x) * 4;
            data[o..o + 4].copy_from_slice(&[c[0], c[1], c[2], if atlas.key_levels > 0 { c[3] } else { 1.0 }]);
        }
    }
    IblTexture { width, height, data }
}

impl IblTexture {
    /// Texel (x, y) held to the texture, as a clamped GPU fetch reads it.
    fn texel(&self, x: usize, y: usize) -> [f32; 4] {
        let o = (y.min(self.height - 1) * self.width + x.min(self.width - 1)) * 4;
        [self.data[o], self.data[o + 1], self.data[o + 2], self.data[o + 3]]
    }
}

// ---------------------------------------------------------------------------
// Local reflection probes.
// ---------------------------------------------------------------------------

/// A local probe's slot in the lane texture, in texels: its four levels side by side.
pub const LOCAL_PROBE_SLOT_W: usize = 128;
pub const LOCAL_PROBE_SLOT_H: usize = 68;
/// Octahedral levels per probe, level k at GGX roughness `k / (LOCAL_PROBE_LEVELS - 1)`.
pub const LOCAL_PROBE_LEVELS: usize = 4;
/// Each level's interior edge (n x n texels).
pub const LOCAL_PROBE_LEVEL_SIZES: [usize; LOCAL_PROBE_LEVELS] = [64, 32, 16, 8];
/// Each level's bordered tile, top-left in the slot: a one-texel wrap border
/// ([`fill_oct_border`]) around the interior, which starts at origin + 1.
pub const LOCAL_PROBE_LEVEL_ORIGINS: [[usize; 2]; LOCAL_PROBE_LEVELS] = [[0, 0], [66, 0], [66, 34], [84, 34]];
/// Local probes one texture holds.
pub const MAX_LOCAL_PROBES: usize = 24;
/// Meta-row texel of `(count, y0, LOCAL_PROBE_SLOT_W, LOCAL_PROBE_SLOT_H)`: all zero without local probes.
pub const LOCAL_PROBE_META_TEXEL: usize = 10;
/// Meta-row texel of probe 0's record; probe i takes three from `16 + 3i`.
pub const LOCAL_PROBE_RECORD_TEXEL: usize = 16;

const _: () = {
    let mut k = 0;
    while k < LOCAL_PROBE_LEVELS {
        let edge = LOCAL_PROBE_LEVEL_SIZES[k] + 2;
        assert!(LOCAL_PROBE_LEVEL_ORIGINS[k][0] + edge <= LOCAL_PROBE_SLOT_W && LOCAL_PROBE_LEVEL_ORIGINS[k][1] + edge <= LOCAL_PROBE_SLOT_H);
        k += 1;
    }
    // Every record fits the meta row of a texture wide enough for one slot.
    assert!(LOCAL_PROBE_RECORD_TEXEL + 3 * MAX_LOCAL_PROBES <= LOCAL_PROBE_SLOT_W);
};

/// The octahedral square's uv of direction `d` (need not be unit): `+z` at
/// the centre, `-z` folded out to the corners. The same mapping as the GI
/// probes' `gi_oct` and the lane's `mat_local_probe_sample`.
pub fn oct_encode(d: [f32; 3]) -> [f32; 2] {
    let s = (d[0].abs() + d[1].abs() + d[2].abs()).max(0.00001);
    let mut o = [d[0] / s, d[1] / s];
    if d[2] < 0.0 {
        let sign = |v: f32| if v >= 0.0 { 1.0 } else { -1.0 };
        o = [(1.0 - o[1].abs()) * sign(o[0]), (1.0 - o[0].abs()) * sign(o[1])];
    }
    [o[0] * 0.5 + 0.5, o[1] * 0.5 + 0.5]
}

/// The unit direction at octahedral `uv` (the inverse of [`oct_encode`]).
pub fn oct_decode(uv: [f32; 2]) -> [f32; 3] {
    let mut o = [uv[0] * 2.0 - 1.0, uv[1] * 2.0 - 1.0];
    let z = 1.0 - o[0].abs() - o[1].abs();
    if z < 0.0 {
        let sign = |v: f32| if v >= 0.0 { 1.0 } else { -1.0 };
        o = [(1.0 - o[1].abs()) * sign(o[0]), (1.0 - o[0].abs()) * sign(o[1])];
    }
    normalize_or_up([o[0], o[1], z])
}

/// A captured cube of radiance: six square faces of `size` x `size` texels
/// (each face holds `size * size`), in [`CUBE_FACE_BASIS`] order, row 0 at
/// the face's top.
#[derive(Clone, Debug, PartialEq)]
pub struct CubeCapture {
    pub size: usize,
    pub faces: [Vec<[f32; 4]>; 6],
}

/// `(forward, right, up)` of the faces +X, -X, +Y, -Y, +Z, -Z, right-handed
/// (`right x up = -forward`): texel (x, y) of a face looks along
/// `normalize(forward + right * (2u - 1) + up * (1 - 2v))` with `u = (x +
/// 0.5) / size`, `v = (y + 0.5) / size`, as the capture's cameras see it.
pub const CUBE_FACE_BASIS: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
    ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
    ([-1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
    ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
    ([0.0, 0.0, 1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    ([0.0, 0.0, -1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
];

impl CubeCapture {
    /// Radiance along `dir` (need not be unit): bilinear within the face it
    /// points into, held to that face's edge texels.
    pub fn sample(&self, dir: [f32; 3]) -> [f32; 3] {
        let a = dir.map(f32::abs);
        let face = if a[0] >= a[1] && a[0] >= a[2] {
            if dir[0] >= 0.0 { 0 } else { 1 }
        } else if a[1] >= a[2] {
            if dir[1] >= 0.0 { 2 } else { 3 }
        } else if dir[2] >= 0.0 { 4 } else { 5 };
        let (forward, right, up) = CUBE_FACE_BASIS[face];
        let m = dot3(dir, forward);
        if self.size == 0 || !(m > 0.0) {
            return [0.0; 3];
        }
        let size = self.size as f32;
        let last = size - 1.0;
        let px = ((dot3(dir, right) / m + 1.0) * 0.5 * size - 0.5).clamp(0.0, last);
        let py = ((1.0 - dot3(dir, up) / m) * 0.5 * size - 0.5).clamp(0.0, last);
        let (x0, y0) = (px.floor(), py.floor());
        let (fx, fy) = (px - x0, py - y0);
        let (x0, y0) = (x0 as usize, y0 as usize);
        let (x1, y1) = ((x0 + 1).min(self.size - 1), (y0 + 1).min(self.size - 1));
        let texels = &self.faces[face];
        let at = |x: usize, y: usize| texels[y * self.size + x];
        let (p, q, r, s) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
        [0, 1, 2].map(|c| {
            let top = p[c] + (q[c] - p[c]) * fx;
            let bottom = r[c] + (s[c] - r[c]) * fx;
            top + (bottom - top) * fy
        })
    }
}

/// One local probe's slot, ready for [`pack_local_probes`]:
/// `LOCAL_PROBE_SLOT_W` x `LOCAL_PROBE_SLOT_H` RGBA texels, row-major, its
/// levels and their wrap borders filled, alpha 1.
#[derive(Clone, Debug, PartialEq)]
pub struct OctProbe {
    pub data: Vec<[f32; 4]>,
}

/// Fill the wrap border of the octahedral level whose bordered tile starts
/// at `origin` in `slot` (`stride` texels a row, interior `n` x `n` from
/// origin + 1): each border texel copies the interior texel across the
/// square's fold (an edge mirrors about its midpoint, a corner takes the
/// opposite corner), so a bilinear read anywhere in the interior stays in
/// the tile and sees no seam. Nothing outside the tile is written.
pub fn fill_oct_border(slot: &mut [[f32; 4]], stride: usize, origin: [usize; 2], n: usize) {
    if n == 0 {
        return;
    }
    // Interior (x, y) and border (x, y) in tile coordinates, the interior from 1.
    let at = |x: usize, y: usize| (origin[1] + y) * stride + origin[0] + x;
    let last = n - 1;
    for i in 0..n {
        slot[at(0, 1 + i)] = slot[at(1, 1 + last - i)];
        slot[at(n + 1, 1 + i)] = slot[at(n, 1 + last - i)];
        slot[at(1 + i, 0)] = slot[at(1 + last - i, 1)];
        slot[at(1 + i, n + 1)] = slot[at(1 + last - i, n)];
    }
    slot[at(0, 0)] = slot[at(n, n)];
    slot[at(n + 1, 0)] = slot[at(1, n)];
    slot[at(0, n + 1)] = slot[at(n, 1)];
    slot[at(n + 1, n + 1)] = slot[at(1, 1)];
}

/// A local probe's slot prefiltered from `radiance` (world space, along a
/// unit direction): level 0 the radiance along each texel's direction,
/// levels 1.. split-sum GGX lobes (N = V = R) at roughness k / 3, `samples`
/// Hammersley draws each weighted by N.L as [`prefilter`] does. The draws
/// read a box-filtered pyramid of the source, each at the lod of its share
/// of the lobe, so a small bright light does not alias into a few of them.
/// Deterministic: the same source gives the same bits.
pub fn prefilter_octahedral_probe(radiance: &(dyn Fn([f32; 3]) -> [f32; 3] + Sync), samples: u32) -> OctProbe {
    let mut data = vec![[0.0, 0.0, 0.0, 1.0]; LOCAL_PROBE_SLOT_W * LOCAL_PROBE_SLOT_H];
    // 256 wide covers the finest rough level (32 texels across the
    // octahedron) with room for its pyramid.
    let pyr = Pyramid::new(&EnvMap::from_fn(256, radiance), 256);
    let w0 = pyr.levels[0].width as f32;
    let texel_sa = 4.0 * PI / (w0 * w0 * 0.5);
    for (k, (&n, &origin)) in LOCAL_PROBE_LEVEL_SIZES.iter().zip(&LOCAL_PROBE_LEVEL_ORIGINS).enumerate() {
        let rough = k as f32 / (LOCAL_PROBE_LEVELS - 1) as f32;
        let lobe = if k == 0 { Vec::new() } else { ggx_samples(rough, samples.max(1), texel_sa) };
        // An octahedral texel covers 4π / n² on average: no draw reads finer.
        let base_lod = (0.5 * (4.0 * PI / (n * n) as f32 / texel_sa).log2()).max(0.0);
        for y in 0..n {
            for x in 0..n {
                let d = oct_decode([(x as f32 + 0.5) / n as f32, (y as f32 + 0.5) / n as f32]);
                let c = if k == 0 {
                    radiance(d)
                } else {
                    let t = any_perpendicular(d);
                    let m = lobe_mean(&pyr, &lobe, [d, t, cross3(d, t)], base_lod);
                    [m[0], m[1], m[2]]
                };
                data[(origin[1] + 1 + y) * LOCAL_PROBE_SLOT_W + origin[0] + 1 + x] = [c[0], c[1], c[2], 1.0];
            }
        }
        fill_oct_border(&mut data, LOCAL_PROBE_SLOT_W, origin, n);
    }
    OctProbe { data }
}

/// A local probe as the lane reads it: captured at `pos`, its reflections
/// box-projected onto `box_min..box_max`, weighted in over `blend_margin`
/// inside the box's faces, its radiance scaled by `gain`. `flags` is the
/// host's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocalProbeRecord {
    pub pos: [f32; 3],
    pub blend_margin: f32,
    pub box_min: [f32; 3],
    pub flags: f32,
    pub box_max: [f32; 3],
    pub gain: f32,
}

/// Pack local probes into a lane texture from [`pack_ibl`], replacing any
/// packed before: texel 10 = `(count, y0, LOCAL_PROBE_SLOT_W,
/// LOCAL_PROBE_SLOT_H)`; per probe i, texels `16 + 3i ..` = `(pos,
/// blend_margin)`, `(box_min, flags)`, `(box_max, gain)`; the slots appended
/// from row `y0` (the height without probes), `width / LOCAL_PROBE_SLOT_W` to
/// a band, probe i at `((i % per_band) * LOCAL_PROBE_SLOT_W, y0 + (i /
/// per_band) * LOCAL_PROBE_SLOT_H)`. The texture never gets wider, so one
/// narrower than a slot packs none. Returns how many were packed (at most
/// [`MAX_LOCAL_PROBES`]).
pub fn pack_local_probes(ibl: &mut IblTexture, probes: &[(LocalProbeRecord, &OctProbe)]) -> usize {
    let width = ibl.width;
    if width < LOCAL_PROBE_SLOT_W {
        return 0;
    }
    let meta = LOCAL_PROBE_META_TEXEL * 4;
    let [count, y0] = [ibl.data[meta], ibl.data[meta + 1]];
    if count > 0.0 && y0 >= 1.0 && (y0 as usize) < ibl.height {
        ibl.height = y0 as usize;
        ibl.data.truncate(ibl.height * width * 4);
    }
    ibl.data[meta..(LOCAL_PROBE_RECORD_TEXEL + 3 * MAX_LOCAL_PROBES) * 4].fill(0.0);
    let count = probes.len().min(MAX_LOCAL_PROBES);
    if count == 0 {
        return 0;
    }
    let y0 = ibl.height;
    let per_band = width / LOCAL_PROBE_SLOT_W;
    ibl.height = y0 + count.div_ceil(per_band) * LOCAL_PROBE_SLOT_H;
    ibl.data.resize(ibl.height * width * 4, 0.0);
    ibl.data[meta..meta + 4].copy_from_slice(&[count as f32, y0 as f32, LOCAL_PROBE_SLOT_W as f32, LOCAL_PROBE_SLOT_H as f32]);
    let finite_or_zero = |v: f32| if v.is_finite() { v.max(0.0) } else { 0.0 };
    for (i, (record, probe)) in probes[..count].iter().enumerate() {
        assert_eq!(probe.data.len(), LOCAL_PROBE_SLOT_W * LOCAL_PROBE_SLOT_H, "a local probe's slot is LOCAL_PROBE_SLOT_W x LOCAL_PROBE_SLOT_H");
        let r = (LOCAL_PROBE_RECORD_TEXEL + 3 * i) * 4;
        let [p, lo, hi] = [record.pos, record.box_min, record.box_max];
        ibl.data[r..r + 12].copy_from_slice(&[
            p[0], p[1], p[2], finite_or_zero(record.blend_margin),
            lo[0], lo[1], lo[2], record.flags,
            hi[0], hi[1], hi[2], finite_or_zero(record.gain),
        ]);
        let (sx, sy) = ((i % per_band) * LOCAL_PROBE_SLOT_W, y0 + (i / per_band) * LOCAL_PROBE_SLOT_H);
        for (y, row) in probe.data.chunks(LOCAL_PROBE_SLOT_W).enumerate() {
            let o = ((sy + y) * width + sx) * 4;
            for (dst, c) in ibl.data[o..o + LOCAL_PROBE_SLOT_W * 4].chunks_mut(4).zip(row) {
                dst.copy_from_slice(c);
            }
        }
    }
    count
}

/// Lagarde's box projection: the direction from the probe at `probe_pos` to
/// where the ray from `wp` along `r` leaves the box (at least 0.01 along
/// it), so a probe's reflection lines up with the room it was captured in.
pub fn box_project(wp: [f32; 3], r: [f32; 3], box_min: [f32; 3], box_max: [f32; 3], probe_pos: [f32; 3]) -> [f32; 3] {
    let mut t = f32::MAX;
    for a in 0..3 {
        let inv = 1.0 / (r[a] + if r[a] >= 0.0 { 1e-5 } else { -1e-5 });
        t = t.min(((box_min[a] - wp[a]) * inv).max((box_max[a] - wp[a]) * inv));
    }
    let t = t.max(0.01);
    normalize_or_up([0, 1, 2].map(|a| wp[a] + r[a] * t - probe_pos[a]))
}

/// A local probe's weight at `wp`: 1 deeper than `blend_margin` inside its
/// box, smoothly 0 at the box's faces and outside.
pub fn local_probe_weight(wp: [f32; 3], box_min: [f32; 3], box_max: [f32; 3], blend_margin: f32) -> f32 {
    let mut inner = f32::MAX;
    for a in 0..3 {
        inner = inner.min((wp[a] - box_min[a]).min(box_max[a] - wp[a]));
    }
    smoothstep(0.0, blend_margin.max(0.001), inner)
}

/// One level of an octahedral tile, bilinear by hand inside its wrap border:
/// `tile` the bordered tile's top-left in `fetch`'s texels, `n` its interior edge.
fn oct_level_bilinear(fetch: &dyn Fn(usize, usize) -> [f32; 4], tile: [usize; 2], n: usize, uv: [f32; 2]) -> [f32; 3] {
    let px = (tile[0] + 1) as f32 + uv[0] * n as f32 - 0.5;
    let py = (tile[1] + 1) as f32 + uv[1] * n as f32 - 0.5;
    let (x0, y0) = (px.floor(), py.floor());
    let (fx, fy) = (px - x0, py - y0);
    let (x0, y0) = (x0.max(0.0) as usize, y0.max(0.0) as usize);
    let (a, b, c, d) = (fetch(x0, y0), fetch(x0 + 1, y0), fetch(x0, y0 + 1), fetch(x0 + 1, y0 + 1));
    [0, 1, 2].map(|i| {
        let top = a[i] + (b[i] - a[i]) * fx;
        let bottom = c[i] + (d[i] - c[i]) * fx;
        top + (bottom - top) * fy
    })
}

/// Probe `index`'s prefiltered radiance along world `dir` at `rough`, read
/// from a packed lane texture as the lane's `mat_local_probe_sample` reads
/// it: the two nearest levels, each bilinear inside its wrap border, mixed
/// by roughness. No rotation: probes are captured in world space. Black for
/// a probe the texture does not hold.
pub fn sample_local_probe(ibl: &IblTexture, index: usize, dir: [f32; 3], rough: f32) -> [f32; 3] {
    let meta = ibl.texel(LOCAL_PROBE_META_TEXEL, 0);
    let (slot_w, slot_h) = (meta[2] as usize, meta[3] as usize);
    if index as f32 >= meta[0] || slot_w == 0 || ibl.width < slot_w {
        return [0.0; 3];
    }
    let per_band = ibl.width / slot_w;
    let slot = [(index % per_band) * slot_w, meta[1] as usize + (index / per_band) * slot_h];
    let uv = oct_encode(dir);
    let lf = rough.clamp(0.0, 1.0) * (LOCAL_PROBE_LEVELS - 1) as f32;
    let k0 = lf.floor();
    let k1 = (k0 + 1.0).min((LOCAL_PROBE_LEVELS - 1) as f32);
    let fetch = |x: usize, y: usize| ibl.texel(x, y);
    let level = |k: f32| {
        let k = k as usize;
        let origin = LOCAL_PROBE_LEVEL_ORIGINS[k];
        oct_level_bilinear(&fetch, [slot[0] + origin[0], slot[1] + origin[1]], LOCAL_PROBE_LEVEL_SIZES[k], uv)
    };
    let (a, b) = (level(k0), level(k1));
    [0, 1, 2].map(|c| a[c] + (b[c] - a[c]) * (lf - k0))
}

/// The local probes' share of the reflection at `wp` along `r`, exactly as
/// the lane's `mat_local_probe_lookup` takes it from a packed lane texture:
/// `active` names up to four probes (-1 none); each holding `wp` adds its
/// box-projected sample x its weight x gain. Returns `(rgb, w)`: summed
/// weights above 1 are normalized to 1; below, the caller fills `1 - w`
/// from the global map. Zero without local probes.
pub fn local_probe_lookup(ibl: &IblTexture, wp: [f32; 3], r: [f32; 3], rough: f32, active: [f32; 4]) -> [f32; 4] {
    let meta = ibl.texel(LOCAL_PROBE_META_TEXEL, 0);
    if meta[0] < 0.5 || ibl.width < LOCAL_PROBE_SLOT_W {
        return [0.0; 4];
    }
    let mut sum = [0.0f32; 3];
    let mut sum_w = 0.0f32;
    for pick in active {
        if !(pick > -0.5 && pick < meta[0] - 0.5) {
            continue;
        }
        let index = (pick + 0.5).floor() as usize;
        let t = LOCAL_PROBE_RECORD_TEXEL + 3 * index;
        let (at, lo, hi) = (ibl.texel(t, 0), ibl.texel(t + 1, 0), ibl.texel(t + 2, 0));
        let (pos, box_min, box_max) = ([at[0], at[1], at[2]], [lo[0], lo[1], lo[2]], [hi[0], hi[1], hi[2]]);
        let w = local_probe_weight(wp, box_min, box_max, at[3]);
        if w > 0.001 {
            let c = sample_local_probe(ibl, index, box_project(wp, r, box_min, box_max, pos), rough);
            for k in 0..3 {
                sum[k] += c[k] * (w * hi[3]);
            }
            sum_w += w;
        }
    }
    if sum_w > 1.0 {
        return [sum[0] / sum_w, sum[1] / sum_w, sum[2] / sum_w, 1.0];
    }
    [sum[0], sum[1], sum[2], sum_w]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rle_channel(vals: &[u8], out: &mut Vec<u8>) {
        let mut i = 0;
        while i < vals.len() {
            let mut run = 1;
            while i + run < vals.len() && vals[i + run] == vals[i] && run < 127 {
                run += 1;
            }
            if run >= 3 {
                out.push(128 + run as u8);
                out.push(vals[i]);
                i += run;
            } else {
                let start = i;
                let mut n = 0;
                while i < vals.len() && n < 128 {
                    let mut r = 1;
                    while i + r < vals.len() && vals[i + r] == vals[i] && r < 3 {
                        r += 1;
                    }
                    if r >= 3 {
                        break;
                    }
                    i += 1;
                    n += 1;
                }
                out.push(n as u8);
                out.extend_from_slice(&vals[start..start + n]);
            }
        }
    }

    fn write_hdr(w: usize, h: usize, px: &[[f32; 3]], rle: bool, exposure: Option<f32>) -> Vec<u8> {
        let mut out = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n".to_vec();
        if let Some(e) = exposure {
            out.extend_from_slice(format!("EXPOSURE={e}\n").as_bytes());
        }
        out.extend_from_slice(format!("\n-Y {h} +X {w}\n").as_bytes());
        for y in 0..h {
            let row: Vec<[u8; 4]> = (0..w).map(|x| float_to_rgbe(px[y * w + x])).collect();
            if rle {
                out.extend_from_slice(&[2, 2, (w >> 8) as u8, (w & 255) as u8]);
                for ch in 0..4 {
                    let vals: Vec<u8> = row.iter().map(|p| p[ch]).collect();
                    rle_channel(&vals, &mut out);
                }
            } else {
                for p in row {
                    out.extend_from_slice(&p);
                }
            }
        }
        out
    }

    fn pixels(w: usize, h: usize) -> Vec<[f32; 3]> {
        (0..w * h)
            .map(|i| {
                let f = i as f32;
                if i % 5 == 0 {
                    [2.0, 2.0, 2.0]
                } else {
                    [0.01 + f * 0.37, 0.5 + (f * 0.13).sin().abs() * 20.0, 100.0 / (1.0 + f)]
                }
            })
            .collect()
    }

    fn check(env: &EnvMap, px: &[[f32; 3]], scale: f32) {
        for (i, p) in px.iter().enumerate() {
            let got = env.data[i];
            for k in 0..3 {
                let want = p[k] * scale;
                let m = p[0].max(p[1]).max(p[2]) * scale;
                assert!((got[k] - want).abs() <= m / 128.0 + 1e-6, "px {i} ch {k}: {} vs {want}", got[k]);
            }
        }
    }

    #[test]
    fn rgbe_flat_roundtrip() {
        let px = pixels(3, 2);
        let env = load_hdr(&write_hdr(3, 2, &px, false, None), &mut DecodeBudget::default()).unwrap();
        assert_eq!((env.width, env.height), (3, 2));
        check(&env, &px, 1.0);
    }

    #[test]
    fn rgbe_rle_roundtrip_with_exposure() {
        let px = pixels(20, 3);
        let env = load_hdr(&write_hdr(20, 3, &px, true, Some(2.0)), &mut DecodeBudget::default()).unwrap();
        assert_eq!((env.width, env.height), (20, 3));
        check(&env, &px, 0.5);
    }

    #[test]
    fn hdr_rejects_garbage() {
        assert!(load_hdr(b"hello", &mut DecodeBudget::default()).is_err());
        assert!(load_hdr(b"#?RADIANCE\n\n-Y 2 +X 2\n\x01", &mut DecodeBudget::default()).is_err());
    }

    #[test]
    fn hdr_size_bombs_fail_before_allocating() {
        // A few bytes claiming 8192x8192 (or an overflowing size) are refused
        // on the header, and nothing is charged.
        let mut budget = DecodeBudget::default();
        for res in ["-Y 8192 +X 8192", "-Y 4294967296 +X 4294967296", "-Y 18446744073709551615 +X 2", "-Y 0 +X 5"] {
            let bytes = format!("#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n{res}\n\x02\x02\x20\x00");
            assert!(load_hdr(bytes.as_bytes(), &mut budget).is_err(), "{res}");
            assert_eq!(budget.used(), 0, "{res}");
        }
        // A real image over the budget is refused; within it, it is charged.
        let px = pixels(20, 3);
        let file = write_hdr(20, 3, &px, true, None);
        assert!(load_hdr(&file, &mut DecodeBudget::new(20 * 3 * 16)).is_err());
        let mut budget = DecodeBudget::new(1 << 20);
        load_hdr(&file, &mut budget).unwrap();
        assert_eq!(budget.used(), 20 * 3 * 16, "the float image stays charged, the staging is given back");
    }

    #[test]
    fn uv_dir_inverse() {
        assert!((dir_to_equirect_uv([0.0, 0.0, -1.0])[0] - 0.5).abs() < 1e-6);
        assert!((dir_to_equirect_uv([1.0, 0.0, 0.0])[0] - 0.75).abs() < 1e-6);
        for i in 0..200 {
            let uv = [((i * 37) % 100) as f32 / 100.0 + 0.005, ((i * 13) % 97) as f32 / 97.0 * 0.98 + 0.01];
            let back = dir_to_equirect_uv(equirect_uv_to_dir(uv));
            assert!((back[0] - uv[0]).abs() < 1e-4 && (back[1] - uv[1]).abs() < 1e-4, "{uv:?} {back:?}");
        }
    }

    /// The mapping in angles is the mapping of the direction the angles
    /// name, and keeps the azimuth where the direction loses it (the poles).
    #[test]
    fn the_angles_map_as_their_direction_does() {
        for i in 0..200 {
            let (az, el) = (((i * 37) % 360) as f32 - 180.0 + 0.25, ((i * 13) % 179) as f32 - 89.0);
            let (a, e) = (az.to_radians(), el.to_radians());
            let dir = [a.sin() * e.cos(), e.sin(), -a.cos() * e.cos()];
            let (uv, want) = (az_el_to_equirect_uv(az, el), dir_to_equirect_uv(dir));
            let du = (uv[0] - want[0]).abs();
            assert!(du.min(1.0 - du) < 1e-5 && (uv[1] - want[1]).abs() < 1e-5, "{az}, {el}: {uv:?} vs {want:?}");
            let back = equirect_uv_to_az_el(uv);
            let da = (back[0] - az).rem_euclid(360.0);
            assert!(da.min(360.0 - da) < 1e-3 && (back[1] - el).abs() < 1e-3, "{az}, {el}: back at {back:?}");
        }
        assert_eq!(az_el_to_equirect_uv(0.0, 0.0), [0.5, 0.5]);
        assert_eq!(az_el_to_equirect_uv(90.0, 90.0), [0.75, 0.0], "the zenith keeps its azimuth");
        assert_eq!(az_el_to_equirect_uv(-90.0, -95.0), [0.25, 1.0]);
        assert_eq!(equirect_uv_to_az_el([0.75, 0.0]), [90.0, 90.0]);
    }

    fn lum_stats(env: &EnvMap) -> (f32, f32) {
        let m = env.mean();
        let mean = 0.2126 * m[0] + 0.7152 * m[1] + 0.0722 * m[2];
        let mut var = 0.0f64;
        let mut w = 0.0f64;
        for y in 0..env.height {
            let sa = env.texel_solid_angle(y) as f64;
            for x in 0..env.width {
                let l = luminance(env.data[y * env.width + x]) - mean;
                var += (l * l) as f64 * sa;
                w += sa;
            }
        }
        (mean, (var / w) as f32)
    }

    #[test]
    fn prefilter_smooths_and_preserves_energy() {
        let env = EnvMap::procedural(&EnvPreset::Studio, 256, 1.0, 0.0);
        let t = std::time::Instant::now();
        let atlas = prefilter(&env, 128, 6);
        eprintln!("prefilter 128x6 from 256: {:?}", t.elapsed());
        assert_eq!((atlas.width, atlas.height, atlas.levels), (128, 384, 6));
        let l0 = atlas.level(0);
        let src = env.resized(128);
        let (m_src, _) = lum_stats(&src);
        let (m0, v0) = lum_stats(&l0);
        assert!((m0 - m_src).abs() / m_src < 0.01, "{m0} {m_src}");
        let mut prev_var = v0;
        for k in 1..6 {
            let (m, v) = lum_stats(&atlas.level(k));
            assert!((m - m0).abs() / m0 < 0.06, "level {k} mean {m} vs {m0}");
            assert!(v <= prev_var * 1.02, "level {k} var {v} > {prev_var}");
            prev_var = v;
        }
        assert!(prev_var < v0 * 0.5);
        assert_eq!(atlas, prefilter(&env, 128, 6));
    }

    /// Cancellation at every level and row boundary returns no atlas;
    /// an uninterrupted serial preparation retains the same result.
    #[test]
    fn prefilter_until_asks_before_every_level() {
        let env = EnvMap::procedural(&EnvPreset::Sunset, 32, 1.0, 0.0);
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let never = || {
            asked.fetch_add(1, Ordering::Relaxed);
            false
        };
        assert_eq!(prefilter_until(&env, 16, 6, &never), Some(prefilter(&env, 16, 6)));
        assert_eq!(asked.load(Ordering::Relaxed), 6 * (1 + 8), "one question per level and row");
        for k in 0..6 * (1 + 8) {
            asked.store(0, Ordering::Relaxed);
            let before_k = || {
                asked.fetch_add(1, Ordering::Relaxed);
                asked.load(Ordering::Relaxed) > k
            };
            assert_eq!(prefilter_until(&env, 16, 6, &before_k), None, "stopped at boundary {k}");
            assert_eq!(asked.load(Ordering::Relaxed), k + 1, "nothing asked after the stop");
        }
    }

    #[test]
    fn spread_rows_preserve_bits_and_cancel_within_a_level() {
        use std::sync::atomic::AtomicUsize;
        let env = EnvMap::procedural(&EnvPreset::Sunset, 32, 1.0, 0.0);
        let serial = prefilter(&env, 16, 4);
        let reverse = |n, f: &(dyn Fn(usize) + Sync)| (0..n).rev().for_each(f);
        let threaded = |n, f: &(dyn Fn(usize) + Sync)| {
            std::thread::scope(|scope| {
                for worker in 0..2 {
                    scope.spawn(move || (worker..n).step_by(2).for_each(f));
                }
            });
        };
        for run in [&reverse as &dyn Fn(usize, &(dyn Fn(usize) + Sync)), &threaded] {
            assert_eq!(prefilter_spread(&env, 16, 4, &|| false, run).unwrap().data, serial.data, "row scheduling preserves every texel");
            for width in [16, 32, 48] {
                assert_eq!(env.resized_spread(width, run), env.resized(width), "resize preserves bits at width {width}");
            }
            let asked = AtomicUsize::new(0);
            // The first level has eight rows: stop after some have started,
            // even if workers finish in a different order.
            let stop = || asked.fetch_add(1, Ordering::Relaxed) >= 4;
            assert!(prefilter_spread(&env, 16, 4, &stop, run).is_none(), "a mid-level stop discards the atlas");
        }
    }

    #[test]
    fn split_prefilter_keeps_each_sources_bits_and_cancellation() {
        // Different source sizes catch using the other pyramid's texel solid angle or LOD.
        let first = EnvMap::procedural(&EnvPreset::Softbox, 64, 1.0, 0.0);
        let second = EnvMap::procedural(&EnvPreset::Sunset, 32, 1.0, 0.0);
        let levels = 4;
        let a = prefilter(&first, 16, levels);
        let b = prefilter(&second, 16, levels);
        let reverse = |n, f: &(dyn Fn(usize) + Sync)| (0..n).rev().for_each(f);
        let bits = |level: EnvMap| level.data.into_iter().map(|p| p.map(f32::to_bits)).collect::<Vec<_>>();
        for split in [0, 2, levels] {
            let got = prefilter_split_spread(&first, &second, split, 16, levels, &|| false, &reverse).unwrap();
            assert_eq!(got.key_levels, split, "split {split}: the atlas reports its keyed levels");
            for k in 0..levels {
                let source = if k < split { &a } else { &b };
                let level = got.level(k);
                let mut expected = source.level(k);
                if split > 0 && k > 0 {
                    for (c, out) in expected.data.iter_mut().zip(&level.data) {
                        if k < split {
                            assert!((out[3] - c[3]).abs() <= 1e-6, "split {split}, level {k}: prefiltering constant source alpha preserves its value");
                            c[3] = out[3];
                        } else {
                            c[3] = luminance(*c);
                        }
                    }
                }
                assert_eq!(bits(level), bits(expected), "split {split}, level {k}: row order and source switching preserve RGB bits and the expected alpha");
            }
        }
        // Stop partway through a keyed level and partway through a keyless level.
        for boundary in [4, 2 * (1 + a.level_height) + 4] {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let stop = || asked.fetch_add(1, Ordering::Relaxed) >= boundary;
            assert!(prefilter_split_spread(&first, &second, 2, 16, levels, &stop, &reverse).is_none(), "boundary {boundary}: a stopped split preparation returns no atlas");
            assert_eq!(asked.load(Ordering::Relaxed), boundary + 1, "boundary {boundary}: no stop calls after cancellation");
        }
    }

    #[test]
    fn small_key_atlas_matches_lobe_after_prefilter_normalisation() {
        // One key cap near the equator (where the pyramid's box filter is closest to uniform in
        // solid angle), centred on an atlas texel so no texel interpolation enters, read from a
        // 512-wide source as the renderer's lighting copy is.
        let width = 64;
        let (x, y) = (width / 4, width / 4);
        let key_dir = equirect_uv_to_dir([(x as f32 + 0.5) / width as f32, (y as f32 + 0.5) / (width / 2) as f32]);
        let cap = 10.0f32.to_radians();
        let radiance = 20.0;
        let env = EnvMap::from_fn(512, |d| if dot3(d, key_dir) >= cap.cos() { [radiance; 3] } else { [0.0; 3] });
        let atlas = prefilter(&env, width, 6);
        // Three levels give roughness 0.5 exactly.
        let half = prefilter(&env, width, 3);
        let read = |atlas: &EnvAtlas, level: usize| atlas.data[(level * atlas.level_height + y) * atlas.width + x][0];
        let pyramid = Pyramid::new(&env, 512);
        let w0 = pyramid.levels[0].width as f32;
        let texel_sa = 4.0 * PI / (w0 * w0 * 0.5);
        // GGX D (the shaders' and the sampler's), alpha = rough^2, at n.h = c.
        let ggx = |rough: f32, c: f32| {
            let a2 = (rough * rough).max(1e-4).powi(2);
            let x = c * c * (a2 - 1.0) + 1.0;
            a2 / (PI * x * x)
        };
        // Over the cap, with n = v = the key's centre: theta from the centre, n.l = cos theta,
        // n.h = cos(theta / 2), the sampler's pdf(l) = D / 4.
        let over_cap = |f: &dyn Fn(f32) -> f32| {
            let steps = 400;
            (0..steps).map(|i| {
                let theta = (i as f32 + 0.5) / steps as f32 * cap;
                f(theta) * theta.sin() * (cap / steps as f32) * TAU
            }).sum::<f32>()
        };
        let comparisons = [(0.4f32, read(&atlas, 2)), (0.5, read(&half, 1)), (0.6, read(&atlas, 3)), (0.8, read(&atlas, 4)), (1.0, read(&atlas, 5))].map(|(rough, value)| {
            // The prefilter weights each sample by n.l and divides by the sum: E[n.l] over the
            // same 64 draws (samples below the horizon count as zero, as they add no weight).
            let e = ggx_samples(rough, 64, texel_sa).iter().map(|(_, w, _)| *w).sum::<f32>() / 64.0;
            let sampled = radiance * over_cap(&|t| t.cos() * ggx(rough, (t * 0.5).cos()) / 4.0);
            // The directional lobe's view of the same key at normal incidence (G = 1): L D / 4.
            let lobe = radiance * over_cap(&|t| ggx(rough, (t * 0.5).cos()) / 4.0);
            let expected = sampled / e;
            eprintln!("small-key prefilter normalisation: roughness {rough:.1}: atlas {value:.6}, lobe {lobe:.6}, atlas / lobe {:.4}, E[n.l] {e:.4}, atlas / (lobe-side n.l integral / E) {:.4}", value / lobe, value / expected);
            (rough, value, expected, value / lobe, e)
        });
        // The unit check. The prefilter's n.l weighting divided by the sum of the weights can
        // raise a small key by at most 1 / E[n.l] over the lobe's estimate; filtered importance
        // sampling (each draw reads a pyramid level as wide as its share of the lobe) keeps it
        // between the two (measured 1.04, 1.11, 1.22, 1.71, 2.63 at 0.4 .. 1.0). A factor of pi
        // or the old gain of 3 falls outside. Where the key cut cross-fades the two estimators
        // (roughness 0.4 to 0.6 for a 22 degree key) they agree within 1.3x.
        for (rough, value, expected, raw, e) in comparisons {
            assert!(raw >= 0.9 && raw <= 1.1 / e, "roughness {rough}: the small-key atlas lies between the lobe and the lobe over E[n.l] (atlas/lobe {raw}, 1/E {}, atlas {value}, n.l-weighted expectation {expected})", 1.0 / e);
            if rough <= 0.6 {
                assert!(raw <= 1.3, "roughness {rough}: in the cut's cross-fade band the atlas and the lobe agree within 1.3x (atlas/lobe {raw})");
            }
        }
    }

    #[test]
    fn sh9_constant_env_is_constant_irradiance() {
        let env = EnvMap::constant(64, [0.5, 1.0, 2.0]);
        let c = sh9(&env);
        for d in [[0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.5773, -0.5773, 0.5773]] {
            let e = sh9_irradiance(&c, d);
            for (k, l) in [0.5, 1.0, 2.0].iter().enumerate() {
                assert!((e[k] - PI * l).abs() / (PI * l) < 0.01, "{d:?} {e:?}");
            }
        }
    }

    #[test]
    fn sh9_sees_the_bright_side() {
        let env = EnvPreset::Gradient { top: [2.0; 3], horizon: [0.5; 3], bottom: [0.0; 3] };
        let c = sh9(&EnvMap::procedural(&env, 64, 1.0, 0.0));
        assert!(sh9_irradiance(&c, [0.0, 1.0, 0.0])[0] > 2.0 * sh9_irradiance(&c, [0.0, -1.0, 0.0])[0]);
    }

    #[test]
    fn presets_are_finite_deterministic_and_rotate() {
        for name in EnvPreset::NAMES {
            let p = EnvPreset::by_name(name).unwrap();
            let a = EnvMap::procedural(&p, 64, 1.0, 0.0);
            assert_eq!(a, EnvMap::procedural(&p, 64, 1.0, 0.0));
            assert!(a.data.iter().all(|c| c.iter().all(|v| v.is_finite() && *v >= 0.0)), "{name}");
            assert!(a.mean()[0] > 0.0, "{name}");
        }
        // The sunset's sun is at yaw 0 (-z); rotating by 90° moves it.
        let s0 = EnvMap::procedural(&EnvPreset::Sunset, 256, 1.0, 0.0).brightest_direction();
        assert!(s0[2] < -0.9, "{s0:?}");
        let s90 = EnvMap::procedural(&EnvPreset::Sunset, 256, 1.0, 90.0).brightest_direction();
        assert!(s90[0].abs() > 0.9, "{s90:?}");
    }

    #[test]
    fn the_lane_texture_carries_sh9_and_its_meta_then_the_atlas() {
        let env = EnvMap::procedural(&EnvPreset::Studio, 64, 1.0, 0.0);
        let atlas = prefilter(&env, 32, 4);
        let sh = sh9(&env);
        let t = pack_ibl(&atlas, &sh, 2.0, 90.0);
        assert_eq!((t.width, t.height), (atlas.width, atlas.height + 1));
        assert_eq!(t.data.len(), t.width * t.height * 4);
        assert_eq!(&t.data[0..3], &sh[0]);
        assert_eq!(&t.data[32..35], &sh[8]);
        assert_eq!(t.data[36], atlas.levels as f32);
        assert_eq!(t.data[37], atlas.level_height as f32);
        assert_eq!(t.data[38], 2.0);
        assert!((t.data[39] - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
        let row1 = t.width * 4;
        assert_eq!(&t.data[row1..row1 + 3], &atlas.data[0][0..3]);
        let last = (t.height * t.width - 1) * 4;
        assert_eq!(&t.data[last..last + 3], &atlas.data[atlas.data.len() - 1][0..3]);
    }

    /// The shader's reads of the lane texture (builtin.rs `mat_ibl_meta` and
    /// `mat_ibl_level`) on the CPU: `size()` is the texture's size and
    /// sampling is nearest at normalized coordinates.
    struct ShaderReads<'a> {
        t: &'a IblTexture,
    }

    impl ShaderReads<'_> {
        fn nearest(&self, u: f32, v: f32) -> [f32; 4] {
            let x = ((u * self.t.width as f32).floor().max(0.0) as usize).min(self.t.width - 1);
            let y = ((v * self.t.height as f32).floor().max(0.0) as usize).min(self.t.height - 1);
            let o = (y * self.t.width + x) * 4;
            [self.t.data[o], self.t.data[o + 1], self.t.data[o + 2], self.t.data[o + 3]]
        }

        fn meta(&self, i: f32) -> [f32; 4] {
            self.nearest((i + 0.5) / self.t.width as f32, 0.5 / self.t.height as f32)
        }

        fn level(&self, uv: [f32; 2], k: f32) -> [f32; 3] {
            let (w, rows) = (self.t.width as f32, self.t.height as f32);
            let h = self.meta(9.0)[1];
            let px = uv[0] * w - 0.5;
            let py = (uv[1] * h - 0.5).max(0.0).min(h - 1.0);
            let (x0, y0) = (px.floor(), py.floor());
            let (fx, fy) = (px - x0, py - y0);
            let xa = (x0 - (x0 / w).floor() * w + 0.5) / w;
            let xb = (x0 + 1.0 - ((x0 + 1.0) / w).floor() * w + 0.5) / w;
            let ya = (1.0 + k * h + y0 + 0.5) / rows;
            let yb = (1.0 + k * h + (y0 + 1.0).min(h - 1.0) + 0.5) / rows;
            let mix = |a: [f32; 4], b: [f32; 4], f: f32| [0, 1, 2].map(|c| a[c] + (b[c] - a[c]) * f);
            let a = mix(self.nearest(xa, ya), self.nearest(xb, ya), fx);
            let b = mix(self.nearest(xa, yb), self.nearest(xb, yb), fx);
            [0, 1, 2].map(|c| a[c] + (b[c] - a[c]) * fy)
        }
    }

    #[test]
    fn the_shader_reads_the_texels_pack_ibl_wrote() {
        let env = EnvMap::procedural(&EnvPreset::Sunset, 64, 1.0, 0.0);
        let atlas = prefilter(&env, 32, 4);
        let sh = sh9(&env);
        let t = pack_ibl(&atlas, &sh, 2.0, 90.0);
        let exact = ShaderReads { t: &t };
        assert_eq!(exact.meta(9.0), [atlas.levels as f32, atlas.level_height as f32, 2.0, 90f32.to_radians()]);
        for k in 0..atlas.levels {
            for (x, y) in [(0, 0), (5, 3), (atlas.width - 1, atlas.level_height - 1)] {
                let uv = [(x as f32 + 0.5) / atlas.width as f32, (y as f32 + 0.5) / atlas.level_height as f32];
                let want = atlas.data[(k * atlas.level_height + y) * atlas.width + x];
                let got = exact.level(uv, k as f32);
                assert!((0..3).all(|c| (got[c] - want[c]).abs() <= 1e-4 * want[c].abs().max(1.0)), "level {k} ({x}, {y}): {got:?} vs {want:?}");
            }
        }
    }

    fn close3(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() <= tol)
    }

    #[test]
    fn oct_round_trips_every_direction() {
        let s = 1.0 / 3f32.sqrt();
        let mut dirs = vec![[1.0, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]];
        for i in 0..8 {
            dirs.push([0, 1, 2].map(|k| if (i >> k) & 1 == 0 { s } else { -s }));
        }
        for i in 0..37 {
            for j in 0..19 {
                dirs.push(equirect_uv_to_dir([(i as f32 + 0.25) / 37.0, (j as f32 + 0.5) / 19.0]));
            }
        }
        for d in dirs {
            let uv = oct_encode(d);
            assert!((0.0..=1.0).contains(&uv[0]) && (0.0..=1.0).contains(&uv[1]), "{d:?}: uv {uv:?}");
            let back = oct_decode(uv);
            assert!(close3(back, d, 2e-5), "{d:?} -> {uv:?} -> {back:?}");
        }
        let n = 64;
        for y in 0..n {
            for x in 0..n {
                let uv = [(x as f32 + 0.5) / n as f32, (y as f32 + 0.5) / n as f32];
                let back = oct_encode(oct_decode(uv));
                assert!((back[0] - uv[0]).abs() < 1e-5 && (back[1] - uv[1]).abs() < 1e-5, "{uv:?} -> {back:?}");
            }
        }
        // The GI probes' convention: +z at the centre, -z folded out to the corners.
        assert_eq!(oct_encode([0.0, 0.0, 1.0]), [0.5, 0.5]);
        assert_eq!(oct_encode([0.0, 0.0, -1.0]), [1.0, 1.0]);
        assert_eq!(oct_encode([1.0, 0.0, 0.0]), [1.0, 0.5]);
    }

    /// Every border texel is the interior texel across the octahedral fold,
    /// so a bilinear read at the interior's very edge averages the two sides
    /// of one seam, which decode to the same directions.
    #[test]
    fn the_oct_border_wraps_across_the_fold() {
        let (n, stride, origin) = (8usize, 20usize, [3usize, 2usize]);
        let sentinel = [-7.0f32; 4];
        let mut slot = vec![sentinel; stride * 14];
        let interior = |x: usize, y: usize| [x as f32, y as f32, (x * 31 + y * 7) as f32, 1.0];
        for y in 0..n {
            for x in 0..n {
                slot[(origin[1] + 1 + y) * stride + origin[0] + 1 + x] = interior(x, y);
            }
        }
        fill_oct_border(&mut slot, stride, origin, n);
        let last = n as i32 - 1;
        let fold = |x: i32, y: i32| match (x < 0, x > last, y < 0, y > last) {
            (true, _, true, _) => (last, last),
            (_, true, true, _) => (0, last),
            (true, _, _, true) => (last, 0),
            (_, true, _, true) => (0, 0),
            (true, ..) => (0, last - y),
            (_, true, ..) => (last, last - y),
            (_, _, true, _) => (last - x, 0),
            _ => (last - x, last),
        };
        for y in -1..=n as i32 {
            for x in -1..=n as i32 {
                if (0..=last).contains(&x) && (0..=last).contains(&y) {
                    continue;
                }
                let (fx, fy) = fold(x, y);
                let got = slot[(origin[1] as i32 + 1 + y) as usize * stride + (origin[0] as i32 + 1 + x) as usize];
                assert_eq!(got, interior(fx as usize, fy as usize), "border ({x}, {y})");
            }
        }
        for (i, c) in slot.iter().enumerate() {
            let (x, y) = (i % stride, i / stride);
            if !(origin[0]..origin[0] + n + 2).contains(&x) || !(origin[1]..origin[1] + n + 2).contains(&y) {
                assert_eq!(*c, sentinel, "({x}, {y}) lies outside the bordered tile");
            }
        }
        let fetch = |x: usize, y: usize| slot[y * stride + x];
        let read = |uv: [f32; 2]| oct_level_bilinear(&fetch, origin, n, uv);
        let mean = |a: [f32; 4], b: [f32; 4]| [0, 1, 2].map(|c| (a[c] + b[c]) * 0.5);
        for i in 0..n {
            let (v, j) = ((i as f32 + 0.5) / n as f32, n - 1 - i);
            for (uv, mirrored, a, b) in [
                ([0.0, v], [0.0, 1.0 - v], interior(0, i), interior(0, j)),
                ([1.0, v], [1.0, 1.0 - v], interior(n - 1, i), interior(n - 1, j)),
                ([v, 0.0], [1.0 - v, 0.0], interior(i, 0), interior(j, 0)),
                ([v, 1.0], [1.0 - v, 1.0], interior(i, n - 1), interior(j, n - 1)),
            ] {
                assert!(close3(read(uv), mean(a, b), 1e-5), "edge {uv:?}: {:?} vs {:?}", read(uv), mean(a, b));
                assert!(close3(read(uv), read(mirrored), 1e-5), "edge {uv:?} and {mirrored:?} read alike");
                assert!(close3(oct_decode(uv), oct_decode(mirrored), 1e-6), "edge {uv:?} and {mirrored:?} are one direction");
            }
        }
        let corners = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]].map(read);
        let all = [0, 1, 2].map(|c| (interior(0, 0)[c] + interior(n - 1, 0)[c] + interior(0, n - 1)[c] + interior(n - 1, n - 1)[c]) * 0.25);
        assert!(corners.iter().all(|c| close3(*c, all, 1e-5)), "the four corners are -z and read alike: {corners:?}");
    }

    fn face_texel_dir(face: usize, size: usize, x: usize, y: usize) -> [f32; 3] {
        let (f, r, u) = CUBE_FACE_BASIS[face];
        let (a, b) = (2.0 * (x as f32 + 0.5) / size as f32 - 1.0, 1.0 - 2.0 * (y as f32 + 0.5) / size as f32);
        normalize_or_up([0, 1, 2].map(|k| f[k] + r[k] * a + u[k] * b))
    }

    fn capture(size: usize, source: impl Fn([f32; 3]) -> [f32; 3]) -> CubeCapture {
        let faces = std::array::from_fn(|face| (0..size * size).map(|i| {
            let c = source(face_texel_dir(face, size, i % size, i / size));
            [c[0], c[1], c[2], 1.0]
        }).collect());
        CubeCapture { size, faces }
    }

    #[test]
    fn cube_faces_follow_their_basis() {
        for (face, (f, r, u)) in CUBE_FACE_BASIS.iter().enumerate() {
            assert_eq!(cross3(*r, *u), f.map(|v| -v), "face {face}: right x up = -forward");
            assert_eq!(f[face / 2], if face % 2 == 0 { 1.0 } else { -1.0 }, "face {face} looks along its axis");
        }
        let size = 8;
        let cube = CubeCapture { size, faces: std::array::from_fn(|face| (0..size * size).map(|i| [face as f32, (i % size) as f32, (i / size) as f32, 1.0]).collect()) };
        for face in 0..6 {
            for y in 0..size {
                for x in 0..size {
                    let got = cube.sample(face_texel_dir(face, size, x, y));
                    assert!(close3(got, [face as f32, x as f32, y as f32], 1e-3), "face {face} ({x}, {y}): {got:?}");
                }
            }
        }
        let source = |d: [f32; 3]| [0.5 + 0.5 * d[0], 0.5 + 0.5 * d[1], 0.5 + 0.5 * d[2]];
        let cube = capture(64, source);
        for i in 0..400 {
            let d = equirect_uv_to_dir([((i * 37) % 400) as f32 / 400.0 + 0.001, ((i * 13) % 199) as f32 / 199.0 + 0.002]);
            assert!(close3(cube.sample(d), source(d), 0.01), "{d:?}: {:?} vs {:?}", cube.sample(d), source(d));
        }
    }

    fn level_texels(probe: &OctProbe, k: usize) -> Vec<[f32; 4]> {
        let (n, o) = (LOCAL_PROBE_LEVEL_SIZES[k], LOCAL_PROBE_LEVEL_ORIGINS[k]);
        (0..n * n).map(|i| probe.data[(o[1] + 1 + i / n) * LOCAL_PROBE_SLOT_W + o[0] + 1 + i % n]).collect()
    }

    #[test]
    fn the_probe_prefilter_keeps_energy_and_smooths_with_roughness() {
        let flat = prefilter_octahedral_probe(&|_| [0.25, 0.5, 2.0], 16);
        for (k, (&n, o)) in LOCAL_PROBE_LEVEL_SIZES.iter().zip(LOCAL_PROBE_LEVEL_ORIGINS).enumerate() {
            for y in 0..n + 2 {
                for x in 0..n + 2 {
                    let c = flat.data[(o[1] + y) * LOCAL_PROBE_SLOT_W + o[0] + x];
                    assert!(close3([c[0], c[1], c[2]], [0.25, 0.5, 2.0], 2e-4) && c[3] == 1.0, "level {k} ({x}, {y}): {c:?}");
                }
            }
        }
        let sky = |d: [f32; 3]| if d[1] > 0.0 { [1.0; 3] } else { [0.0; 3] };
        let t = std::time::Instant::now();
        let probe = prefilter_octahedral_probe(&sky, 64);
        eprintln!("local probe prefilter, 64 samples: {:?}", t.elapsed());
        let stats = |k: usize| {
            let texels = level_texels(&probe, k);
            let mean = texels.iter().map(|c| c[0]).sum::<f32>() / texels.len() as f32;
            (mean, texels.iter().map(|c| (c[0] - mean).powi(2)).sum::<f32>() / texels.len() as f32)
        };
        let (m0, v0) = stats(0);
        assert!((m0 - 0.5).abs() < 1e-6 && (v0 - 0.25).abs() < 1e-6, "level 0 is the source: half sky, half ground ({m0}, {v0})");
        let mut prev = v0;
        for k in 1..LOCAL_PROBE_LEVELS {
            let (m, v) = stats(k);
            assert!((m - m0).abs() < 0.03, "level {k} keeps the mean: {m} vs {m0}");
            assert!(v < prev, "level {k} is flatter than level {}: {v} vs {prev}", k - 1);
            prev = v;
        }
        assert!(prev < v0 * 0.5, "the roughest level is much flatter: {prev} vs {v0}");
        let fetch = |x: usize, y: usize| probe.data[y * LOCAL_PROBE_SLOT_W + x];
        for k in 0..LOCAL_PROBE_LEVELS {
            let read = |d| oct_level_bilinear(&fetch, LOCAL_PROBE_LEVEL_ORIGINS[k], LOCAL_PROBE_LEVEL_SIZES[k], oct_encode(d))[0];
            assert!(read([0.0, 1.0, 0.0]) > 0.75 && read([0.0, -1.0, 0.0]) < 0.25, "level {k}: the sky is up");
        }
        assert_eq!(probe, prefilter_octahedral_probe(&sky, 64), "the same source gives the same bits");
    }

    /// A 256-wide lane texture whose atlas texels all differ, and probes whose
    /// texels name their probe and slot position.
    fn wide_lane_texture() -> IblTexture {
        let atlas = EnvAtlas { width: 256, height: 8, levels: 2, key_levels: 0, level_height: 4, data: (0..256 * 8).map(|i| [i as f32, 1.0, 2.0, 1.0]).collect() };
        pack_ibl(&atlas, &[[0.5; 3]; 9], 1.5, 30.0)
    }

    fn tagged_probe(id: usize) -> OctProbe {
        OctProbe { data: (0..LOCAL_PROBE_SLOT_W * LOCAL_PROBE_SLOT_H).map(|i| [id as f32, (i % LOCAL_PROBE_SLOT_W) as f32, (i / LOCAL_PROBE_SLOT_W) as f32, 1.0]).collect() }
    }

    fn record(i: usize) -> LocalProbeRecord {
        let f = i as f32;
        LocalProbeRecord { pos: [f, f + 0.5, -f], blend_margin: 0.25, box_min: [f - 2.0, -1.0, -3.0], flags: 1.0, box_max: [f + 2.0, 3.0, 3.0], gain: 1.0 + f }
    }

    #[test]
    fn local_probes_pack_below_the_atlas() {
        let before = wide_lane_texture();
        let probes: Vec<OctProbe> = (0..30).map(tagged_probe).collect();
        let list = |n: usize| (0..n).map(|i| (record(i), &probes[i])).collect::<Vec<_>>();
        let mut t = before.clone();
        assert_eq!(pack_local_probes(&mut t, &list(3)), 3);
        let y0 = before.height;
        assert_eq!((t.width, t.height), (256, y0 + 2 * LOCAL_PROBE_SLOT_H), "two to a band");
        assert_eq!(t.texel(LOCAL_PROBE_META_TEXEL, 0), [3.0, y0 as f32, 128.0, 68.0]);
        for i in 0..3 {
            let (r, at) = (record(i), LOCAL_PROBE_RECORD_TEXEL + 3 * i);
            assert_eq!(t.texel(at, 0), [r.pos[0], r.pos[1], r.pos[2], r.blend_margin]);
            assert_eq!(t.texel(at + 1, 0), [r.box_min[0], r.box_min[1], r.box_min[2], r.flags]);
            assert_eq!(t.texel(at + 2, 0), [r.box_max[0], r.box_max[1], r.box_max[2], r.gain]);
        }
        for (i, (sx, sy)) in [(0, y0), (128, y0), (0, y0 + 68)].into_iter().enumerate() {
            for (y, x) in [(0, 0), (5, 77), (67, 127), (33, 66)] {
                assert_eq!(t.texel(sx + x, sy + y), [i as f32, x as f32, y as f32, 1.0], "probe {i} texel ({x}, {y})");
            }
        }
        assert_eq!(t.texel(128, y0 + 68), [0.0; 4], "the band's free slot stays empty");
        // Meta texels 0..9, the rest of the meta row past the records, and the atlas rows are untouched.
        let row = t.width * 4;
        assert_eq!(&t.data[..LOCAL_PROBE_META_TEXEL * 4], &before.data[..LOCAL_PROBE_META_TEXEL * 4]);
        assert_eq!(&t.data[(LOCAL_PROBE_RECORD_TEXEL + 3 * 3) * 4..y0 * row], &before.data[(LOCAL_PROBE_RECORD_TEXEL + 3 * 3) * 4..]);
        // Repacking replaces the probes; packing none restores the texture.
        assert_eq!(pack_local_probes(&mut t, &list(1)), 1);
        assert_eq!(t.height, y0 + 68);
        assert_eq!(t.texel(LOCAL_PROBE_RECORD_TEXEL + 3, 0), [0.0; 4], "the dropped probes' records are cleared");
        assert_eq!(pack_local_probes(&mut t, &[]), 0);
        assert_eq!(t, before);
        // More than the texture holds packs the first MAX_LOCAL_PROBES.
        assert_eq!(pack_local_probes(&mut t, &list(30)), MAX_LOCAL_PROBES);
        assert_eq!(t.height, y0 + MAX_LOCAL_PROBES / 2 * 68);
        assert_eq!(t.texel(LOCAL_PROBE_META_TEXEL, 0)[0], MAX_LOCAL_PROBES as f32);
        assert_eq!(t.texel(128, y0 + 11 * 68 + 9), [23.0, 0.0, 9.0, 1.0]);
        // A texture narrower than a slot packs none and stays as it was.
        let atlas = EnvAtlas { width: 64, height: 32, levels: 1, key_levels: 0, level_height: 32, data: vec![[1.0; 4]; 64 * 32] };
        let narrow = pack_ibl(&atlas, &[[0.5; 3]; 9], 1.0, 0.0);
        let mut t = narrow.clone();
        assert_eq!(pack_local_probes(&mut t, &list(2)), 0);
        assert_eq!(t, narrow);
        // A non-finite gain or margin packs as zero.
        let mut t = before.clone();
        let bad = LocalProbeRecord { gain: f32::NAN, blend_margin: f32::INFINITY, ..record(0) };
        pack_local_probes(&mut t, &[(bad, &probes[0])]);
        assert_eq!((t.texel(LOCAL_PROBE_RECORD_TEXEL, 0)[3], t.texel(LOCAL_PROBE_RECORD_TEXEL + 2, 0)[3]), (0.0, 0.0));
    }

    #[test]
    fn the_sampler_reads_each_probe_from_its_slot() {
        let probes: Vec<OctProbe> = (0..3).map(tagged_probe).collect();
        let mut t = wide_lane_texture();
        pack_local_probes(&mut t, &(0..3).map(|i| (record(i), &probes[i])).collect::<Vec<_>>());
        for i in 0..3 {
            for k in 0..LOCAL_PROBE_LEVELS {
                let (n, o) = (LOCAL_PROBE_LEVEL_SIZES[k], LOCAL_PROBE_LEVEL_ORIGINS[k]);
                for (x, y) in [(0, 0), (n - 1, 0), (n / 2, n / 3), (n - 1, n - 1)] {
                    let dir = oct_decode([(x as f32 + 0.5) / n as f32, (y as f32 + 0.5) / n as f32]);
                    let got = sample_local_probe(&t, i, dir, k as f32 / 3.0);
                    let want = [i as f32, (o[0] + 1 + x) as f32, (o[1] + 1 + y) as f32];
                    assert!(close3(got, want, 2e-3), "probe {i} level {k} ({x}, {y}): {got:?} vs {want:?}");
                }
            }
        }
        assert_eq!(sample_local_probe(&t, 3, [0.0, 1.0, 0.0], 0.0), [0.0; 3], "no probe 3");
    }

    #[test]
    fn box_projection_follows_the_room() {
        let (lo, hi, centre) = ([-2.0, 0.0, -3.0], [2.0, 3.0, 3.0], [0.0, 1.5, 0.0]);
        for r in [[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], normalize_or_up([1.0, -1.0, 2.0]), normalize_or_up([-0.3, 0.8, -0.5])] {
            let d = box_project(centre, r, lo, hi, centre);
            assert!(close3(d, r, 1e-5), "from the probe the reflection is unchanged: {r:?} -> {d:?}");
        }
        let wp = [1.0, 1.0, 0.5];
        let r = normalize_or_up([1.0, 0.5, 0.0]);
        let t = (hi[0] - wp[0]) / r[0];
        let hit = [0, 1, 2].map(|k| wp[k] + r[k] * t);
        assert!((hit[0] - 2.0).abs() < 1e-6 && hit[1] < hi[1], "the ray leaves through the +x wall");
        let want = normalize_or_up([0, 1, 2].map(|k| hit[k] - centre[k]));
        let got = box_project(wp, r, lo, hi, centre);
        assert!(close3(got, want, 1e-4), "the probe looks at the wall hit: {got:?} vs {want:?}");
        for r in [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0], [-1.0, 0.0, 0.0]] {
            let got = box_project(wp, r, lo, hi, centre);
            assert!(got.iter().all(|v| v.is_finite()), "axis-parallel {r:?}: {got:?}");
            let t = (0..3).filter(|&k| r[k] != 0.0).map(|k| ((if r[k] > 0.0 { hi[k] } else { lo[k] }) - wp[k]) / r[k]).fold(f32::MAX, f32::min);
            let want = normalize_or_up([0, 1, 2].map(|k| wp[k] + r[k] * t - centre[k]));
            assert!(close3(got, want, 1e-4), "axis-parallel {r:?}: {got:?} vs {want:?}");
        }
    }

    #[test]
    fn probe_weights_blend_in_from_the_walls() {
        let (lo, hi, margin) = ([-1.0; 3], [1.0; 3], 0.25);
        let w = |p| local_probe_weight(p, lo, hi, margin);
        assert_eq!(w([0.0; 3]), 1.0, "deep inside");
        assert_eq!(w([1.0, 0.0, 0.0]), 0.0, "at a wall");
        assert_eq!(w([1.5, 0.0, 0.0]), 0.0, "outside");
        assert_eq!(w([0.0, -1.2, 0.0]), 0.0, "outside");
        assert_eq!(w([0.0, 0.0, 0.875]), 0.5, "half way through the margin");
        let mut prev = 0.0;
        for i in 0..=40 {
            let now = w([1.0 - i as f32 * 0.01, 0.0, 0.0]);
            assert!(now >= prev && now - prev < 0.07, "step {i}: {prev} -> {now}");
            prev = now;
        }
        assert_eq!(prev, 1.0);
        assert_eq!(local_probe_weight([0.5; 3], lo, hi, 0.0), 1.0, "no margin is a hard edge, not a division by zero");
    }

    /// `local_probe_lookup` (the shader's mirror) over two constant probes:
    /// overlapping weights normalize, a partial weight leaves the rest to the
    /// map, and no probes or no active ones give nothing.
    #[test]
    fn the_lookup_blends_local_probes_over_the_map() {
        let solid = |c: [f32; 3]| OctProbe { data: vec![[c[0], c[1], c[2], 1.0]; LOCAL_PROBE_SLOT_W * LOCAL_PROBE_SLOT_H] };
        let (red, green) = (solid([1.0, 0.0, 0.0]), solid([0.0, 1.0, 0.0]));
        let a = LocalProbeRecord { pos: [0.0; 3], blend_margin: 0.5, box_min: [-2.0; 3], flags: 0.0, box_max: [2.0; 3], gain: 2.0 };
        let b = LocalProbeRecord { pos: [2.0, 0.0, 0.0], blend_margin: 0.5, box_min: [0.0, -2.0, -2.0], flags: 0.0, box_max: [4.0, 2.0, 2.0], gain: 1.0 };
        let map_only = wide_lane_texture();
        let mut t = map_only.clone();
        assert_eq!(pack_local_probes(&mut t, &[(a, &red), (b, &green)]), 2);
        let r = normalize_or_up([0.3, 0.4, -0.5]);
        let both = [0.0, 1.0, -1.0, -1.0];
        let got = local_probe_lookup(&t, [1.0, 0.0, 0.0], r, 0.4, both);
        assert!(close3([got[0], got[1], got[2]], [1.0, 0.5, 0.0], 1e-5) && got[3] == 1.0, "two full weights normalize: {got:?}");
        let got = local_probe_lookup(&t, [-1.0, 0.0, 0.0], r, 0.9, both);
        assert!(close3([got[0], got[1], got[2]], [2.0, 0.0, 0.0], 1e-5) && got[3] == 1.0, "one probe at full weight, with its gain: {got:?}");
        // At 0.4329 of the margin in from a wall, smoothstep gives 0.4.
        let wp = [-2.0 + 0.4329 * 0.5, 0.0, 0.0];
        let w = local_probe_weight(wp, a.box_min, a.box_max, a.blend_margin);
        assert!((w - 0.4).abs() < 1e-3, "{w}");
        let got = local_probe_lookup(&t, wp, r, 0.2, both);
        assert!(close3([got[0], got[1], got[2]], [2.0 * w, 0.0, 0.0], 1e-5) && got[3] == w, "partial weight: {got:?}");
        assert!((1.0 - got[3] - 0.6).abs() < 1e-3, "0.6 is left to the global map");
        assert_eq!(local_probe_lookup(&t, [1.0, 0.0, 0.0], r, 0.4, [-1.0; 4]), [0.0; 4], "no active probes");
        assert_eq!(local_probe_lookup(&t, [1.0, 0.0, 0.0], r, 0.4, [2.0, 7.0, -1.0, -1.0]), [0.0; 4], "indices past the count are skipped");
        let got = local_probe_lookup(&t, [1.0, 0.0, 0.0], r, 0.4, [-1.0, 5.0, 1.0, -1.0]);
        assert!(close3([got[0], got[1], got[2]], [0.0, 1.0, 0.0], 1e-5) && got[3] == 1.0, "any slot of active names a probe: {got:?}");
        assert_eq!(local_probe_lookup(&map_only, [1.0, 0.0, 0.0], r, 0.4, both), [0.0; 4], "a texture without local probes");
        assert_eq!(local_probe_lookup(&t, [9.0, 0.0, 0.0], r, 0.4, both), [0.0; 4], "outside every box");
    }
}
