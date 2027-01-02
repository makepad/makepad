//! Shared integer Q8 boot artwork for the kernel and resident JIT.
#![forbid(unsafe_code)]

mod galaxy;
#[cfg(any(test, feature = "alloc"))]
pub use galaxy::{GalaxyMotion, InstallStar};

use crate::abi::{FramebufferInfo, PixelFormat};
use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const COLOR_BG: [u8; 3] = [0x03, 0x05, 0x0e];
pub const COLOR_LOGO: [u8; 3] = [0xff, 0x5a, 0x36];
pub const COLOR_TRACK_BG: [u8; 3] = [0x1e, 0x29, 0x2e];
pub const COLOR_TRACK_BORDER: [u8; 3] = [0x2d, 0x3b, 0x42];
pub const COLOR_FILL_LEFT: [u8; 3] = COLOR_LOGO;
pub const COLOR_FILL_RIGHT: [u8; 3] = [0xff, 0xd7, 0xa2];
pub const COLOR_ERR_BORDER: [u8; 3] = [0x7a, 0x28, 0x2a];
pub const COLOR_ERR_LEFT: [u8; 3] = [0xe0, 0x38, 0x38];
pub const COLOR_ERR_RIGHT: [u8; 3] = [0xff, 0x54, 0x48];
pub const COLOR_TEXT_FG: [u8; 3] = [0xb2, 0xc3, 0xe7];
pub const COLOR_TEXT_ERR: [u8; 3] = [0xff, 0x8a, 0x80];

pub const fn pack_pixel(format: PixelFormat, [r, g, b]: [u8; 3]) -> u32 {
    match format {
        PixelFormat::Bgrx8888 => u32::from_le_bytes([b, g, r, 255]),
        PixelFormat::Rgbx8888 => u32::from_le_bytes([r, g, b, 255]),
        PixelFormat::Unknown => 0,
    }
}

pub(crate) const fn unpack_pixel(format: PixelFormat, pixel: u32) -> [u8; 3] {
    let [a, b, c, _] = pixel.to_le_bytes();
    match format {
        PixelFormat::Bgrx8888 => [c, b, a],
        PixelFormat::Rgbx8888 => [a, b, c],
        PixelFormat::Unknown => [0; 3],
    }
}

