//! Shared integer Q8 boot artwork for the kernel and resident JIT.
#![forbid(unsafe_code)]

use crate::abi::{FramebufferInfo, PixelFormat};
use crate::font8x16::{glyph, GLYPH_HEIGHT, GLYPH_WIDTH};
use core::sync::atomic::{AtomicU32, Ordering};

pub const COLOR_BG: [u8; 3] = [0x10, 0x17, 0x19];
pub const COLOR_LOGO: [u8; 3] = [0xff, 0x5a, 0x36];
pub const COLOR_TRACK_BG: [u8; 3] = [0x1e, 0x29, 0x2e];
pub const COLOR_TRACK_BORDER: [u8; 3] = [0x2d, 0x3b, 0x42];
pub const COLOR_FILL_LEFT: [u8; 3] = COLOR_LOGO;
pub const COLOR_FILL_RIGHT: [u8; 3] = [0xff, 0x7a, 0x50];
pub const COLOR_ERR_BORDER: [u8; 3] = [0x7a, 0x28, 0x2a];
pub const COLOR_ERR_LEFT: [u8; 3] = [0xe0, 0x38, 0x38];
pub const COLOR_ERR_RIGHT: [u8; 3] = [0xff, 0x54, 0x48];
pub const COLOR_TEXT_FG: [u8; 3] = [0x98, 0xae, 0xb8];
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
        let logo_h = (scale * 22 / 100).clamp(24, 520) as u32;
        let logo_w = ((3 * side_q8(logo_h) + Q / 2) / Q) as u32;
        let bar_w = (logo_w * 165 / 100).min(width - 32).max(24);
        let bar_h = (scale * 18 / 1000).clamp(8, 36) as u32 & !1;
        let text_scale = ((scale + 250) / 600).clamp(1, 4) as u32;
        let text_h = GLYPH_HEIGHT as u32 * text_scale;
        let gap = (scale * 7 / 100).clamp(6, 120) as u32;
        let text_gap = (scale * 3 / 100).clamp(4, 56) as u32;
        let group = logo_h + gap + bar_h + text_gap + text_h;
        let logo_y = (u64::from(height.saturating_sub(group)) * 47 / 100) as u32;
        let bar_y = logo_y + logo_h + gap;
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
    let Some(fmt) = validate(fb, info) else {
        return;
    };
    let stride = info.stride_pixels as usize;
    for row in fb.chunks_exact_mut(stride).take(info.height as usize) {
        row[..info.width as usize].fill(pack_pixel(fmt, COLOR_BG));
    }
    if let Some(layout) = SplashLayout::compute(info.width, info.height) {
        draw_logo(fb, stride, fmt, &layout);
        draw_bar(fb, stride, fmt, &layout, permille, is_error);
        draw_text(fb, stride, fmt, &layout, status, is_error);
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

fn draw_logo(fb: &mut [u32], stride: usize, fmt: PixelFormat, l: &SplashLayout) {
    let h = i64::from(l.logo_h) * Q / 2;
    let s = side_q8(l.logo_h);
    let ox = (i64::from(l.width) * Q - 3 * s) / 2;
    let shrink = h - 3 * (h * 22 / 1000).max(192);
    let colors: [u32; 17] =
        core::array::from_fn(|i| pack_pixel(fmt, mix(COLOR_BG, COLOR_LOGO, i as u32, 16)));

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

fn draw_bar(
    fb: &mut [u32],
    stride: usize,
    fmt: PixelFormat,
    l: &SplashLayout,
    permille: u16,
    error: bool,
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

/// Estimated lazy compilation progress, followed by slow progress while waiting for scanout.
pub fn map_compile_permille(compiled: u32, expected: u32, idle_ticks: u16, previous: u16) -> u16 {
    let expected = u64::from(expected.max(500));
    let compiled = u64::from(compiled);
    let delta = if compiled <= expected {
        compiled * 520 / expected
    } else {
        let over = compiled - expected;
        520 + over * 40 / (over + expected / 2)
    };
    let creep = if compiled > 0 {
        (idle_ticks.saturating_sub(30) / 6).min(45)
    } else {
        0
    };
    previous.max((420 + delta as u16 + creep).min(985)).min(999)
}

const GATE_OPEN: u32 = 0;
const GATE_DRAWING: u32 = 1;
const GATE_CLOSED: u32 = 2;
const GATE_CLOSING: u32 = 3;

/// Blocking wait/wake backend for [`DirectFbGate`] (e.g. kernel futexes in `jit_host`).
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
        let capacity = SplashLayout::compute(100, 100).unwrap().text_strip_w as usize / GLYPH_WIDTH;
        let mut clean = std::string::String::from("a b xyz0123456789");
        clean.truncate(capacity - 3);
        clean.push_str("...");
        draw_full(&mut expected, &i, 1000, &clean, false);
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
    fn boot_splash_compile_progress_linear_then_smooth_tail_and_creep() {
        for (fns, p) in [
            (0, 420),
            (1500, 550),
            (3000, 680),
            (6000, 940),
            (9000, 960),
            (12000, 966),
        ] {
            assert_eq!(map_compile_permille(fns, 6000, 0, 0), p);
        }
        assert_eq!(map_compile_permille(6000, 6000, 36, 0), 941);
        assert_eq!(map_compile_permille(u32::MAX, 6000, u16::MAX, 0), 985);
        assert!(map_compile_permille(u32::MAX, 6000, 0, 0) < 980);
        assert_eq!(map_compile_permille(0, 0, 90, 540), 540);
        assert_eq!(map_compile_permille(6100, 6000, 0, 950), 950);
        let mut last = 0;
        for n in 0..18000 {
            let p = map_compile_permille(n, 6000, 0, 0);
            assert!(p >= last);
            last = p;
        }
    }

    #[test]
    fn boot_splash_compile_progress_calibrated_for_22k_fns() {
        let progress = |n| map_compile_permille(n, 22_000, 0, 0);
        let mut last = 0;
        for (n, expected) in [(0,420), (5500,550), (11000,680), (16500,810),
            (21871,936), (22000,940), (33000,960)] {
            let p = progress(n);
            assert_eq!(p, expected, "calibration at {n} functions");
            assert!(p > last);
            last = p;
        }
        let mut last = progress(0);
        for n in 0..=44_000 {
            let p = progress(n);
            assert!(p >= last, "regressed at {n} functions");
            last = p;
        }
        assert!(progress(u32::MAX) < 980);
        assert_eq!(map_compile_permille(u32::MAX, 22_000, u16::MAX, 0), 985);
    }
}
