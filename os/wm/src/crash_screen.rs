#![forbid(unsafe_code)]
//! Bare-metal fallback crash & recovery screen for `0x00RRGGBB` pixel buffers.
//!
//! Zero external dependencies so this compiles both on host CI and directly on
//! device inside Relax JIT's `makepad_wm` domain. Renders a structured header,
//! registers, backtrace frames, and an inline ISO/IEC 18004 Level-M QR code
//! with a 4-module quiet zone clipped safely to any resolution (`640x480` to
//! `3840x2160+`) and arbitrary row stride.

#[cfg(all(feature = "no_std", not(test)))]
use alloc::{vec, vec::Vec};
use crate::font8x16::{glyph_row, GLYPH_HEIGHT, GLYPH_WIDTH};

const BG_COLOR: u32 = 0x0010_141C;
const HEADER_BG: u32 = 0x00B8_2430;
const PANEL_BG: u32 = 0x0018_1E2A;
const BORDER_COLOR: u32 = 0x0033_4155;
const TEXT_PRIMARY: u32 = 0x00F1_F5F9;
const TEXT_MUTED: u32 = 0x0094_A3B8;
const TEXT_ACCENT: u32 = 0x00FB_BF24;
const QR_LIGHT: u32 = 0x00FF_FFFF;
const QR_DARK: u32 = 0x0000_0000;

/// Diagnostic fields rendered by [`render_crash_screen`].
#[derive(Clone, Copy, Debug)]
pub struct CrashScreenInfo<'a> {
    pub title: &'a str,
    pub subtitle: &'a str,
    pub summary: &'a str,
    pub registers: &'a [&'a str],
    pub frames: &'a [&'a str],
    pub qr_payload: &'a [u8],
    pub footer: &'a str,
}

/// Owned square QR module matrix (`true` = dark module, without quiet zone).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrBitmap {
    pub size: usize,
    pub version: usize,
    pub modules: Vec<bool>,
}

impl QrBitmap {
    pub fn get(&self, x: usize, y: usize) -> bool {
        x < self.size && y < self.size && self.modules[y * self.size + x]
    }
}