pub(crate) fn mix(a: [u8; 3], b: [u8; 3], n: u32, total: u32) -> [u8; 3] {
    core::array::from_fn(|i| {
        ((u32::from(a[i]) * (total - n) + u32::from(b[i]) * n + total / 2) / total) as u8
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplashLayout {
    pub width: u32,
    pub height: u32,
    pub logo_x: u32,
    pub logo_y: u32,
    pub logo_w: u32,
    pub logo_h: u32,
    pub bar_x: u32,
    pub bar_y: u32,
    pub bar_w: u32,
    pub bar_h: u32,
    pub text_strip_x: u32,
    pub text_strip_w: u32,
    pub text_y: u32,
    pub text_h: u32,
    pub text_scale: u32,
}

pub(crate) const Q: i64 = 256;
pub(crate) const SAMPLES: [i64; 4] = [32, 96, 160, 224];

fn side_q8(logo_h: u32) -> i64 {
    (i64::from(logo_h) * (Q / 2) * 1_154_701 + 500_000) / 1_000_000
}

impl SplashLayout {
    pub fn compute(width: u32, height: u32) -> Option<Self> {
        if width < 32 || height < 32 {
            return None;
        }
        let scale = u64::from(height).min(u64::from(width) * 3 / 4);
        let logo_h = (scale * 14 / 100).clamp(24, 520) as u32;
        let logo_w = ((3 * side_q8(logo_h) + Q / 2) / Q) as u32;
        let bar_w = (logo_w * 174 / 100).min(width - 32).max(24);
        let bar_h = (scale * 6 / 1000).clamp(6, 18) as u32 & !1;
        let text_scale = ((scale + 250) / 600).clamp(1, 4) as u32;
        let text_h = 16 * text_scale;
        let gap = (scale * 7 / 100).clamp(6, 120) as u32;
        let text_gap = (scale * 3 / 100).clamp(4, 56) as u32;
        let logo_y = (u64::from(height) * 45 / 100) as u32 - logo_h / 2;
        let bar_y = (height.saturating_sub(bar_h + text_gap + text_h + height / 10))
            .max(logo_y + logo_h + gap);
        let margin = (width / 16).min(32);
        Some(Self {
            width,
            height,
            logo_x: width.saturating_sub(logo_w) / 2,
            logo_y,
            logo_w,
            logo_h,
            bar_x: (width - bar_w) / 2,
            bar_y,
            bar_w,
            bar_h,
            text_strip_x: margin,
            text_strip_w: width - 2 * margin,
            text_y: bar_y + bar_h + text_gap,
            text_h,
            text_scale,
        })
    }
}

fn validate(fb: &[u32], info: &FramebufferInfo) -> Option<PixelFormat> {
    let fmt = PixelFormat::from_u32(info.format);
    let len = (info.stride_pixels as usize).checked_mul(info.height as usize)?;
    (info.present != 0
        && info.bpp == 32
        && fmt != PixelFormat::Unknown
        && info.width != 0
        && info.height != 0
        && info.stride_pixels >= info.width
        && fb.len() >= len
        && (info.size == 0 || info.size / 4 >= len as u64))
        .then_some(fmt)
}

pub fn draw_full(
    fb: &mut [u32],
    info: &FramebufferInfo,
    permille: u16,
    status: &str,
    is_error: bool,
) {
    if draw_sky(fb, info) {
        reveal_logo(fb, info, 1000);
        update_bar(fb, info, permille, status, is_error);
    }
}

/// First light on panels that can scan out while the GPU is still starting.
pub fn draw_sky(fb: &mut [u32], info: &FramebufferInfo) -> bool {
    let Some(fmt) = validate(fb, info) else { return false };
    let stride = info.stride_pixels as usize;
    for row in fb.chunks_exact_mut(stride).take(info.height as usize) {
        row[..info.width as usize].fill(pack_pixel(fmt, COLOR_BG));
    }
    if let Some(layout) = SplashLayout::compute(info.width, info.height) {
        galaxy::draw(fb, stride, fmt, &layout);
        galaxy::first_light(fb, stride, fmt, &layout, 0);
    }
    true
}

/// The GPU and the subsequent JIT animation start at the same light level.
pub const fn logo_brightness(ms: u16) -> u16 {
    let remaining = 800u16.saturating_sub(ms) as u32;
    1000 - (remaining * remaining).div_ceil(800) as u16
}

/// Illuminate the six facets over the central shadow, in thousandths.
pub fn reveal_logo(fb: &mut [u32], info: &FramebufferInfo, brightness: u16) {
    let Some(fmt) = validate(fb, info) else { return };
    if let Some(layout) = SplashLayout::compute(info.width, info.height) {
        galaxy::first_light(fb, info.stride_pixels as usize, fmt, &layout, brightness);
        let color = mix(COLOR_BG, COLOR_LOGO, u32::from(brightness.min(1000)), 1000);
        draw_logo(fb, info.stride_pixels as usize, fmt, &layout, color);
    }
}

pub fn update_bar(
    fb: &mut [u32],
    info: &FramebufferInfo,
    permille: u16,
    status: &str,
    is_error: bool,
) {
    let Some(fmt) = validate(fb, info) else {
        return;
    };
    if let Some(layout) = SplashLayout::compute(info.width, info.height) {
        draw_bar(
            fb,
            info.stride_pixels as usize,
            fmt,
            &layout,
            permille,
            is_error,
            None,
        );
        draw_text(
            fb,
            info.stride_pixels as usize,
            fmt,
            &layout,
            status,
            is_error,
        );
    }
}

// Evaluate the three clockwise edge equations in triangle-local coordinates.
struct Edge {
    a: i64,
    b: i64,
    c: i64,
    min: i64,
    max: i64,
}

impl Edge {
    fn new((x, y): (i64, i64), (u, v): (i64, i64)) -> Self {
        let (a, b) = (y - v, u - x);
        Self {
            a,
            b,
            c: -a * x - b * y,
            min: (a.min(0) + b.min(0)) * Q,
            max: (a.max(0) + b.max(0)) * Q,
        }
    }
}

fn draw_logo(fb: &mut [u32], stride: usize, fmt: PixelFormat, l: &SplashLayout, color: [u8; 3]) {
    let h = i64::from(l.logo_h) * Q / 2;
    let s = side_q8(l.logo_h);
    let ox = (i64::from(l.width) * Q - 3 * s) / 2;
    let shrink = h - 3 * (h * 22 / 1000).max(192);
    let colors: [u32; 17] =
        core::array::from_fn(|i| pack_pixel(fmt, mix(COLOR_BG, color, i as u32, 16)));

    // Rasterize each left-hand triangle and reflect its coverage for the matching right one.
    for tri in [
        [(s, 0), (s + s / 2, h), (s / 2, h)],
        [(s / 2, h), (s, 2 * h), (0, 2 * h)],
        [(s / 2, h), (s + s / 2, h), (s, 2 * h)],
    ] {
        let inset = |v, sum| (sum * h + (3 * v - sum) * shrink + 3 * h / 2) / (3 * h);
        let sx = tri[0].0 + tri[1].0 + tri[2].0;
        let sy = tri[0].1 + tri[1].1 + tri[2].1;
        let p = tri.map(|(x, y)| (inset(x, sx), inset(y, sy)));
        let edges = [
            Edge::new(p[0], p[1]),
            Edge::new(p[1], p[2]),
            Edge::new(p[2], p[0]),
        ];
        let xs = p.map(|v| (v.0 + ox).div_euclid(Q));
        let ys = p.map(|v| v.1 / Q);
        let xmin = xs[0].min(xs[1]).min(xs[2]).max(0);
        let xmax = xs[0].max(xs[1]).max(xs[2]).min(i64::from(l.width) - 1);
        for y in ys[0].min(ys[1]).min(ys[2])..=ys[0].max(ys[1]).max(ys[2]) {
            let at = (l.logo_y as usize + y as usize) * stride;
            let row = &mut fb[at..at + l.width as usize];
            let mut e = edges
                .each_ref()
                .map(|edge| edge.a * (xmin * Q - ox) + edge.b * y * Q + edge.c);
            for x in xmin..=xmax {
                let coverage = if (0..3).any(|i| e[i] + edges[i].max < 0) {
                    0
                } else if (0..3).all(|i| e[i] + edges[i].min >= 0) {
                    16
                } else {
                    let mut n = 0;
                    for dy in SAMPLES {
                        for dx in SAMPLES {
                            n += usize::from(
                                (0..3).all(|i| e[i] + edges[i].a * dx + edges[i].b * dy >= 0),
                            );
                        }
                    }
                    n
                };
                if coverage != 0 {
                    row[x as usize] = colors[coverage];
                    row[l.width as usize - 1 - x as usize] = colors[coverage];
                }
                for i in 0..3 {
                    e[i] += edges[i].a * Q;
                }
            }
        }
    }
}

// Coverage of a horizontal capsule. Straight spans take no subpixel samples.
pub(crate) fn capsule(x: i64, y: i64, left: i64, right: i64, cy: i64, r: i64) -> u32 {
    if x >= left && x + Q <= right {
        return if y >= cy - r && y + Q <= cy + r {
            16
        } else {
            0
        };
    }
    if x + Q <= left - r || x >= right + r || y + Q <= cy - r || y >= cy + r {
        return 0;
    }
    let mut n = 0;
    for dx in SAMPLES {
        let sx = x + dx;
        let d = sx - sx.clamp(left, right);
        for dy in SAMPLES {
            let v = y + dy - cy;
            n += u32::from(d * d + v * v <= r * r);
        }
    }
    n
}

/// The highlight that sweeps the fill while the bar animates: one pass from its left end to its
/// right in `GLINT_MS`, a `GLINT_PARTS`th of the bar wide, at most `GLINT_PEAK` 256ths white.
const GLINT_MS: u64 = 1600;
const GLINT_PARTS: i64 = 7;
const GLINT_PEAK: i64 = 88;
const COLOR_GLINT: [u8; 3] = [0xff, 0xf4, 0xe6];

/// Where the sweep's centre is at `ms`, in Q8 bar pixels from the bar's left end: it starts and
/// ends just outside the fill, so it enters and leaves it softly.
fn glint_at(l: &SplashLayout, permille: u16, ms: u64) -> i64 {
    let w = i64::from(l.bar_w) * Q;
    let fill_w = (w - 2 * Q) * i64::from(permille.min(1000)) / 1000;
    let half = (w / GLINT_PARTS / 2).max(Q);
    let t = (ms % GLINT_MS) as i64;
    -half + (fill_w + 2 * half) * t / GLINT_MS as i64
}

fn draw_bar(
    fb: &mut [u32],
    stride: usize,
    fmt: PixelFormat,
    l: &SplashLayout,
    permille: u16,
    error: bool,
    glint: Option<i64>,
) {
    let (border, left, right) = if error {
        (COLOR_ERR_BORDER, COLOR_ERR_LEFT, COLOR_ERR_RIGHT)
    } else {
        (COLOR_TRACK_BORDER, COLOR_FILL_LEFT, COLOR_FILL_RIGHT)
    };
    let w = i64::from(l.bar_w) * Q;
    let r = i64::from(l.bar_h) * Q / 2;
    let inner = r - Q;
    let fill_w = ((w - 2 * Q) * i64::from(permille.min(1000)) / 1000).max(2 * inner);
    let fill_end = Q + fill_w - inner;
    let half = (w / GLINT_PARTS / 2).max(Q);
    // The sweep's share of white at a pixel's centre: `(1 - (d / half)^2)^2`, flat at its peak
    // and zero from `half` on.
    let shine = |x: i64| match glint {
        Some(at) if (x + Q / 2 - at).abs() < half => {
            let d = x + Q / 2 - at;
            let e = half * half - d * d;
            GLINT_PEAK * e / (half * half) * e / (half * half)
        }
        _ => 0,
    };
    for py in 0..l.bar_h.min(l.height.saturating_sub(l.bar_y)) {
        let at = (l.bar_y + py) as usize * stride + l.bar_x as usize;
        for (px, pixel) in fb[at..at + l.bar_w as usize].iter_mut().enumerate() {
            let (x, y) = (px as i64 * Q, i64::from(py) * Q);
            let outer = capsule(x, y, r, w - r, r, r);
            let cavity = capsule(x, y, r, w - r, r, inner);
            let fill = if permille == 0 {
                0
            } else {
                capsule(x, y, r, fill_end, r, inner)
            };
            let rgb = match (outer, cavity, fill) {
                (0, _, _) => COLOR_BG,
                (16, 0, _) => border,
                (_, 16, 0) => COLOR_TRACK_BG,
                _ => {
                    let color = mix(left, right, px as u32, l.bar_w - 1);
                    let lit = shine(x);
                    let color = if lit == 0 { color } else { mix(color, COLOR_GLINT, lit as u32, 256) };
                    if fill == 16 {
                        color
                    } else {
                        core::array::from_fn(|i| {
                            ((u32::from(COLOR_BG[i]) * (16 - outer)
                                + u32::from(border[i]) * (outer - cavity)
                                + u32::from(COLOR_TRACK_BG[i]) * (cavity - fill)
                                + u32::from(color[i]) * fill
                                + 8)
                                / 16) as u8
                        })
                    }
                }
            };
            *pixel = pack_pixel(fmt, rgb);
        }
    }
}

// Source drivers and application JITs use the built-in bitmap font without a build script.
#[cfg(not(any(test, feature = "boot-font")))]
fn draw_text(
    fb: &mut [u32],
    stride: usize,
    fmt: PixelFormat,
    l: &SplashLayout,
    status: &str,
    error: bool,
) {
    use crate::font8x16::{glyph, GLYPH_WIDTH};
    if l.text_y + l.text_h > l.height {
        return;
    }
    let scale = l.text_scale as usize;
    let cell = GLYPH_WIDTH * scale;
    let width = l.text_strip_w as usize;
    let mut buf = [0; 160];
    let capacity = buf.len().min(width / cell);
    let mut len = 0;
    let line = status
        .split(['\r', '\n'])
        .map(str::trim_ascii)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    for ch in line.chars() {
        if len == capacity {
            if len >= 4 {
                buf[len - 3..len].copy_from_slice(b"...");
            }
            break;
        }
        buf[len] = if ch.is_ascii_graphic() {
            ch as u8
        } else {
            b' '
        };
        len += 1;
    }
    let bg = pack_pixel(fmt, COLOR_BG);
    let fg = pack_pixel(fmt, if error { COLOR_TEXT_ERR } else { COLOR_TEXT_FG });
    let x = (width - len * cell) / 2;
    for py in 0..l.text_h as usize {
        let at = (l.text_y as usize + py) * stride + l.text_strip_x as usize;
        let row = &mut fb[at..at + width];
        row[..x].fill(bg);
        let (text, rest) = row[x..].split_at_mut(len * cell);
        for (dst, &ch) in text.chunks_exact_mut(cell).zip(&buf[..len]) {
            let bits = glyph(ch)[py / scale];
            for (col, pixels) in dst.chunks_exact_mut(scale).enumerate() {
                pixels.fill(if bits & (0x80 >> col) != 0 { fg } else { bg });
            }
        }
        rest.fill(bg);
    }
}

#[cfg(any(test, feature = "boot-font"))]
fn draw_text(
    fb: &mut [u32],
    stride: usize,
    fmt: PixelFormat,
    l: &SplashLayout,
    status: &str,
    error: bool,
) {
    if l.text_y + l.text_h > l.height {
        return;
    }
    use makepad_os_boot_font::ATLAS;
    let width = l.text_strip_w as usize;
    let top = l.text_y as usize * stride + l.text_strip_x as usize;
    let height = l.text_h as usize;
    let bg = pack_pixel(fmt, COLOR_BG);
    for y in 0..height {
        let start = top + y * stride;
        fb[start..start + width].fill(bg);
    }
    let ink = if error { COLOR_TEXT_ERR } else { COLOR_TEXT_FG };
    let palette: [u32; 16] = core::array::from_fn(|i| pack_pixel(fmt, mix(COLOR_BG, ink, i as u32, 15)));
    let metrics = |ch: u8| {
        let slot = (95 * (l.text_scale as usize - 1) + usize::from(ch - b' ')) * 4;
        let entry = u32::from_le_bytes(ATLAS[slot..slot + 4].try_into().unwrap()) as usize;
        (entry & 255, entry >> 8)
    };
    let line = status.lines().map(str::trim_ascii).find(|s| !s.is_empty()).unwrap_or("");
    let chars = line.chars().take_while(|&ch| ch != '\r').map(|ch| if ch.is_ascii_graphic() { ch as u8 } else { b' ' });
    let avail = width.saturating_sub(4);
    let mut used = 0;
    let mut count = 0;
    let mut dots = 0;
    for ch in chars.clone() {
        let next = used + metrics(ch).0;
        if next > avail {
            dots = 3.min(avail / metrics(b'.').0);
            used = dots * metrics(b'.').0;
            count = 0;
            for ch in chars.clone() {
                let advance = metrics(ch).0;
                if used + advance > avail { break; }
                used += advance;
                count += 1;
            }
            break;
        }
        used = next;
        count += 1;
    }
    let mut x = (width - used) / 2;
    for ch in chars.take(count).chain(core::iter::repeat_n(b'.', dots)) {
        let (advance, offset) = metrics(ch);
        let pitch = advance + 4;
        for y in 0..height {
            let start = top + y * stride + x - 2;
            for (col, dst) in fb[start..start + pitch].iter_mut().enumerate() {
                let i = y * pitch + col;
                let coverage = (ATLAS[offset + i / 2] >> ((i & 1) * 4)) & 15;
                if coverage != 0 { *dst = palette[coverage as usize]; }
            }
        }
        x += advance;
    }
}

/// One scale for the kernel splash and the app boot, warm and cold, in proportion to a warm
/// boot's measured time: the kernel's image load up to `RUNTIME`, the resident's bring-up and
/// code link up to `PRELINK`, the startup pack up to `APP_MAIN`, and the app's own startup (GPU,
/// shaders, fonts, pages) up to `FIRST_SUBMIT`. Only reaching the next milestone can take the bar
/// out of the current band, and only the first frame on screen fills it.
pub mod milestone {
    /// The kernel mapped the JIT image: its own splash ends here.
    pub const RUNTIME: u16 = 250;
    /// First-time setup resolves the package graph (up to `LOAD`).
    pub const RESOLVE: u16 = 260;
    /// A warm boot reads its machine code; first-time setup parses the sources (up to `PRELINK`).
    pub const LOAD: u16 = 280;
    /// A warm boot without a code snapshot restores its compiler front end.
    pub const FRONT: u16 = 330;
    /// The startup image is prelinked.
    pub const PRELINK: u16 = 400;
    /// The app's main thread was started: it streams the startup pack (up to `APP_MAIN`).
    pub const LAUNCH: u16 = 410;
    /// The app's main runs.
    pub const APP_MAIN: u16 = 650;
    /// The app reached its GPU.
    pub const GPU_OPEN: u16 = 700;
    /// The app's first frame went to the GPU.
    pub const FIRST_SUBMIT: u16 = 990;
    /// The app's first frame is on screen.
    pub const READY: u16 = 1000;
}

/// `done` of `total` between `from` and `to`, short of `to` (the next milestone's own step):
/// `from` while the total is unknown (0).
pub fn band_permille(from: u16, to: u16, done: u64, total: u64) -> u16 {
    if total == 0 || to <= from {
        return from;
    }
    let span = u64::from(to - from);
    from + (span * done.min(total) / total).min(span - 1) as u16
}

/// One label for the whole launch. Changing counters only move the fill.
#[cfg(any(test, feature = "alloc"))]
pub fn launch_status(name: &str) -> alloc::string::String {
    alloc::format!("Starting {name}")
}

/// What an app's launch reached. A later step implies the earlier ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchMarks {
    pub spawned: bool,
    pub app_main: bool,
    pub gpu_open: bool,
    pub first_submit: bool,
}

impl LaunchMarks {
    /// The last milestone reached; 0 before the launch.
    pub const fn milestone(self) -> u16 {
        if self.first_submit {
            milestone::FIRST_SUBMIT
        } else if self.gpu_open {
            milestone::GPU_OPEN
        } else if self.app_main {
            milestone::APP_MAIN
        } else if self.spawned {
            milestone::LAUNCH
        } else {
            0
        }
    }

    /// The startup pack has a known slot count. Once main runs, hydration can
    /// take the first half of a band. Lazy installs have no fixed total, so
    /// the first 8k functions cover half the remaining distance. The app's own
    /// startup steps (`app`: done of total, `makepad_platform::boot_progress`)
    /// span `APP_MAIN..FIRST_SUBMIT` and lead where they are further. No
    /// elapsed time or wait state contributes progress.
    pub fn progress(self, startup: Option<(u32, u32)>, installed: u32, hydrate: u16, app: (u32, u32)) -> u16 {
        use milestone::*;
        let from = self.milestone();
        let to = match from {
            LAUNCH => {
                let (done, total) = startup.unwrap_or_default();
                return band_permille(LAUNCH, APP_MAIN, done.into(), total.into());
            }
            APP_MAIN => GPU_OPEN,
            GPU_OPEN => FIRST_SUBMIT,
            _ => return from,
        };
        let start = band_permille(from, from + (to - from) / 2, hydrate.into(), 1000);
        let done = u64::from(installed);
        let (steps, total) = app;
        band_permille(start, to, done, done + 8192).max(band_permille(APP_MAIN, FIRST_SUBMIT, steps.into(), total.into()))
    }
}

const BAR_FAILED: u32 = 1 << 16;

/// The boot bar as drawn. It never moves back. An error keeps its banner: later progress draws
/// nothing and a later error replaces the text. Once the app reached `READY`,
/// progress below it draws nothing. Status text is the caller's, drawn as given.
pub struct SplashBar {
    /// `permille | BAR_FAILED`.
    state: AtomicU32,
}

impl Default for SplashBar {
    fn default() -> Self {
        Self::new()
    }
}

impl SplashBar {
    pub const fn new() -> Self {
        Self { state: AtomicU32::new(0) }
    }

    /// The permille to draw for a request, or None when it must draw nothing.
    pub fn step(&self, permille: u16, error: bool) -> Option<u16> {
        let wanted = permille.min(milestone::READY);
        let mut state = self.state.load(Ordering::Acquire);
        loop {
            let (bar, failed) = ((state & 0xffff) as u16, state & BAR_FAILED != 0);
            if !error && (failed || bar >= milestone::READY && wanted < milestone::READY) {
                return None;
            }
            let p = bar.max(wanted);
            let next = u32::from(p) | if error || failed { BAR_FAILED } else { 0 };
            match self.state.compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(p),
                Err(now) => state = now,
            }
        }
    }

    pub fn permille(&self) -> u16 {
        (self.state.load(Ordering::Acquire) & 0xffff) as u16
    }

    /// Ease toward measured work on each animation tick. Finish immediately
    /// at handoff. Leave the text strip untouched on direct scanout.
    pub fn advance(&self, fb: &mut [u32], info: &FramebufferInfo, target: u16) -> Option<u16> {
        let current = self.permille();
        if target <= current { return None; }
        let fmt = validate(fb, info)?;
        let layout = SplashLayout::compute(info.width, info.height)?;
        let next = if target >= milestone::READY {
            milestone::READY
        } else {
            current + (target - current).div_ceil(4)
        };
        let p = self.step(next, false)?;
        draw_bar(fb, info.stride_pixels as usize, fmt, &layout, p, false, None);
        Some(p)
    }

    /// One frame of the 60 Hz boot animation at `ms`: an eighth of the way to `target` (all of
    /// it at `READY`), the bar redrawn with its sweep even where it stands still, so a long step
    /// without counts still moves on screen. Draws the bar's rows only, nothing once the bar
    /// failed or reached `READY` (unless asked for `READY`), and never moves it back.
    pub fn animate(&self, fb: &mut [u32], info: &FramebufferInfo, target: u16, ms: u64) -> Option<u16> {
        let current = self.permille();
        if current >= milestone::READY && target < milestone::READY {
            return None;
        }
        let fmt = validate(fb, info)?;
        let layout = SplashLayout::compute(info.width, info.height)?;
        let next = if target >= milestone::READY {
            milestone::READY
        } else if target > current {
            current + (target - current).div_ceil(8)
        } else {
            current
        };
        let p = self.step(next, false)?;
        let glint = (p < milestone::READY).then(|| glint_at(&layout, p, ms));
        draw_bar(fb, info.stride_pixels as usize, fmt, &layout, p, false, glint);
        Some(p)
    }
}

/// A launch's phases in order, each weighted by its share of a typical launch's time: the
/// width of its band on the bar.
pub struct LaunchPhases(pub &'static [(&'static str, u16)]);

