//! The boot sky is drawn before the first GPU submission. All coordinates in the
//! disk are relative to its centre, with 1024 units along the short axis.
use super::{mix, pack_pixel, unpack_pixel, PixelFormat, SplashLayout, COLOR_BG};

fn hash(mut v: u32) -> u32 {
    v ^= v >> 16;
    v = v.wrapping_mul(0x7feb_352d);
    v ^= v >> 15;
    v = v.wrapping_mul(0x846c_a68b);
    v ^ (v >> 16)
}

// One turn in 4096 steps. A parabolic arc with a correction near the zeroes.
fn wave(phase: i32) -> i32 {
    let x = (phase & 4095) - 2048;
    let v = x * (2048 - x.abs()) / 1024;
    v * (794 + 230 * v.abs() / 1024) / 1024
}

fn noise(x: i32, y: i32, shift: u32) -> i32 {
    let cell = |x: i32, y: i32| (hash((x as u32).wrapping_mul(17389) ^ y as u32) >> 24) as i32;
    let fraction = |v: i32| (v & ((1 << shift) - 1)) * 256 >> shift;
    let (u, v) = (fraction(x), fraction(y));
    let (i, j) = (x >> shift, y >> shift);
    let row = |j| cell(i, j) * (256 - u) + cell(i + 1, j) * u;
    (row(j) * (256 - v) + row(j + 1) * v) >> 16
}

struct Sky {
    scale: i32,
    cx: i32,
    cy: i32,
    eclipse: i32,
}

impl Sky {
    fn new(l: &SplashLayout) -> Self {
        let scale = l.height.min(l.width.saturating_mul(3) / 4) as i32;
        let cy = (l.logo_y + l.logo_h / 2) as i32;
        Self {
            scale,
            cx: (l.width / 2) as i32,
            cy,
            eclipse: (l.logo_h * 1120 / scale as u32) as i32,
        }
    }

    fn shade(&self, x: i32, y: i32) -> [u8; 3] {
        let x = (x - self.cx) * 1024 / self.scale;
        let y = (y - self.cy) * 1024 / self.scale;
        if x.abs() > 1250 || y.abs() > 760 { return COLOR_BG; }
        let d = (x * x + y * y).isqrt();
        if d < self.eclipse { return COLOR_BG; }

        // Tilt the disk into the picture plane. Warp the arm coordinates with
        // four octaves of dust, keeping the outer reaches cool and the rim hot.
        let u = x - y / 3;
        let v = (y + x / 3) * 2;
        let r = (u * u + v * v).isqrt().max(1);
        let dust = (noise(u, v, 6) * 5 + noise(u, v, 4) * 3 + noise(u, v, 3) * 2 + noise(u, v, 2)) / 11;
        let phase = 3350 - 4800 * r / (r + 520) + (dust - 128) * 2;
        let lane = (wave(phase) * u + wave(phase + 1024) * v).abs() / r;
        let arm = 110000 / (300 + lane * lane / 45);
        let cloud = (dust - 44).max(0);
        let fade = (1160 - r).clamp(0, 900);
        let light = (arm + 32) * cloud * fade / 150000;
        let rim = d - self.eclipse;
        let glow = 520000 / (2600 + rim * rim);
        let hot = (530 - r).clamp(0, 320);
        let warmth = light * hot / 320;
        let blue = light - warmth;
        let halo = glow * (320 + cloud + 18000 / (100 + (y + x / 3).abs())) / 512;
        let visibility = (rim * 8).min(256);
        let rgb = [halo + warmth + blue / 3, halo / 3 + warmth / 2 + blue * 3 / 4, halo / 3 + warmth * 2 / 3 + blue * 3 / 2 + light / 3];
        core::array::from_fn(|i| (i32::from(COLOR_BG[i]) + rgb[i] * visibility / 256).min(255) as u8)
    }
}

fn add(fmt: PixelFormat, pixel: &mut u32, tint: [u8; 3], light: u32) {
    let bg = unpack_pixel(fmt, *pixel);
    *pixel = pack_pixel(fmt, core::array::from_fn(|i| {
        bg[i].saturating_add((u32::from(tint[i]) * light / 256).min(255) as u8)
    }));
}