/// Render the bare-metal crash screen directly into a `0x00RRGGBB` buffer.
///
/// Never panics and never writes outside `(0..width, 0..height)` or `dst.len()`.
/// If `precomputed_qr` is `None` and `info.qr_payload` is non-empty, encodes the
/// QR code inline using the built-in zero-dep Level-M encoder (versions 1..=10,
/// up to 213 bytes).
pub fn render_crash_screen(
    dst: &mut [u32],
    width: u32,
    height: u32,
    stride: u32,
    info: &CrashScreenInfo<'_>,
    precomputed_qr: Option<(&[bool], usize)>,
) {
    if width == 0 || height == 0 || stride < width || dst.is_empty() {
        return;
    }

    let fb = Fb {
        width: width as usize,
        height: height as usize,
        stride: stride as usize,
    };

    // Full background fill.
    fb.fill_rect(dst, 0, 0, fb.width, fb.height, BG_COLOR);

    // Header banner.
    let header_h = if fb.height >= 240 { 52 } else { 24 }.min(fb.height);
    fb.fill_rect(dst, 0, 0, fb.width, header_h, HEADER_BG);
    let pad = if fb.width >= 640 { 16 } else { 8 };
    let title_y = if header_h >= 40 { 8 } else { 4 };
    fb.draw_text(
        dst,
        pad,
        title_y,
        fb.width.saturating_sub(pad),
        header_h,
        info.title,
        TEXT_PRIMARY,
    );
    if header_h >= 40 && !info.subtitle.is_empty() {
        fb.draw_text(
            dst,
            pad,
            title_y + GLYPH_HEIGHT + 4,
            fb.width.saturating_sub(pad),
            header_h,
            info.subtitle,
            TEXT_PRIMARY,
        );
    }

    // Footer bar.
    let footer_h = if fb.height >= 200 { 28 } else { 0 };
    let body_top = header_h + if fb.height >= 240 { 12 } else { 4 };
    let body_bottom = fb.height.saturating_sub(footer_h + 8);
    if footer_h > 0 {
        let fy = fb.height - footer_h;
        fb.fill_rect(dst, 0, fy, fb.width, footer_h, PANEL_BG);
        fb.fill_rect(dst, 0, fy, fb.width, 1, BORDER_COLOR);
        fb.draw_text(
            dst,
            pad,
            fy + (footer_h.saturating_sub(GLYPH_HEIGHT)) / 2,
            fb.width.saturating_sub(pad),
            fb.height,
            info.footer,
            TEXT_MUTED,
        );
    }

    if body_top >= body_bottom {
        return;
    }

    // Prepare QR bitmap (either supplied or encoded inline).
    let owned_qr = if precomputed_qr.is_none() && !info.qr_payload.is_empty() {
        encode_qr_matrix(info.qr_payload)
    } else {
        None
    };
    let qr_ref: Option<(&[bool], usize)> = match (precomputed_qr, owned_qr.as_ref()) {
        (Some((mods, sz)), _) if sz > 0 && mods.len() >= sz * sz => Some((mods, sz)),
        (_, Some(bm)) => Some((&bm.modules, bm.size)),
        _ => None,
    };

    // Reserve right-hand QR column when viewport is wide enough.
    let qr_col_w = if qr_ref.is_some() && fb.width >= 480 && (body_bottom - body_top) >= 140 {
        (fb.width / 3).clamp(180, 340)
    } else {
        0
    };
    let left_x = pad;
    let left_right = if qr_col_w > 0 {
        fb.width.saturating_sub(pad + qr_col_w + pad)
    } else {
        fb.width.saturating_sub(pad)
    };

    // Paint QR panel on the right.
    if let (Some((mods, qr_size)), true) = (qr_ref, qr_col_w > 0) {
        let qx = left_right + pad;
        let qy = body_top;
        let qw = qr_col_w;
        let qh = body_bottom.saturating_sub(body_top).min(qw + 40);
        fb.fill_rect(dst, qx, qy, qw, qh, PANEL_BG);
        fb.stroke_rect(dst, qx, qy, qw, qh, BORDER_COLOR);

        // 4-module quiet zone on each side = qr_size + 8 total cells.
        let cells = qr_size + 8;
        let avail_side = qw.saturating_sub(16).min(qh.saturating_sub(36));
        let pitch = (avail_side / cells).max(1);
        let side = pitch * cells;
        if side <= qw.saturating_sub(8) && side <= qh.saturating_sub(24) {
            let ox = qx + (qw - side) / 2;
            let oy = qy + 8;
            // White quiet zone + light background.
            fb.fill_rect(dst, ox, oy, side, side, QR_LIGHT);
            for my in 0..qr_size {
                for mx in 0..qr_size {
                    if mods[my * qr_size + mx] {
                        let px = ox + (mx + 4) * pitch;
                        let py = oy + (my + 4) * pitch;
                        fb.fill_rect(dst, px, py, pitch, pitch, QR_DARK);
                    }
                }
            }
            let cap_y = oy + side + 6;
            if cap_y + GLYPH_HEIGHT <= qy + qh {
                fb.draw_text(dst, qx + 8, cap_y, qx + qw - 8, qy + qh, "SCAN CRASH QR", TEXT_MUTED);
            }
        }
    }

    // Left column: Summary, Registers, Backtrace.
    let mut y = body_top;
    let line_step = GLYPH_HEIGHT + 3;

    if !info.summary.is_empty() && y + GLYPH_HEIGHT <= body_bottom {
        fb.draw_text(dst, left_x, y, left_right, body_bottom, "SUMMARY", TEXT_ACCENT);
        y += line_step;
        if y + GLYPH_HEIGHT <= body_bottom {
            fb.draw_text(dst, left_x, y, left_right, body_bottom, info.summary, TEXT_PRIMARY);
            y += line_step + 6;
        }
    }

    if !info.registers.is_empty() && y + GLYPH_HEIGHT <= body_bottom {
        fb.draw_text(dst, left_x, y, left_right, body_bottom, "REGISTERS", TEXT_ACCENT);
        y += line_step;
        let left_w = left_right.saturating_sub(left_x);
        let two_col = left_w >= 520;
        let mid_x = left_x + left_w / 2;
        if two_col {
            let mut i = 0;
            while i < info.registers.len() && y + GLYPH_HEIGHT <= body_bottom {
                fb.draw_text(dst, left_x, y, mid_x.saturating_sub(8), body_bottom, info.registers[i], TEXT_PRIMARY);
                if i + 1 < info.registers.len() {
                    fb.draw_text(dst, mid_x, y, left_right, body_bottom, info.registers[i + 1], TEXT_PRIMARY);
                }
                y += line_step;
                i += 2;
            }
        } else {
            for &reg in info.registers {
                if y + GLYPH_HEIGHT > body_bottom {
                    break;
                }
                fb.draw_text(dst, left_x, y, left_right, body_bottom, reg, TEXT_PRIMARY);
                y += line_step;
            }
        }
        y += 6;
    }

    if !info.frames.is_empty() && y + GLYPH_HEIGHT <= body_bottom {
        fb.draw_text(dst, left_x, y, left_right, body_bottom, "BACKTRACE", TEXT_ACCENT);
        y += line_step;
        for &frame in info.frames {
            if y + GLYPH_HEIGHT > body_bottom {
                break;
            }
            fb.draw_text(dst, left_x, y, left_right, body_bottom, frame, TEXT_PRIMARY);
            y += line_step;
        }
    }
}