impl LaunchPhases {
    pub fn index(&self, name: &str) -> Option<usize> {
        self.0.iter().position(|&(phase, _)| phase == name)
    }

    /// Phase `i`'s band in permille.
    pub fn band(&self, i: usize) -> (u16, u16) {
        let weight = |phases: &[(&str, u16)]| phases.iter().map(|&(_, w)| u64::from(w)).sum::<u64>();
        let total = weight(self.0).max(1);
        let i = i.min(self.0.len());
        let before = weight(&self.0[..i]);
        let end = before + self.0.get(i).map_or(0, |&(_, w)| u64::from(w));
        ((before * 1000 / total) as u16, (end * 1000 / total) as u16)
    }
}

/// What a launch view says of an app's first calls: `total` functions so far, linked from the
/// pool or compiled from source.
#[cfg(any(test, feature = "alloc"))]
pub fn demand_progress(pooled: bool, total: u32) -> alloc::string::String {
    if pooled { alloc::format!("Linking   +{total} functions") } else { alloc::format!("JIT   +{total} functions of this app") }
}

/// The report while a running app waits for its code. The WM shows what follows `jit-busy: `.
pub const fn demand_busy(pooled: bool) -> &'static str {
    if pooled { "jit-busy: linking code…" } else { "jit-busy: JIT compiling…" }
}