const ICE: [u8; 3] = [135, 192, 255];
const GOLD: [u8; 3] = [255, 164, 96];

/// HDMI can show the sky long before the GPU is ready for the mark. Fill its
/// shadow with ambient starlight. Repaint the same sparse pixels as it rises,
/// leaving the original dark seams intact at full brightness.
pub(super) fn first_light(fb: &mut [u32], stride: usize, fmt: PixelFormat, l: &SplashLayout, reveal: u16) {
    if l.width < 160 || l.height < 120 { return; }
    let sky = Sky::new(l);
    let radius = l.logo_h as i32;
    let fade = 1000 - u32::from(reveal.min(1000));
    let bg = pack_pixel(fmt, COLOR_BG);
    for i in 1..=l.logo_h * 4 {
        let seed = hash(i);
        let phase = (seed & 4095) as i32;
        let r = radius * (seed >> 24) as i32 / 256;
        let x = sky.cx + wave(phase) * r / 1024;
        let y = sky.cy + wave(phase + 1024) * r / 1024;
        let at = y as usize * stride + x as usize;
        let tint = if seed & 0x3000 == 0 { GOLD } else { ICE };
        let pulse = (wave(phase + i32::from(reveal) * 4) + 1280) as u32;
        let power = (48 + (seed >> 16 & 127) + pulse / 16) * fade / 1000;
        let ray = if seed & 0x8000 == 0 { 0 } else { (radius / 84).max(1) as usize };
        for j in 0..=ray {
            for p in [at - j, at + j, at - j * stride, at + j * stride] {
                fb[p] = bg;
                add(fmt, &mut fb[p], tint, power / (1 + 3 * j as u32));
                if j == 0 { break; }
            }
        }
    }
}

pub(super) fn draw(fb: &mut [u32], stride: usize, fmt: PixelFormat, l: &SplashLayout) {
    if l.width < 160 || l.height < 120 { return; }
    let sky = Sky::new(l);
    let (w, h) = (l.width as usize, l.height as usize);
    let step = (sky.scale as usize / 360).max(2).next_power_of_two();
    // Interpolate the nebula in small tiles. Stars and diffraction spikes
    // are always sampled at panel resolution.
    let top = h / 16;
    let bottom = (l.bar_y as usize).min(h - top);
    for y in (top..bottom).step_by(step) {
        let column = |x| [y, y + step].map(|py| sky.shade(x, py as i32));
        let mut a = column(0);
        for x in (0..w).step_by(step) {
            let b = column((x + step) as i32);
            for j in 0..step.min(bottom - y) {
                let from = mix(a[0], a[1], j as u32, step as u32);
                let to = mix(b[0], b[1], j as u32, step as u32);
                let off = (y + j) * stride + x;
                for (i, p) in fb[off..off + step.min(w - x)].iter_mut().enumerate() {
                    let px = x + i;
                    let edge = (px.min(w - 1 - px).min((y + j - top).min(bottom - 1 - y - j)) * 256 / (top * 3)).min(256);
                    let color = mix(from, to, i as u32, step as u32);
                    *p = pack_pixel(fmt, mix(COLOR_BG, color, edge as u32, 256));
                }
            }
            a = b;
        }
    }
    let size = (sky.scale as usize / 720).max(1);
    for seed in 0..(w * h / 26) as u32 {
        let n = hash(seed);
        let x = (u64::from(n) * w as u64 >> 32) as usize;
        let y = (u64::from(hash(n)) * h as u64 >> 32) as usize;
        let dx = x as i32 - sky.cx;
        let dy = y as i32 - sky.cy;
        if x < size * 9 || x + size * 9 >= w || y < top + size * 9 || y + size * 9 >= h - top
            || y + size * 9 >= bottom
            || dx * dx + dy * dy < (sky.eclipse * sky.scale / 1024).pow(2)
        { continue; }
        let roll = hash(n ^ 0x5ef8);
        let tint = if roll & 3 == 0 { GOLD } else { ICE };
        let at = y * stride + x;
        let [red, _, blue] = unpack_pixel(fmt, fb[at]);
        let gain = (u32::from(red) + u32::from(blue)) / 2;
        let edge = ((y - top).min(bottom - y).min(x).min(w - x) * 256 / (top * 2)).min(256) as u32;
        let light = ((roll >> 24) + gain) * (gain + 10) / 180 * edge / 256;
        add(fmt, &mut fb[at], tint, light);
        if roll & 255 < 3 {
            let power = ((roll >> 24) + 52) * edge / 256;
            let radius = if power > 278 { size * 8 } else { size * 2 };
            for sy in y - radius..=y + radius {
                for sx in x - radius..=x + radius {
                    let (u, v) = (sx.abs_diff(x), sy.abs_diff(y));
                    let dist = (u * u + v * v + 4 * u * v) * 8 / (size * size);
                    let dist = if radius == size * 8 && u * v == 0 { dist / 7 } else { dist };
                    add(fmt, &mut fb[sy * stride + sx], tint, power * 5 / (3 + dist as u32));
                }
            }
        }
    }
}