struct Fb {
    width: usize,
    height: usize,
    stride: usize,
}

impl Fb {
    fn fill_rect(&self, dst: &mut [u32], x: usize, y: usize, w: usize, h: usize, color: u32) {
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        if x >= x1 || y >= y1 {
            return;
        }
        for row in y..y1 {
            let row_start = match row.checked_mul(self.stride).and_then(|r| r.checked_add(x)) {
                Some(v) => v,
                None => return,
            };
            let row_end = row_start.saturating_add(x1 - x);
            if row_end > dst.len() {
                if row_start < dst.len() {
                    dst[row_start..].fill(color);
                }
                return;
            }
            dst[row_start..row_end].fill(color);
        }
    }

    fn stroke_rect(&self, dst: &mut [u32], x: usize, y: usize, w: usize, h: usize, color: u32) {
        if w == 0 || h == 0 {
            return;
        }
        self.fill_rect(dst, x, y, w, 1, color);
        self.fill_rect(dst, x, y + h - 1, w, 1, color);
        self.fill_rect(dst, x, y, 1, h, color);
        self.fill_rect(dst, x + w - 1, y, 1, h, color);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &self,
        dst: &mut [u32],
        x: usize,
        y: usize,
        max_x: usize,
        max_y: usize,
        text: &str,
        fg: u32,
    ) {
        let clip_x = max_x.min(self.width);
        let clip_y = max_y.min(self.height);
        if x >= clip_x || y >= clip_y {
            return;
        }
        let mut pen = x;
        for ch in text.bytes() {
            if pen >= clip_x {
                break;
            }
            for row in 0..GLYPH_HEIGHT {
                let py = y + row;
                if py >= clip_y {
                    break;
                }
                let bits = glyph_row(ch, row);
                if bits == 0 {
                    continue;
                }
                let line = match py.checked_mul(self.stride) {
                    Some(v) => v,
                    None => return,
                };
                for col in 0..GLYPH_WIDTH {
                    let px = pen + col;
                    if px >= clip_x {
                        break;
                    }
                    if bits & (0x80u8 >> col) != 0 {
                        let idx = line + px;
                        if idx < dst.len() {
                            dst[idx] = fg;
                        }
                    }
                }
            }
            pen = pen.saturating_add(GLYPH_WIDTH);
        }
    }
}