/// One launch's bar in permille. It stands at the start of the phase reached and moves inside
/// it only for a count with a known total. It never moves back, and the launch's first end is
/// its result: nothing moves it after that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchProgress {
    permille: u16,
    phase: Option<usize>,
    ended: bool,
}

impl LaunchProgress {
    /// Enters phase `i` (a phase before the one reached holds the bar). The new permille, or None
    /// after the end.
    pub fn enter(&mut self, phases: &LaunchPhases, i: usize) -> Option<u16> {
        if self.ended {
            return None;
        }
        if self.phase.is_none_or(|at| i > at) {
            self.phase = Some(i);
            self.permille = self.permille.max(phases.band(i).0);
        }
        Some(self.permille)
    }

    /// `done` of `total` inside the phase reached. The new permille, or None after the end.
    pub fn count(&mut self, phases: &LaunchPhases, done: u64, total: u64) -> Option<u16> {
        if self.ended {
            return None;
        }
        if let Some(at) = self.phase {
            let (from, to) = phases.band(at);
            self.permille = self.permille.max(band_permille(from, to, done, total));
        }
        Some(self.permille)
    }

    /// Ends the launch: true for its first end only.
    pub fn end(&mut self) -> bool {
        !core::mem::replace(&mut self.ended, true)
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    pub fn permille(&self) -> u16 {
        self.permille
    }
}

const STEP_MS_MASK: u64 = (1 << 48) - 1;

/// The splash bar's steps as drawn (permille at a millisecond), for boot profiles: lock-free and
/// allocation-free, keeping the newest `N`. Its callers draw, and record, one at a time.
pub struct SplashTrace<const N: usize> {
    /// `permille << 48 | ms`.
    steps: [AtomicU64; N],
    count: AtomicUsize,
}

impl<const N: usize> Default for SplashTrace<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> SplashTrace<N> {
    pub const fn new() -> Self {
        assert!(N > 0, "a splash trace keeps at least one step");
        Self { steps: [const { AtomicU64::new(0) }; N], count: AtomicUsize::new(0) }
    }

    /// Records the bar reaching `permille` at `ms`, unless it is there already.
    pub fn record(&self, permille: u16, ms: u64) {
        let n = self.count.load(Ordering::Relaxed);
        if n > 0 && self.steps[(n - 1) % N].load(Ordering::Relaxed) >> 48 == u64::from(permille) {
            return;
        }
        self.steps[n % N].store(u64::from(permille) << 48 | ms.min(STEP_MS_MASK), Ordering::Relaxed);
        self.count.store(n + 1, Ordering::Release);
    }
}

/// `60@120ms -> 100@180ms -> ...`, after the count of older steps no longer kept.
impl<const N: usize> fmt::Display for SplashTrace<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.count.load(Ordering::Acquire);
        if count == 0 {
            return f.write_str("none");
        }
        let first = count.saturating_sub(N);
        if first > 0 {
            write!(f, "({first} earlier) ")?;
        }
        for i in first..count {
            if i > first {
                f.write_str(" -> ")?;
            }
            let step = self.steps[i % N].load(Ordering::Relaxed);
            write!(f, "{}@{}ms", step >> 48, step & STEP_MS_MASK)?;
        }
        Ok(())
    }
}

const GATE_OPEN: u32 = 0;
const GATE_DRAWING: u32 = 1;
const GATE_CLOSED: u32 = 2;
const GATE_CLOSING: u32 = 3;

/// Blocking wait/wake backend for [`DirectFbGate`] (e.g. kernel futexes in `relax_host`).
pub trait GateWait {
    /// Sleeps while `word.load(Ordering::Acquire) == expected`.
    fn wait(&self, word: &AtomicU32, expected: u32);
    /// Wakes all threads sleeping on `word`.
    fn wake_all(&self, word: &AtomicU32);
}

/// Exclusive CPU access before the first app frame takes ownership of scanout.
#[derive(Default)]
pub struct DirectFbGate {
    state: AtomicU32,
}