/// A short-lived diffraction spike over the persistent light of an install.
#[cfg(any(test, feature = "alloc"))]
struct Glint {
    at: usize,
    born: u64,
    tint: [u8; 3],
    power: u32,
}

/// A birth on the JIT spiral, projected to fixed-point disk coordinates.
/// One radius is 1024 units. Reinstalls retain the original location.
#[cfg(any(test, feature = "alloc"))]
pub struct InstallStar {
    pub x: i16,
    pub y: i16,
    pub weight: u8,
    pub gold: bool,
}

/// A sparse layer of orbiting embers. Save only touched pixels, including
/// repeats, so overlapping trails unwind exactly in reverse paint order.
#[cfg(any(test, feature = "alloc"))]
#[derive(Default)]
pub struct GalaxyMotion {
    under: alloc::vec::Vec<(usize, u32)>,
    lit: bool,
    sparks: alloc::collections::VecDeque<Glint>,
}

#[cfg(any(test, feature = "alloc"))]
impl GalaxyMotion {
    /// Advance on the same scanout throughout boot. Work is independent of panel
    /// area after the short logo reveal. Never write into the progress footer.
    pub fn advance(&mut self, fb: &mut [u32], info: &super::FramebufferInfo, ms: u64) {
        self.advance_installs(fb, info, ms, core::iter::empty());
    }