// ---------------------------------------------------------------------------
// Compact zero-dependency ISO/IEC 18004 Level-M QR encoder (v1..=v10, <=213 B)
// ---------------------------------------------------------------------------

const QR_MAX_VERSION: usize = 10;

/// `(ec_per_block, (g1_blocks, g1_data_cw), (g2_blocks, g2_data_cw))` at Level M.
const QR_BLOCKS_M: [(usize, (usize, usize), (usize, usize)); QR_MAX_VERSION] = [
    (10, (1, 16), (0, 0)),
    (16, (1, 28), (0, 0)),
    (26, (1, 44), (0, 0)),
    (18, (2, 32), (0, 0)),
    (24, (2, 43), (0, 0)),
    (16, (4, 27), (0, 0)),
    (18, (4, 31), (0, 0)),
    (22, (2, 38), (2, 39)),
    (22, (3, 36), (2, 37)),
    (26, (4, 43), (1, 44)),
];

const QR_ALIGN: [&[usize]; QR_MAX_VERSION] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
];

fn qr_byte_capacity(version: usize) -> usize {
    let (_, g1, g2) = QR_BLOCKS_M[version - 1];
    let data_cw = g1.0 * g1.1 + g2.0 * g2.1;
    let count_bits = if version <= 9 { 8 } else { 16 };
    (data_cw * 8 - 4 - count_bits) / 8
}

/// Encode `data` as an ISO/IEC 18004 byte-mode Level-M QR symbol (versions 1..=10, up to 213 B).
pub fn encode_qr_matrix(data: &[u8]) -> Option<QrBitmap> {
    let version = (1..=QR_MAX_VERSION).find(|&v| data.len() <= qr_byte_capacity(v))?;
    let cw = qr_interleave(version, &qr_data_codewords(version, data));
    let size = 17 + 4 * version;
    let mut dark = vec![false; size * size];
    let mut func = vec![false; size * size];

    qr_draw_functions(&mut dark, &mut func, size, version);
    qr_place_data(&mut dark, &func, size, &cw);

    // Mask 0 `(x + y) % 2 == 0` is deterministic and valid for every QR decoder;
    // try masks 0..=7 and pick lowest simple balance + run score for best scan contrast.
    let mut best_score = u32::MAX;
    let mut best_dark = Vec::new();
    for mask in 0..8u8 {
        let mut candidate = dark.clone();
        qr_apply_mask(&mut candidate, &func, size, mask);
        qr_draw_format(&mut candidate, &mut func, size, mask);
        let score = qr_mask_score(&candidate, size);
        if score < best_score {
            best_score = score;
            best_dark = candidate;
        }
    }

    Some(QrBitmap {
        size,
        version,
        modules: best_dark,
    })
}

fn qr_push_bits(bytes: &mut Vec<u8>, bit_len: &mut usize, val: u32, count: usize) {
    for i in (0..count).rev() {
        if *bit_len % 8 == 0 {
            bytes.push(0);
        }
        if (val >> i) & 1 != 0 {
            if let Some(last) = bytes.last_mut() {
                *last |= 0x80 >> (*bit_len % 8);
            }
        }
        *bit_len += 1;
    }
}