impl DirectFbGate {
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(GATE_OPEN),
        }
    }
    pub fn is_closed(&self) -> bool {
        self.state.load(Ordering::Acquire) >= GATE_CLOSED
    }

    /// Runs `draw` with exclusive access, sleeping on `waiter` while another drawer holds the
    /// gate. `None` once the gate is closing or closed. `on_exit` runs before ownership is
    /// released, including while unwinding; every release wakes the gate's sleepers.
    pub fn with_exclusive_wait<R>(
        &self,
        waiter: &impl GateWait,
        draw: impl FnOnce() -> R,
        on_exit: impl FnOnce(),
    ) -> Option<R> {
        loop {
            match self.state.compare_exchange(
                GATE_OPEN,
                GATE_DRAWING,
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(GATE_DRAWING) => waiter.wait(&self.state, GATE_DRAWING),
                Err(GATE_OPEN) => {}
                Err(GATE_CLOSED | GATE_CLOSING) => return None,
                Err(_) => unreachable!(),
            }
        }
        struct Guard<'a, W: GateWait, B: FnOnce()> {
            state: &'a AtomicU32,
            waiter: &'a W,
            barrier: Option<B>,
        }
        impl<W: GateWait, B: FnOnce()> Drop for Guard<'_, W, B> {
            fn drop(&mut self) {
                if let Some(barrier) = self.barrier.take() {
                    barrier();
                }
                if self
                    .state
                    .compare_exchange(
                        GATE_DRAWING,
                        GATE_OPEN,
                        Ordering::Release,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    self.state.store(GATE_CLOSED, Ordering::Release);
                }
                // Drawers sleep on `GATE_DRAWING`, a closer on `GATE_CLOSING`: both left.
                self.waiter.wake_all(self.state);
            }
        }
        let _guard = Guard {
            state: &self.state,
            waiter,
            barrier: Some(on_exit),
        };
        Some(draw())
    }

    /// Closes the gate for good, sleeping on `waiter` until an in-flight drawer has run its
    /// exit barrier and released.
    pub fn close_wait(&self, waiter: &impl GateWait) {
        loop {
            match self.state.compare_exchange(
                GATE_OPEN,
                GATE_CLOSED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                // Nobody sleeps on `GATE_OPEN`: nothing to wake.
                Ok(_) | Err(GATE_CLOSED) => return,
                Err(GATE_DRAWING) => {
                    if self
                        .state
                        .compare_exchange(
                            GATE_DRAWING,
                            GATE_CLOSING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_err()
                    {
                        continue;
                    }
                }
                Err(GATE_CLOSING) => {}
                Err(GATE_OPEN) => continue,
                Err(_) => unreachable!(),
            }
            while self.state.load(Ordering::Acquire) != GATE_CLOSED {
                waiter.wait(&self.state, GATE_CLOSING);
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{thread, vec, vec::Vec};

    fn info(w: u32, h: u32, format: PixelFormat) -> FramebufferInfo {
        FramebufferInfo {
            present: 1,
            bpp: 32,
            width: w,
            height: h,
            stride_pixels: w,
            format: format as u32,
            ..FramebufferInfo::default()
        }
    }

    #[test]
    fn first_light_precedes_the_mark_and_orbits_restore_overlaps() {
        let mut i = info(480, 300, PixelFormat::Bgrx8888);
        i.stride_pixels = 496;
        let l = SplashLayout::compute(i.width, i.height).unwrap();
        let stride = i.stride_pixels as usize;
        let mut fb = vec![0; stride * i.height as usize];
        assert!(draw_sky(&mut fb, &i));
        let coral = pack_pixel(PixelFormat::Bgrx8888, COLOR_LOGO);
        assert!(!fb.contains(&coral));
        let bg = pack_pixel(PixelFormat::Bgrx8888, COLOR_BG);
        let mark = |pixels: &[u32]| {
            let start = l.logo_y as usize * stride + l.logo_x as usize;
            pixels[start..].chunks(stride).take(l.logo_h as usize)
                .flat_map(|row| row[..l.logo_w as usize].iter().copied()).collect::<Vec<_>>()
        };
        assert!(mark(&fb).iter().filter(|&&p| p != bg).count() > 32, "the first scanout has stars in the shadow");
        update_bar(&mut fb, &i, 550, "Starting", false);
        reveal_logo(&mut fb, &i, logo_brightness(0));
        let gpu_mark = mark(&fb);
        assert!(gpu_mark.contains(&pack_pixel(PixelFormat::Bgrx8888, mix(COLOR_BG, COLOR_LOGO, 200, 1000))));
        let mut sky = GalaxyMotion::default();
        sky.advance(&mut fb, &i, 0);
        assert_eq!(mark(&fb), gpu_mark, "the JIT takes over without dimming the mark");
        let before_installs = fb.clone();
        sky.advance(&mut fb, &i, 300);
        assert_ne!(&fb[..l.logo_y as usize * stride], &before_installs[..l.logo_y as usize * stride],
            "ambient stars move even without a single install");
        sky.advance(&mut fb, &i, 800);
        assert!(fb.contains(&coral));
        let snapshot = fb.clone();
        sky.advance(&mut fb, &i, 1200);
        let footer = l.bar_y as usize * stride;
        assert_ne!(&fb[..footer], &snapshot[..footer]);
        assert_eq!(&fb[footer..], &snapshot[footer..]);
        assert!(fb.chunks_exact(stride).all(|row| row[480..].iter().all(|&p| p == 0)));
        sky.advance(&mut fb, &i, 800);
        assert_eq!(fb, snapshot);
        sky.advance_installs(&mut fb, &i, 800, (0..256).map(|i| InstallStar {
            x: (i % 16 - 8) * 62, y: (i / 16 - 8) * 100, weight: 84, gold: i % 5 == 0,
        }));
        let burst = fb.clone();
        sky.advance(&mut fb, &i, 1400);
        sky.advance(&mut fb, &i, 800);
        assert_ne!(fb, snapshot, "installed functions stay on the disk");
        assert_ne!(fb, burst, "arrival glints fade");
        assert_eq!(&fb[footer..], &snapshot[footer..]);
        assert!(fb.chunks_exact(stride).all(|row| row[480..].iter().all(|&p| p == 0)));
    }

    #[test]
    fn boot_splash_logo_6_triangles_symmetry_and_seams_bgrx_and_rgbx() {
        let l = SplashLayout::compute(1024, 600).unwrap();
        let mut previous = Vec::new();
        for fmt in [PixelFormat::Bgrx8888, PixelFormat::Rgbx8888] {
            let i = info(1024, 600, fmt);
            let mut fb = vec![0; 1024 * 600];
            draw_full(&mut fb, &i, 60, "Starting MakepadOS", false);
            let bg = pack_pixel(fmt, COLOR_BG);
            let coral = pack_pixel(fmt, COLOR_LOGO);
            let at = |x: u32, y: u32| fb[(y * 1024 + x) as usize];
            assert_eq!(at(0, 0), bg);
            assert_eq!(at(1023, 599), bg);
            let mut fringe = false;
            for y in l.logo_y..l.logo_y + l.logo_h {
                for x in l.logo_x..l.logo_x + l.logo_w {
                    let p = at(x, y);
                    assert_eq!(p, at(1023 - x, y), "mirror at ({x}, {y})");
                    fringe |= p != coral && p != bg;
                    if y == l.logo_y + l.logo_h / 2 {
                        assert_eq!(p, bg, "horizontal seam");
                    }
                }
            }
            assert!(fringe, "slanted edges have subpixel coverage");
            for (sx, sy) in [(2, 2), (4, 2), (1, 5), (2, 4), (4, 4), (5, 5)] {
                assert_eq!(
                    at(l.logo_x + sx * l.logo_w / 6, l.logo_y + sy * l.logo_h / 6),
                    coral
                );
            }
            for sy in [1, 5] {
                assert_eq!(at(512, l.logo_y + sy * l.logo_h / 6), bg);
            }
            // Midpoint of the diagonal shared by the left bottom pair.
            assert_eq!(at(l.logo_x + l.logo_w / 4, l.logo_y + 3 * l.logo_h / 4), bg);
            if previous.is_empty() {
                previous = fb;
            } else {
                for (&a, b) in previous.iter().zip(fb) {
                    let [r, g, b0, x] = a.to_le_bytes();
                    assert_eq!(b, u32::from_le_bytes([b0, g, r, x]));
                }
            }
        }
    }

    #[test]
    fn boot_splash_progress_bar_monotonic_fill_and_error_state() {
        let fmt = PixelFormat::Bgrx8888;
        let i = info(1024, 600, fmt);
        let l = SplashLayout::compute(i.width, i.height).unwrap();
        let mut fb = vec![0; 1024 * 600];
        draw_full(&mut fb, &i, 0, "Idle", false);
        let original = fb.clone();
        let bar = |fb: &[u32]| -> Vec<u32> {
            fb.chunks_exact(1024)
                .skip(l.bar_y as usize)
                .take(l.bar_h as usize)
                .flat_map(|row| {
                    row[l.bar_x as usize..(l.bar_x + l.bar_w) as usize]
                        .iter()
                        .copied()
                })
                .collect()
        };
        let lit = |b: &[u32]| b.iter().filter(|&&px| (px >> 16) & 255 == 255).count();
        let empty = bar(&fb);
        assert_eq!(lit(&empty), 0);
        assert!(empty.contains(&pack_pixel(fmt, COLOR_TRACK_BORDER)));
        let mut count = 0;
        for p in [250, 500, 1000] {
            update_bar(&mut fb, &i, p, "Compiling", false);
            let next = lit(&bar(&fb));
            assert!(next > count);
            count = next;
            assert_eq!(
                fb[..(1024 * l.bar_y) as usize],
                original[..(1024 * l.bar_y) as usize]
            );
        }
        let middle = ((l.bar_y + l.bar_h / 2) * 1024 + l.bar_x) as usize;
        assert!(
            fb[middle + 5].to_le_bytes()[1] < fb[middle + l.bar_w as usize - 5].to_le_bytes()[1]
        );
        update_bar(&mut fb, &i, 600, "Compile error\nline 2", true);
        assert_eq!(
            fb[middle + 5],
            pack_pixel(fmt, mix(COLOR_ERR_LEFT, COLOR_ERR_RIGHT, 5, l.bar_w - 1))
        );
        assert!(fb.contains(&pack_pixel(fmt, COLOR_TEXT_ERR)));
        update_bar(&mut fb, &i, 600, "OK", true);
        let mut fresh = vec![0; fb.len()];
        draw_full(&mut fresh, &i, 600, "OK", true);
        assert_eq!(
            fb, fresh,
            "no residual text or change outside incremental regions"
        );
    }

    #[test]
    fn boot_splash_scales_cleanly_at_600p_1080p_4k_and_padded_stride() {
        for (w, h) in [(1024, 600), (1920, 1080), (3840, 2160), (320, 200)] {
            let mut i = info(w, h, PixelFormat::Rgbx8888);
            i.stride_pixels += 64;
            let l = SplashLayout::compute(w, h).unwrap();
            assert!(l.logo_x + l.logo_w <= w && l.logo_y + l.logo_h + 6 <= l.bar_y);
            assert!(l.bar_x + l.bar_w <= w && l.bar_y + l.bar_h + 4 <= l.text_y);
            assert!(l.text_strip_x + l.text_strip_w <= w && l.text_y + l.text_h <= h);
            let mut fb = vec![0xdead_beef; (i.stride_pixels * h) as usize];
            draw_full(&mut fb, &i, 180, "Checking standard library...", false);
            update_bar(&mut fb, &i, 450, "Parsing", false);
            for row in fb.chunks_exact(i.stride_pixels as usize) {
                assert!(row[w as usize..].iter().all(|&p| p == 0xdead_beef));
            }
        }
    }

    #[test]
    fn boot_splash_invalid_and_tiny_framebuffers_never_panic() {
        let i = info(100, 100, PixelFormat::Bgrx8888);
        let mut fb = vec![17; 100 * 100];
        for bad in [
            FramebufferInfo { present: 0, ..i },
            FramebufferInfo { bpp: 16, ..i },
            FramebufferInfo { format: 0, ..i },
            FramebufferInfo { width: 0, ..i },
            FramebufferInfo { height: 0, ..i },
            FramebufferInfo {
                stride_pixels: 99,
                ..i
            },
            FramebufferInfo {
                stride_pixels: 101,
                ..i
            },
            FramebufferInfo { size: 39999, ..i },
        ] {
            draw_full(&mut fb, &bad, 100, "test", false);
            update_bar(&mut fb, &bad, 700, "error", true);
            assert!(fb.iter().all(|&p| p == 17));
        }
        let tiny = info(16, 16, PixelFormat::Bgrx8888);
        draw_full(&mut fb, &tiny, 60, "tiny", false);
        update_bar(&mut fb, &tiny, 1000, "tiny", true);
        assert!(fb[..256]
            .iter()
            .all(|&p| p == pack_pixel(PixelFormat::Bgrx8888, COLOR_BG)));
        let mut expected = fb.clone();
        draw_full(
            &mut fb,
            &i,
            u16::MAX,
            "\n  a\tbéxyz01234567890123456789\rsecond line",
            false,
        );
        // A 100px panel fits 84px of advances after the margins and bearings.
        let clean = "a b xyz01...";
        draw_full(&mut expected, &i, 1000, clean, false);
        assert_eq!(fb, expected);
        draw_full(
            &mut fb,
            &info(32, 32, PixelFormat::Rgbx8888),
            1000,
            "clipped",
            true,
        );
    }

    #[test]
    fn direct_fb_gate_close_blocks_future_writers_and_drains_inflight() {
        use std::sync::atomic::AtomicBool;
        let gate = DirectFbGate::new();
        let waiter = MockGateWait::default();
        let active = AtomicBool::new(false);
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..128 {
                        assert_eq!(
                            gate.with_exclusive_wait(
                                &waiter,
                                || assert!(!active.swap(true, Ordering::Relaxed)),
                                || {
                                    assert!(active.swap(false, Ordering::Relaxed));
                                }
                            ),
                            Some(())
                        );
                    }
                });
            }
        });
        let entered = AtomicBool::new(false);
        let release = AtomicBool::new(false);
        let barrier_done = AtomicBool::new(false);
        thread::scope(|s| {
            let writer = s.spawn(|| {
                std::panic::catch_unwind(|| {
                    gate.with_exclusive_wait(
                        &waiter,
                        || {
                            entered.store(true, Ordering::Release);
                            while !release.load(Ordering::Acquire) {
                                thread::yield_now();
                            }
                            panic!("interrupted draw");
                        },
                        || barrier_done.store(true, Ordering::Release),
                    )
                })
            });
            while !entered.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let closer = s.spawn(|| {
                gate.close_wait(&waiter);
                assert!(
                    barrier_done.load(Ordering::Acquire),
                    "barrier must finish before close returns"
                );
            });
            while !gate.is_closed() {
                thread::yield_now();
            }
            assert_eq!(
                gate.with_exclusive_wait(&waiter, || panic!("writer while closing"), || panic!("unowned exit")),
                None::<()>
            );
            release.store(true, Ordering::Release);
            assert!(writer.join().unwrap().is_err());
            closer.join().unwrap();
        });
        gate.close_wait(&waiter);
        assert_eq!(
            gate.with_exclusive_wait(&waiter, || panic!("writer after close"), || panic!("unowned exit")),
            None::<()>
        );
    }

    /// A futex stand-in: `wait` checks the word under the mutex `wake_all` takes before
    /// notifying, so no wake is lost; it counts its calls.
    #[derive(Default)]
    struct MockGateWait {
        lock: std::sync::Mutex<()>,
        cv: std::sync::Condvar,
        wait_calls: std::sync::atomic::AtomicUsize,
        wake_calls: std::sync::atomic::AtomicUsize,
    }

    impl GateWait for MockGateWait {
        fn wait(&self, word: &AtomicU32, expected: u32) {
            self.wait_calls.fetch_add(1, Ordering::SeqCst);
            let mut g = self.lock.lock().unwrap();
            while word.load(Ordering::Acquire) == expected {
                g = self.cv.wait(g).unwrap();
            }
        }
        fn wake_all(&self, _word: &AtomicU32) {
            self.wake_calls.fetch_add(1, Ordering::SeqCst);
            let _g = self.lock.lock().unwrap();
            self.cv.notify_all();
        }
    }

    impl MockGateWait {
        fn until_wait_calls(&self, n: usize) {
            while self.wait_calls.load(Ordering::SeqCst) < n {
                thread::yield_now();
            }
        }
    }

    #[test]
    fn test_direct_fb_gate_close_blocks_on_futex_not_spin() {
        use std::sync::atomic::AtomicBool;
        let gate = DirectFbGate::new();
        let waiter = MockGateWait::default();
        let entered = AtomicBool::new(false);
        let release = AtomicBool::new(false);
        let barrier_done = AtomicBool::new(false);
        thread::scope(|s| {
            let drawer = s.spawn(|| {
                gate.with_exclusive_wait(
                    &waiter,
                    || {
                        entered.store(true, Ordering::Release);
                        while !release.load(Ordering::Acquire) {
                            thread::yield_now();
                        }
                    },
                    || barrier_done.store(true, Ordering::Release),
                )
            });
            while !entered.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let closer = s.spawn(|| {
                gate.close_wait(&waiter);
                assert!(barrier_done.load(Ordering::Acquire), "on_exit must run before close_wait returns");
            });
            waiter.until_wait_calls(1);
            assert!(gate.is_closed(), "gate reads closed while closing");
            release.store(true, Ordering::Release);
            assert_eq!(drawer.join().unwrap(), Some(()));
            closer.join().unwrap();
        });
        assert_eq!(waiter.wait_calls.load(Ordering::SeqCst), 1, "closer slept once, never spun");
        assert_eq!(waiter.wake_calls.load(Ordering::SeqCst), 1, "the drawer's release woke the closer");
        assert!(gate.is_closed());
        assert_eq!(gate.with_exclusive_wait(&waiter, || panic!("writer after close"), || panic!("unowned exit")), None::<()>);
        gate.close_wait(&waiter);
        assert_eq!(waiter.wait_calls.load(Ordering::SeqCst), 1, "a closed gate neither waits");
        assert_eq!(waiter.wake_calls.load(Ordering::SeqCst), 1, "nor wakes");
    }

    #[test]
    fn test_direct_fb_gate_concurrent_drawer_waits_and_wakes() {
        use std::sync::atomic::AtomicBool;
        let gate = DirectFbGate::new();
        let waiter = MockGateWait::default();
        let entered = AtomicBool::new(false);
        let release = AtomicBool::new(false);
        let active = AtomicBool::new(false);
        thread::scope(|s| {
            let first = s.spawn(|| {
                gate.with_exclusive_wait(
                    &waiter,
                    || {
                        assert!(!active.swap(true, Ordering::SeqCst));
                        entered.store(true, Ordering::Release);
                        while !release.load(Ordering::Acquire) {
                            thread::yield_now();
                        }
                        7
                    },
                    || assert!(active.swap(false, Ordering::SeqCst)),
                )
            });
            while !entered.load(Ordering::Acquire) {
                thread::yield_now();
            }
            let second = s.spawn(|| {
                gate.with_exclusive_wait(
                    &waiter,
                    || {
                        assert!(!active.swap(true, Ordering::SeqCst), "second drawer ran while the first held the gate");
                        42
                    },
                    || assert!(active.swap(false, Ordering::SeqCst)),
                )
            });
            waiter.until_wait_calls(1);
            release.store(true, Ordering::Release);
            assert_eq!(first.join().unwrap(), Some(7));
            assert_eq!(second.join().unwrap(), Some(42), "the waiting drawer woke and drew");
        });
        assert_eq!(waiter.wait_calls.load(Ordering::SeqCst), 1, "the second drawer slept once");
        assert_eq!(waiter.wake_calls.load(Ordering::SeqCst), 2, "one wake per draw release");
        assert!(!gate.is_closed());
    }

    #[test]
    fn boot_splash_trace_records_each_step_once_and_keeps_the_newest() {
        let trace = SplashTrace::<4>::new();
        assert_eq!(std::format!("{trace}"), "none");
        trace.record(60, 120);
        trace.record(60, 130);
        trace.record(100, 180);
        assert_eq!(std::format!("{trace}"), "60@120ms -> 100@180ms");
        for (ms, p) in [(200, 200), (201, 300), (202, 340), (203, 350)] {
            trace.record(p, ms);
        }
        assert_eq!(std::format!("{trace}"), "(2 earlier) 200@200ms -> 300@201ms -> 340@202ms -> 350@203ms");
    }

    #[test]
    fn boot_splash_milestones_advance_only_on_reached_steps_and_known_counts() {
        use milestone::*;
        let order = [RUNTIME, RESOLVE, LOAD, FRONT, PRELINK, LAUNCH, APP_MAIN, GPU_OPEN, FIRST_SUBMIT, READY];
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        let mut marks = LaunchMarks::default();
        assert_eq!(marks.milestone(), 0, "nothing before the launch");
        let mut seen = std::vec::Vec::new();
        for step in 0..4 {
            match step {
                0 => marks.spawned = true,
                1 => marks.app_main = true,
                2 => marks.gpu_open = true,
                _ => marks.first_submit = true,
            }
            seen.push(marks.milestone());
        }
        assert_eq!(seen, [LAUNCH, APP_MAIN, GPU_OPEN, FIRST_SUBMIT]);
        assert_eq!(LaunchMarks { first_submit: true, ..LaunchMarks::default() }.milestone(), FIRST_SUBMIT);
        // A count moves inside its band and never reaches the next milestone's step.
        assert_eq!(band_permille(LOAD, PRELINK, 0, 0), LOAD, "an unknown total holds");
        assert_eq!(band_permille(LOAD, PRELINK, 7, 0), LOAD);
        assert_eq!(band_permille(LOAD, PRELINK, 1, 2), (LOAD + PRELINK) / 2);
        assert_eq!(band_permille(LOAD, PRELINK, 2, 2), PRELINK - 1);
        assert_eq!(band_permille(LOAD, PRELINK, u64::MAX, 3), PRELINK - 1);
        assert_eq!(band_permille(PRELINK, LOAD, 1, 2), PRELINK);
        let mut last = 0;
        for done in 0..=40 {
            let p = band_permille(RESOLVE, LOAD, done, 40);
            assert!(p >= last && p < LOAD);
            last = p;
        }
    }

    #[test]
    fn launch_status_stays_fixed_across_ui_waiting_and_progress_updates() {
        let i = info(480, 300, PixelFormat::Bgrx8888);
        let l = SplashLayout::compute(i.width, i.height).unwrap();
        let mut fb = vec![0; (i.width * i.height) as usize];
        let bar = SplashBar::new();
        let status = launch_status("Makepad DSO");
        assert_eq!(status, "Starting Makepad DSO");
        assert_eq!(launch_status("Makepad WM"), "Starting Makepad WM");
        let start = bar.step(milestone::APP_MAIN, false).unwrap();
        update_bar(&mut fb, &i, start, &status, false);
        let text = (i.width * l.text_y) as usize;
        // A redraw of even the same label would erase this mark on scanout.
        fb[text + l.text_strip_x as usize] = 123;
        let strip = fb[text..].to_vec();
        let marks = LaunchMarks { gpu_open: true, ..Default::default() };
        for (ui_waiting, installed_fns) in [(true, 99), (false, 100), (true, 9999), (false, 10000)] {
            let jit = crate::jit_hud::JitHudInput { ui_waiting, installed_fns, ..Default::default() };
            let target = marks.progress(None, jit.display_fns(), 0, (0, 0));
            let previous = bar.permille();
            let p = bar.advance(&mut fb, &i, target).unwrap();
            assert!(previous < p && p < target);
            assert_eq!(fb[text..], strip, "ui_waiting={ui_waiting}");
        }
        assert_eq!(bar.advance(&mut fb, &i, milestone::READY), Some(milestone::READY));
        assert_eq!(fb[text..], strip);
    }

    #[test]
    fn launch_uses_pack_hydration_and_installs_without_crossing_the_next_milestone() {
        use milestone::*;
        let mut marks = LaunchMarks { spawned: true, ..Default::default() };
        assert_eq!(marks.progress(None, 0, 0, (0, 0)), LAUNCH);
        assert_eq!(marks.progress(Some((8, 16)), 0, 0, (0, 0)), LAUNCH + (APP_MAIN - LAUNCH) / 2);
        assert_eq!(marks.progress(Some((16, 16)), 0, 0, (0, 0)), APP_MAIN - 1);
        assert_eq!(marks.progress(Some((16, 16)), 0, 0, (9, 10)), APP_MAIN - 1, "app steps wait for its main");
        marks.app_main = true;
        let mut last = marks.progress(None, 0, 0, (0, 0));
        assert_eq!(last, APP_MAIN);
        for hydrate in [100, 250, 850, 1000] {
            let p = marks.progress(None, 0, hydrate, (0, 0));
            assert!(last < p && p < GPU_OPEN);
            last = p;
        }
        marks.gpu_open = true;
        for done in [0, 1024, 8192, 16384, u32::MAX] {
            let p = marks.progress(None, done, 1000, (0, 0));
            assert!(last < p && p < FIRST_SUBMIT);
            last = p;
        }
        marks.first_submit = true;
        assert_eq!(marks.progress(None, u32::MAX, 1000, (0, 0)), FIRST_SUBMIT);
        let i = info(240, 160, PixelFormat::Rgbx8888);
        let mut fb = vec![0; (i.width * i.height) as usize];
        let bar = SplashBar::new();
        bar.step(GPU_OPEN, false);
        let p = bar.advance(&mut fb, &i, FIRST_SUBMIT).unwrap();
        assert_eq!(bar.advance(&mut fb, &i, APP_MAIN), None);
        assert_eq!(bar.permille(), p);
        bar.step(p, true);
        assert_eq!(bar.advance(&mut fb, &i, READY), None, "preserve an error at handoff");
    }

    #[test]
    fn app_startup_steps_glide_across_their_band_and_never_fill_it() {
        use milestone::*;
        let main = LaunchMarks { spawned: true, app_main: true, ..Default::default() };
        let gpu = LaunchMarks { gpu_open: true, ..main };
        // Without steps of its own an app keeps the hydrate and install fallback.
        assert_eq!(main.progress(None, 0, 0, (0, 0)), APP_MAIN);
        assert_eq!(gpu.progress(None, 0, 0, (0, 0)), GPU_OPEN);
        let total = 112;
        let mut last = 0;
        for done in 0..=total {
            let marks = if done < total / 4 { main } else { gpu };
            let p = marks.progress(None, 0, 0, (done, total));
            assert!(p >= last && p < FIRST_SUBMIT, "{done}/{total}: {p}");
            assert!(p >= marks.milestone());
            last = p;
        }
        assert_eq!(last, FIRST_SUBMIT - 1, "only the first submit leaves the band");
        assert!(gpu.progress(None, 0, 0, (total / 2, total)) > (APP_MAIN + FIRST_SUBMIT) / 2 - 2);
        // Installs lead where they are further than the app's own count.
        assert!(gpu.progress(None, 1 << 20, 1000, (1, total)) > gpu.progress(None, 0, 0, (1, total)));
        assert_eq!(LaunchMarks { first_submit: true, ..gpu }.progress(None, 0, 0, (1, total)), FIRST_SUBMIT);
    }

    #[test]
    fn animation_eases_each_frame_and_keeps_moving_while_it_holds() {
        let i = info(640, 400, PixelFormat::Bgrx8888);
        let l = SplashLayout::compute(i.width, i.height).unwrap();
        let mut fb = vec![0; (i.width * i.height) as usize];
        assert!(draw_sky(&mut fb, &i));
        let bar = SplashBar::new();
        bar.step(milestone::LOAD, false);
        let rows = |fb: &[u32]| (fb[..(l.bar_y * i.width) as usize].to_vec(), fb[((l.bar_y + l.bar_h) * i.width) as usize..].to_vec());
        let outside = rows(&fb);
        let mut last = bar.permille();
        let mut frames = 0;
        while last < milestone::PRELINK - 1 {
            let p = bar.animate(&mut fb, &i, milestone::PRELINK, frames * 16).unwrap();
            assert!(p > last && p < milestone::PRELINK, "eases toward its target without passing it");
            last = p;
            frames += 1;
        }
        assert!((8..60).contains(&frames), "an eighth a frame settles within a second at 60 Hz: {frames}");
        assert_eq!(rows(&fb), outside, "only the bar's rows are drawn");
        // Holding still, the sweep still moves the bar's pixels from frame to frame.
        let p = bar.animate(&mut fb, &i, last, 0).unwrap();
        let held = fb.clone();
        assert_eq!(bar.animate(&mut fb, &i, last, GLINT_MS / 2), Some(p));
        assert_ne!(fb, held, "the sweep moves while the bar holds");
        assert_eq!(bar.animate(&mut fb, &i, 0, 0), Some(p), "never moves back");
        assert_eq!(bar.animate(&mut fb, &i, milestone::READY, 0), Some(milestone::READY));
        assert_eq!(bar.animate(&mut fb, &i, milestone::APP_MAIN, 16), None, "nothing paints over ready");
        let failed = SplashBar::new();
        failed.step(milestone::LOAD, true);
        assert_eq!(failed.animate(&mut fb, &i, milestone::PRELINK, 0), None, "an error banner stays");
    }

    #[test]
    fn boot_splash_bar_is_monotonic_keeps_errors_and_protects_ready() {
        let bar = SplashBar::new();
        assert_eq!(bar.step(350, false), Some(350));
        assert_eq!(bar.step(210, false), Some(350), "never moves back");
        assert_eq!(bar.step(600, false), Some(600));
        assert_eq!(bar.step(2000, false), Some(1000), "clamped to ready");
        assert_eq!(bar.step(1000, false), Some(1000), "the ready line may paint again");
        assert_eq!(bar.step(960, false), None, "nothing paints over ready");
        let bar = SplashBar::new();
        bar.step(700, false);
        assert_eq!(bar.step(100, true), Some(700), "an error stays where the bar stopped");
        assert_eq!(bar.step(800, false), None, "progress keeps the error banner");
        assert_eq!(bar.step(1000, false), None);
        assert_eq!(bar.step(0, true), Some(700), "a later error replaces the text");
        assert_eq!(bar.permille(), 700);
    }

    static PHASES: LaunchPhases = LaunchPhases(&[("wait", 100), ("resolve", 100), ("load", 600), ("link", 100), ("main", 100)]);

    #[test]
    fn launch_phases_weight_their_bands_by_typical_time() {
        assert_eq!(PHASES.index("load"), Some(2));
        assert_eq!(PHASES.index("collect"), None);
        let bands: Vec<_> = (0..5).map(|i| PHASES.band(i)).collect();
        assert_eq!(bands, [(0, 100), (100, 200), (200, 800), (800, 900), (900, 1000)]);
        assert_eq!(PHASES.band(9), (1000, 1000), "past the last phase");
        assert_eq!(LaunchPhases(&[]).band(0), (0, 0));
    }

    #[test]
    fn only_code_compiled_from_source_is_called_jit() {
        assert_eq!(demand_progress(true, 1226), "Linking   +1226 functions");
        assert_eq!(demand_progress(false, 7), "JIT   +7 functions of this app");
        // The WM strips the marker, which is not shown.
        let shown = |pooled| demand_busy(pooled).strip_prefix("jit-busy: ").unwrap();
        assert_eq!([shown(true), shown(false)], ["linking code…", "JIT compiling…"]);
    }

    #[test]
    fn launch_progress_is_monotonic_and_counts_only_known_totals() {
        let mut p = LaunchProgress::default();
        assert_eq!(p.count(&PHASES, 1, 2), Some(0), "no phase yet: nothing to count in");
        assert_eq!(p.enter(&PHASES, 0), Some(0));
        assert_eq!(p.count(&PHASES, 1, 2), Some(50), "the JIT's own progress inside its band");
        assert_eq!(p.count(&PHASES, 1, 4), Some(50), "never back");
        assert_eq!(p.count(&PHASES, 9, 0), Some(50), "an unknown total holds");
        assert_eq!(p.count(&PHASES, 4, 4), Some(99), "short of the next phase");
        assert_eq!(p.enter(&PHASES, 2), Some(200));
        assert_eq!(p.enter(&PHASES, 1), Some(200), "an earlier phase holds the bar");
        assert_eq!(p.count(&PHASES, 1, 2), Some(500), "counts belong to the phase reached");
        assert_eq!(p.enter(&PHASES, 4), Some(900));
        assert_eq!(p.permille(), 900);
    }

    #[test]
    fn launch_progress_cancel_while_waiting_is_one_terminal_result() {
        let mut p = LaunchProgress::default();
        p.enter(&PHASES, 0);
        p.count(&PHASES, 3, 10);
        assert!(!p.ended() && p.end(), "the first end is the result");
        assert!(!p.end(), "a second end (the loader's stop after a cancel) adds nothing");
        assert_eq!(p.enter(&PHASES, 1), None, "no progress after the end");
        assert_eq!(p.count(&PHASES, 10, 10), None);
        assert!(p.ended());
        assert_eq!(p.permille(), 30);
    }

    #[test]
    fn concurrent_launches_keep_their_own_progress() {
        let (mut a, mut b) = (LaunchProgress::default(), LaunchProgress::default());
        a.enter(&PHASES, 0);
        b.enter(&PHASES, 2);
        a.count(&PHASES, 1, 2);
        b.count(&PHASES, 1, 4);
        assert!(b.end());
        assert_eq!(a.enter(&PHASES, 1), Some(100), "b's load and end leave a alone");
        assert_eq!((a.permille(), b.permille()), (100, 350));
        assert!(a.end());
    }
}