    /// The JIT supplies stable positions and log code sizes. The disk retains
    /// the stars at rest, so a frame visits only arrivals and unexpired glints.
    pub fn advance_installs(&mut self, fb: &mut [u32], info: &super::FramebufferInfo, ms: u64,
        installs: impl Iterator<Item = InstallStar>) {
        let Some(fmt) = super::validate(fb, info) else { return };
        let Some(l) = SplashLayout::compute(info.width, info.height) else { return };
        let stride = info.stride_pixels as usize;
        for (i, old) in self.under.drain(..).rev() {
            if let Some(pixel) = fb.get_mut(i) { *pixel = old; }
        }
        if !self.lit {
            let t = ms.min(800) as u16;
            super::reveal_logo(fb, info, super::logo_brightness(t));
            self.lit = t == 800;
        }
        if l.width < 160 || l.height < 120 { return; }
        let sky = Sky::new(&l);
        let ray = (sky.scale / 120).clamp(3, 24);
        for InstallStar { x, y, weight, gold } in installs {
            // Incline the shared face-on galaxy to the boot sky and leave
            // the central logo clear. Tier-ups light the same pixel again.
            let seed = hash((x as u16 as u32) << 16 | y as u16 as u32);
            let u = i32::from(x).clamp(-1100, 1100);
            let v = i32::from(y).clamp(-1100, 1100) / 2;
            let r = (u * u + 4 * v * v).isqrt();
            let dx = (u * 9 + v * 3) / 10;
            let dy = (v * 9 - u * 3) / 10;
            let d = (dx * dx + dy * dy).isqrt().max(1);
            let dist = d.max(sky.eclipse + 14 + (seed & 63) as i32);
            let x = sky.cx + dx * dist / d * sky.scale / 1024;
            let y = sky.cy + dy * dist / d * sky.scale / 1024;
            if x < ray || x + ray >= l.width as i32 || y < ray + l.height as i32 / 16 || y + ray >= l.bar_y as i32 { continue; }
            let at = y as usize * stride + x as usize;
            let tint = if gold || seed & 15 == 1 { GOLD } else { ICE };
            let mass = u32::from(weight.saturating_sub(40).min(72));
            let light = (12 + mass * mass / 36) * 1100u32.saturating_sub(r as u32).max(200) / 720;
            add(fmt, &mut fb[at], tint, light);
            if mass >= 28 || gold {
                for i in [at-1, at+1, at-stride, at+stride] {
                    add(fmt, &mut fb[i], tint, light / 4);
                }
            }
            if mass >= 38 || seed & 31 == 0 || gold {
                self.sparks.push_back(Glint { at, born: ms, tint, power: 64 + mass * 3 });
            }
        }
        while self.sparks.front().is_some_and(|s| ms.saturating_sub(s.born) >= 520) {
            self.sparks.pop_front();
        }
        for spark in &self.sparks {
            let fade = 520 - ms.saturating_sub(spark.born).min(520) as u32;
            let power = spark.power * fade * fade / (520 * 520);
            for j in 0..=ray as usize {
                let light = power / (1 + j as u32 * 2);
                if light < 3 { break; }
                let at = spark.at;
                for i in [at+j, at.saturating_sub(j), at+j*stride, at.saturating_sub(j*stride)] {
                    if let Some(pixel) = fb.get_mut(i) {
                        self.under.push((i, *pixel));
                        add(fmt, pixel, spark.tint, light);
                    }
                    if j == 0 { break; }
                }
            }
        }
        const STARS: u32 = 360;
        const TRAIL: i32 = 9;
        self.under.reserve(STARS as usize * TRAIL as usize * 4);
        for id in 1..=STARS {
            let seed = hash(id);
            let r = sky.eclipse + 12 + ((seed >> 24) as i32).pow(2) / 140;
            let rate = 220000 / (r + 80);
            let phase = (seed & 4095) as i32 + ((ms.wrapping_mul(rate as u64) / 1000) & 4095) as i32;
            let pulse = (wave(phase * 3 + id as i32) + 1152) as u32;
            let tint = if r < sky.eclipse + 65 || seed & 8 == 0 { GOLD } else { ICE };
            for j in 0..TRAIL {
                let angle = phase - j * (1 + rate / 260);
                let u = wave(angle) * r / 1024;
                let v = wave(angle + 1024) * r / 1024;
                let dx = u + v / 4;
                let dy = (v - u / 3) * 2 / 3;
                if dx * dx + dy * dy < (sky.eclipse + 2).pow(2) { continue; }
                let x = sky.cx * 16 + dx * sky.scale / 64;
                let y = sky.cy * 16 + dy * sky.scale / 64;
                if x < 16 || x / 16 + 1 >= l.width as i32 || y / 16 < l.height as i32 / 16
                    || y / 16 + 1 >= l.bar_y as i32 { continue; }
                let at = (y as usize / 16) * stride + x as usize / 16;
                let (fx, fy) = (x as u32 & 15, y as u32 & 15);
                let strength = pulse * (TRAIL - j) as u32 / 44;
                for (offset, weight) in [(0, (16-fx)*(16-fy)), (1, fx*(16-fy)),
                    (stride, (16-fx)*fy), (stride+1, fx*fy)] {
                    let light = strength * weight / 256;
                    if light == 0 { continue; }
                    self.under.push((at + offset, fb[at + offset]));
                    add(fmt, &mut fb[at + offset], tint, light);
                }
            }
        }
    }
}