fn qr_data_codewords(version: usize, data: &[u8]) -> Vec<u8> {
    let (_, g1, g2) = QR_BLOCKS_M[version - 1];
    let cap = g1.0 * g1.1 + g2.0 * g2.1;
    let mut bytes = Vec::with_capacity(cap);
    let mut bit_len = 0usize;
    qr_push_bits(&mut bytes, &mut bit_len, 0b0100, 4);
    qr_push_bits(&mut bytes, &mut bit_len, data.len() as u32, if version <= 9 { 8 } else { 16 });
    for &b in data {
        qr_push_bits(&mut bytes, &mut bit_len, b as u32, 8);
    }
    let term = (cap * 8 - bit_len).min(4);
    qr_push_bits(&mut bytes, &mut bit_len, 0, term);
    while bit_len % 8 != 0 {
        qr_push_bits(&mut bytes, &mut bit_len, 0, 1);
    }
    let pad = [0xECu8, 0x11u8];
    let mut pi = 0usize;
    while bytes.len() < cap {
        bytes.push(pad[pi & 1]);
        pi += 1;
    }
    bytes
}

fn gf_mul(a: u8, b: u8) -> u8 {
    let mut r = 0u32;
    for i in (0..8).rev() {
        r = (r << 1) ^ ((r >> 7) * 0x11D);
        r ^= ((b as u32 >> i) & 1) * a as u32;
    }
    r as u8
}

fn rs_remainder(data: &[u8], degree: usize) -> Vec<u8> {
    let mut gen = vec![0u8; degree];
    gen[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            gen[j] = gf_mul(gen[j], root);
            if j + 1 < degree {
                gen[j] ^= gen[j + 1];
            }
        }
        root = gf_mul(root, 2);
    }
    let mut rem = vec![0u8; degree];
    for &b in data {
        let factor = b ^ rem.remove(0);
        rem.push(0);
        for (r, &g) in rem.iter_mut().zip(&gen) {
            *r ^= gf_mul(g, factor);
        }
    }
    rem
}

fn qr_interleave(version: usize, data: &[u8]) -> Vec<u8> {
    let (ec, g1, g2) = QR_BLOCKS_M[version - 1];
    let mut blocks: Vec<(&[u8], Vec<u8>)> = Vec::with_capacity(g1.0 + g2.0);
    let mut at = 0usize;
    for (count, len) in [g1, g2] {
        for _ in 0..count {
            let chunk = &data[at..at + len];
            at += len;
            blocks.push((chunk, rs_remainder(chunk, ec)));
        }
    }
    let longest = blocks.iter().map(|(d, _)| d.len()).max().unwrap_or(0);
    let mut out = Vec::with_capacity(data.len() + blocks.len() * ec);
    for i in 0..longest {
        for (d, _) in &blocks {
            if let Some(&b) = d.get(i) {
                out.push(b);
            }
        }
    }
    for i in 0..ec {
        for (_, e) in &blocks {
            out.push(e[i]);
        }
    }
    out
}

fn qr_set(dark: &mut [bool], func: &mut [bool], size: usize, x: usize, y: usize, v: bool) {
    let idx = y * size + x;
    dark[idx] = v;
    func[idx] = true;
}

fn qr_draw_functions(dark: &mut [bool], func: &mut [bool], size: usize, version: usize) {
    for i in 0..size {
        qr_set(dark, func, size, 6, i, i % 2 == 0);
        qr_set(dark, func, size, i, 6, i % 2 == 0);
    }
    for (cx, cy) in [(3i32, 3i32), (size as i32 - 4, 3), (3, size as i32 - 4)] {
        for dy in -4..=4 {
            for dx in -4..=4 {
                let (x, y) = (cx + dx, cy + dy);
                if x >= 0 && y >= 0 && (x as usize) < size && (y as usize) < size {
                    let dist = dx.abs().max(dy.abs());
                    qr_set(dark, func, size, x as usize, y as usize, dist != 2 && dist != 4);
                }
            }
        }
    }
    let centres = QR_ALIGN[version - 1];
    for (i, &cy) in centres.iter().enumerate() {
        for (j, &cx) in centres.iter().enumerate() {
            let last = centres.len() - 1;
            if (i == 0 && j == 0) || (i == 0 && j == last) || (i == last && j == 0) {
                continue;
            }
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let dist = dx.abs().max(dy.abs());
                    qr_set(dark, func, size, (cx as i32 + dx) as usize, (cy as i32 + dy) as usize, dist != 1);
                }
            }
        }
    }
    qr_draw_format(dark, func, size, 0);
    qr_set(dark, func, size, 8, size - 8, true);
    if version >= 7 {
        let mut rem = version as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ ((rem >> 11) * 0x1F25);
        }
        let bits = ((version as u32) << 12) | rem;
        for i in 0..18 {
            let v = (bits >> i) & 1 == 1;
            let a = size - 11 + i % 3;
            let b = i / 3;
            qr_set(dark, func, size, a, b, v);
            qr_set(dark, func, size, b, a, v);
        }
    }
}

fn qr_draw_format(dark: &mut [bool], func: &mut [bool], size: usize, mask: u8) {
    let data = mask as u32; // Level M = 0b00
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ ((rem >> 9) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let bit = |i: usize| (bits >> i) & 1 == 1;
    for i in 0..=5 {
        qr_set(dark, func, size, 8, i, bit(i));
    }
    qr_set(dark, func, size, 8, 7, bit(6));
    qr_set(dark, func, size, 8, 8, bit(7));
    qr_set(dark, func, size, 7, 8, bit(8));
    for i in 9..15 {
        qr_set(dark, func, size, 14 - i, 8, bit(i));
    }
    for i in 0..8 {
        qr_set(dark, func, size, size - 1 - i, 8, bit(i));
    }
    for i in 8..15 {
        qr_set(dark, func, size, 8, size - 15 + i, bit(i));
    }
    qr_set(dark, func, size, 8, size - 8, true);
}

fn qr_place_data(dark: &mut [bool], func: &[bool], size: usize, codewords: &[u8]) {
    let n = size as i32;
    let total_bits = codewords.len() * 8;
    let mut i = 0usize;
    let mut right = n - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for vert in 0..n {
            for j in 0..2 {
                let x = (right - j) as usize;
                let upward = ((right + 1) & 2) == 0;
                let y = if upward { n - 1 - vert } else { vert } as usize;
                let idx = y * size + x;
                if !func[idx] && i < total_bits {
                    dark[idx] = (codewords[i / 8] >> (7 - i % 8)) & 1 == 1;
                    i += 1;
                }
            }
        }
        right -= 2;
    }
}

fn qr_apply_mask(dark: &mut [bool], func: &[bool], size: usize, mask: u8) {
    for y in 0..size {
        for x in 0..size {
            let flip = match mask {
                0 => (x + y) % 2 == 0,
                1 => y % 2 == 0,
                2 => x % 3 == 0,
                3 => (x + y) % 3 == 0,
                4 => (x / 3 + y / 2) % 2 == 0,
                5 => x * y % 2 + x * y % 3 == 0,
                6 => (x * y % 2 + x * y % 3) % 2 == 0,
                _ => ((x + y) % 2 + x * y % 3) % 2 == 0,
            };
            let idx = y * size + x;
            if flip && !func[idx] {
                dark[idx] ^= true;
            }
        }
    }
}

fn qr_mask_score(dark: &[bool], size: usize) -> u32 {
    let mut score = 0u32;
    for y in 0..size {
        let mut run = 1u32;
        for x in 1..size {
            if dark[y * size + x] == dark[y * size + x - 1] {
                run += 1;
            } else {
                if run >= 5 {
                    score += 3 + (run - 5);
                }
                run = 1;
            }
        }
        if run >= 5 {
            score += 3 + (run - 5);
        }
    }
    let dark_cnt = dark.iter().filter(|&&d| d).count() as i64;
    let total = (size * size) as i64;
    let dev = ((dark_cnt * 20 - total * 10).abs() / total.max(1)) as u32;
    score + dev * 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_screen_fb_render_clips_cleanly_at_small_and_4k() {
        let regs = [
            "PC/RIP:  0xffffffff8012ab34",
            "CR2/FAR: 0x0000000000000018",
            "SP:      0xffff80000008ff10",
            "FP:      0xffff80000008ff80",
        ];
        let frames = [
            "#00 0xffffffff8012ab34 (+0x12ab34) kernel::mm::page_fault",
            "#01 0xffffffff80129010 (+0x129010) kernel::arch::x86_64::idt::dispatch",
            "#02 0xffffffff80104400 (+0x104400) kernel::main::kernel_entry",
        ];
        let payload = b"MKPCRASH1|s=F|sl=A|ep=42|v=14|pc=ffffffff8012ab34|cr2=18|bt=12ab34,129010,104400|crc=deadbeef";
        let info = CrashScreenInfo {
            title: "KERNEL FAULT: #PF Page Fault",
            subtitle: "Slot A | Epoch 42 | Domain 0 | Vector 14",
            summary: "Unhandled page fault while dereferencing null driver queue",
            registers: &regs,
            frames: &frames,
            qr_payload: payload,
            footer: "Scan QR code for crash dump | Rebooting or hold power to recover",
        };

        // 1. Small 640x480 with padded stride (stride > width): padding sentinel must remain untouched.
        let (w, h, stride) = (640u32, 480u32, 656u32);
        let sentinel = 0x00A5_5A5Au32;
        let mut fb_small = vec![sentinel; (stride * h) as usize];
        render_crash_screen(&mut fb_small, w, h, stride, &info, None);
        assert_eq!(fb_small[0], HEADER_BG, "header banner should paint crimson");
        assert!(fb_small.iter().any(|&px| px == QR_LIGHT), "QR quiet zone must be painted");
        assert!(fb_small.iter().any(|&px| px == QR_DARK), "QR dark modules must be painted");
        assert!(fb_small.iter().any(|&px| px == TEXT_PRIMARY), "text glyphs must be painted");
        for row in 0..h as usize {
            for col in w as usize..stride as usize {
                assert_eq!(
                    fb_small[row * stride as usize + col],
                    sentinel,
                    "stride padding must never be overwritten at ({col}, {row})"
                );
            }
        }

        // 2. 1920x1080 Full HD.
        let mut fb_hd = vec![0u32; 1920 * 1080];
        render_crash_screen(&mut fb_hd, 1920, 1080, 1920, &info, None);
        assert_eq!(fb_hd[0], HEADER_BG);
        assert!(fb_hd.iter().any(|&px| px == QR_LIGHT));
        assert!(fb_hd.iter().any(|&px| px == QR_DARK));

        // 3. 3840x2160 4K UHD.
        let mut fb_4k = vec![0u32; 3840 * 2160];
        render_crash_screen(&mut fb_4k, 3840, 2160, 3840, &info, None);
        assert_eq!(fb_4k[0], HEADER_BG);
        assert!(fb_4k.iter().any(|&px| px == QR_LIGHT));
        assert!(fb_4k.iter().any(|&px| px == QR_DARK));

        // 4. Tiny / degenerate viewports and truncated buffers never panic.
        let mut tiny = vec![0u32; 64 * 32];
        render_crash_screen(&mut tiny, 64, 32, 64, &info, None);
        let mut short_buf = vec![0u32; 100];
        render_crash_screen(&mut short_buf, 640, 480, 640, &info, None);
        render_crash_screen(&mut [], 0, 0, 0, &info, None);

        // 5. Inline QR encoder handles max 200-byte payload cleanly.
        let max_payload = vec![b'A'; 200];
        let qr = encode_qr_matrix(&max_payload).expect("200-byte payload encodes");
        assert_eq!(qr.version, 10);
        assert_eq!(qr.size, 57);
        assert!(qr.get(3, 3), "top-left finder center is dark");
    }
}
