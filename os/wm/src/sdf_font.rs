// SPDX-License-Identifier: MIT OR Apache-2.0
//! Zero-dependency, `no_std` TrueType (`glyf`) analytical Signed-Distance-Field (SDF) font atlas.
//!
//! Parses standard TrueType SFNT tables (`head`, `hhea`, `hmtx`, `cmap` format 4, `loca`, `glyf`
//! simple + composite outlines) in pure safe Rust (`#![forbid(unsafe_code)]`), flattens quadratic
//! Bezier contours into directed segments, and computes exact subpixel analytical point-to-segment
//! signed distances (nonzero winding rule) into a `512x512` `R8G8B8A8Unorm` linear GPU texture.
#![forbid(unsafe_code)]

#[cfg(all(feature = "no_std", not(test)))]
use alloc::{vec, vec::Vec};
#[cfg(not(all(feature = "no_std", not(test))))]
use std::{vec, vec::Vec};

pub const ATLAS_WIDTH: u32 = 512;
pub const ATLAS_HEIGHT: u32 = 512;
pub const ATLAS_STRIDE: u32 = ATLAS_WIDTH * 4;
pub const ATLAS_BYTES: usize = (ATLAS_STRIDE * ATLAS_HEIGHT) as usize;

const GRID_COLS: usize = 10;
const CELL_PX: usize = 50;
const FIRST_CHAR: u8 = 32;
const LAST_CHAR: u8 = 126;
const GLYPH_COUNT: usize = (LAST_CHAR - FIRST_CHAR + 1) as usize;
const SDF_SPREAD: f32 = 4.0;
const BASE_ATLAS_EM_PX: f32 = 28.0;
const MAX_GLYPH_INNER_PX: f32 = 36.0;
const TIGHT_MARGIN_PX: f32 = 3.0;

#[inline]
fn be_u16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

#[inline]
fn be_i16(b: &[u8], at: usize) -> Option<i16> {
    Some(i16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

#[inline]
fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Pure-Rust `no_std` IEEE-754 `f32` square root accurate to < 1 ULP for non-negative inputs.
#[inline]
fn sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut y = f32::from_bits((x.to_bits() >> 1) + 0x1fc0_0000);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    y = 0.5 * (y + x / y);
    0.5 * (y + x / y)
}

#[inline]
fn floor_nonneg(v: f32) -> usize {
    if v <= 0.0 { 0 } else { v as usize }
}

#[inline]
fn ceil_nonneg(v: f32) -> usize {
    if v <= 0.0 {
        return 0;
    }
    let i = v as usize;
    if (i as f32) < v { i + 1 } else { i }
}

#[derive(Clone, Copy)]
struct TtfTables<'a> {
    data: &'a [u8],
    head: usize,
    hmtx: usize,
    cmap_fmt4: usize,
    loca: usize,
    glyf: usize,
    glyf_len: usize,
    units_per_em: u16,
    ascender: i16,
    descender: i16,
    num_hmetrics: u16,
    loca_long: bool,
}

impl<'a> TtfTables<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let sfnt = be_u32(data, 0)?;
        if sfnt != 0x0001_0000 && sfnt != 0x7472_7565 {
            return None;
        }
        let ntables = be_u16(data, 4)? as usize;
        let mut head = None;
        let mut hhea = None;
        let mut hmtx = None;
        let mut cmap = None;
        let mut loca = None;
        let mut glyf = None;
        let mut glyf_len = 0usize;
        for i in 0..ntables {
            let rec = 12 + i * 16;
            let tag = data.get(rec..rec + 4)?;
            let off = be_u32(data, rec + 8)? as usize;
            let len = be_u32(data, rec + 12)? as usize;
            if off.checked_add(len)? > data.len() {
                return None;
            }
            match tag {
                b"head" => head = Some(off),
                b"hhea" => hhea = Some(off),
                b"hmtx" => hmtx = Some(off),
                b"cmap" => cmap = Some(off),
                b"loca" => loca = Some(off),
                b"glyf" => {
                    glyf = Some(off);
                    glyf_len = len;
                }
                _ => {}
            }
        }
        let head = head?;
        let hhea = hhea?;
        let hmtx = hmtx?;
        let cmap = cmap?;
        let loca = loca?;
        let glyf = glyf?;

        let units_per_em = be_u16(data, head + 18)?;
        if units_per_em == 0 {
            return None;
        }
        let loca_long = be_i16(data, head + 50)? != 0;
        let ascender = be_i16(data, hhea + 4)?;
        let descender = be_i16(data, hhea + 6)?;
        let num_hmetrics = be_u16(data, hhea + 34)?;
        if num_hmetrics == 0 {
            return None;
        }

        // Locate a Unicode BMP Format 4 subtable inside `cmap`.
        let sub_count = be_u16(data, cmap + 2)? as usize;
        let mut cmap_fmt4 = None;
        for i in 0..sub_count {
            let rec = cmap + 4 + i * 8;
            let platform = be_u16(data, rec)?;
            let encoding = be_u16(data, rec + 2)?;
            let sub = cmap.checked_add(be_u32(data, rec + 4)? as usize)?;
            if be_u16(data, sub)? == 4 {
                if platform == 3 && encoding == 1 {
                    cmap_fmt4 = Some(sub);
                    break;
                }
                if cmap_fmt4.is_none() && (platform == 0 || platform == 3) {
                    cmap_fmt4 = Some(sub);
                }
            }
        }
        let cmap_fmt4 = cmap_fmt4?;

        Some(Self {
            data,
            head,
            hmtx,
            cmap_fmt4,
            loca,
            glyf,
            glyf_len,
            units_per_em,
            ascender,
            descender,
            num_hmetrics,
            loca_long,
        })
    }

    fn glyph_index(&self, cp: u16) -> Option<u16> {
        let sub = self.cmap_fmt4;
        let seg_count = (be_u16(self.data, sub + 6)? / 2) as usize;
        let end_off = sub + 14;
        let start_off = end_off + seg_count * 2 + 2;
        let delta_off = start_off + seg_count * 2;
        let range_off = delta_off + seg_count * 2;
        for i in 0..seg_count {
            let end_c = be_u16(self.data, end_off + i * 2)?;
            if cp > end_c {
                continue;
            }
            let start_c = be_u16(self.data, start_off + i * 2)?;
            if cp < start_c {
                return None;
            }
            let delta = be_i16(self.data, delta_off + i * 2)? as u16;
            let ro_pos = range_off + i * 2;
            let ro = be_u16(self.data, ro_pos)? as usize;
            let gid = if ro == 0 {
                cp.wrapping_add(delta)
            } else {
                let idx_pos = ro_pos + ro + usize::from(cp - start_c) * 2;
                let g = be_u16(self.data, idx_pos)?;
                if g == 0 {
                    return None;
                }
                g.wrapping_add(delta)
            };
            return Some(gid);
        }
        None
    }

    fn advance_width(&self, gid: u16) -> u16 {
        let idx = usize::from(gid).min(usize::from(self.num_hmetrics) - 1);
        be_u16(self.data, self.hmtx + idx * 4).unwrap_or(self.units_per_em / 2)
    }

    fn glyph_slice(&self, gid: u16) -> Option<&'a [u8]> {
        let g = usize::from(gid);
        let (off0, off1) = if self.loca_long {
            (
                be_u32(self.data, self.loca + g * 4)? as usize,
                be_u32(self.data, self.loca + (g + 1) * 4)? as usize,
            )
        } else {
            (
                usize::from(be_u16(self.data, self.loca + g * 2)?) * 2,
                usize::from(be_u16(self.data, self.loca + (g + 1) * 2)?) * 2,
            )
        };
        if off0 >= off1 || off1 > self.glyf_len {
            return None;
        }
        self.data.get(self.glyf + off0..self.glyf + off1)
    }

    fn glyph_bbox(&self, gid: u16) -> Option<[f32; 4]> {
        let s = self.glyph_slice(gid)?;
        let x0 = f32::from(be_i16(s, 2)?);
        let y0 = f32::from(be_i16(s, 4)?);
        let x1 = f32::from(be_i16(s, 6)?);
        let y1 = f32::from(be_i16(s, 8)?);
        Some([x0, y0, x1, y1])
    }

    fn outline_glyph(&self, gid: u16, xform: [f32; 6], depth: u8, segs: &mut Vec<Segment>) {
        if depth > 4 {
            return;
        }
        let Some(s) = self.glyph_slice(gid) else {
            return;
        };
        let Some(num_contours) = be_i16(s, 0) else {
            return;
        };
        if num_contours > 0 {
            self.outline_simple(s, num_contours as usize, xform, segs);
        } else if num_contours < 0 {
            self.outline_composite(s, xform, depth + 1, segs);
        }
    }

    fn outline_simple(&self, s: &[u8], num_contours: usize, xf: [f32; 6], segs: &mut Vec<Segment>) {
        let mut end_pts = Vec::with_capacity(num_contours);
        let mut p = 10usize;
        for _ in 0..num_contours {
            let Some(e) = be_u16(s, p) else { return };
            end_pts.push(usize::from(e));
            p += 2;
        }
        let num_pts = end_pts.last().copied().unwrap_or(0) + 1;
        let Some(instr_len) = be_u16(s, p) else { return };
        p += 2 + usize::from(instr_len);

        // Decode point flags with repeat expansion (`0x08`).
        let mut flags = Vec::with_capacity(num_pts);
        while flags.len() < num_pts {
            let Some(&f) = s.get(p) else { return };
            p += 1;
            flags.push(f);
            if f & 0x08 != 0 {
                let Some(&rep) = s.get(p) else { return };
                p += 1;
                for _ in 0..rep {
                    if flags.len() >= num_pts {
                        break;
                    }
                    flags.push(f);
                }
            }
        }

        // Decode relative X coordinates.
        let mut xs = Vec::with_capacity(num_pts);
        let mut x = 0i32;
        for &f in &flags {
            if f & 0x02 != 0 {
                let Some(&dx) = s.get(p) else { return };
                p += 1;
                x += if f & 0x10 != 0 { i32::from(dx) } else { -i32::from(dx) };
            } else if f & 0x10 == 0 {
                let Some(dx) = be_i16(s, p) else { return };
                p += 2;
                x += i32::from(dx);
            }
            xs.push(x as f32);
        }

        // Decode relative Y coordinates.
        let mut ys = Vec::with_capacity(num_pts);
        let mut y = 0i32;
        for &f in &flags {
            if f & 0x04 != 0 {
                let Some(&dy) = s.get(p) else { return };
                p += 1;
                y += if f & 0x20 != 0 { i32::from(dy) } else { -i32::from(dy) };
            } else if f & 0x20 == 0 {
                let Some(dy) = be_i16(s, p) else { return };
                p += 2;
                y += i32::from(dy);
            }
            ys.push(y as f32);
        }

        let map_pt = |px: f32, py: f32| -> (f32, f32) {
            (xf[0] * px + xf[2] * py + xf[4], xf[1] * px + xf[3] * py + xf[5])
        };

        let mut start = 0usize;
        for &end in &end_pts {
            if end < start || end >= num_pts {
                start = end + 1;
                continue;
            }
            let len = end - start + 1;
            if len < 2 {
                start = end + 1;
                continue;
            }
            let pt = |k: usize| -> (f32, f32, bool) {
                let idx = start + (k % len);
                let (mx, my) = map_pt(xs[idx], ys[idx]);
                (mx, my, flags[idx] & 1 != 0)
            };

            // Determine contour starting on-curve anchor (or midpoint if all points are off-curve).
            let first_on = (0..len).find(|&k| flags[start + k] & 1 != 0);
            let (anchor_x, anchor_y, iter_start) = match first_on {
                Some(k) => {
                    let (ax, ay, _) = pt(k);
                    (ax, ay, k + 1)
                }
                None => {
                    let (x0, y0, _) = pt(0);
                    let (xl, yl, _) = pt(len - 1);
                    ((x0 + xl) * 0.5, (y0 + yl) * 0.5, 0)
                }
            };

            let mut cur = (anchor_x, anchor_y);
            let mut ctrl: Option<(f32, f32)> = None;
            let count = if first_on.is_some() { len - 1 } else { len };
            for step in 0..count {
                let (nx, ny, on) = pt(iter_start + step);
                if on {
                    if let Some((cx, cy)) = ctrl.take() {
                        push_quad(segs, cur.0, cur.1, cx, cy, nx, ny);
                    } else {
                        push_seg(segs, cur.0, cur.1, nx, ny);
                    }
                    cur = (nx, ny);
                } else if let Some((cx, cy)) = ctrl {
                    let mid = ((cx + nx) * 0.5, (cy + ny) * 0.5);
                    push_quad(segs, cur.0, cur.1, cx, cy, mid.0, mid.1);
                    cur = mid;
                    ctrl = Some((nx, ny));
                } else {
                    ctrl = Some((nx, ny));
                }
            }
            if let Some((cx, cy)) = ctrl.take() {
                push_quad(segs, cur.0, cur.1, cx, cy, anchor_x, anchor_y);
            } else {
                push_seg(segs, cur.0, cur.1, anchor_x, anchor_y);
            }
            start = end + 1;
        }
    }

    fn outline_composite(&self, s: &[u8], xf: [f32; 6], depth: u8, segs: &mut Vec<Segment>) {
        let mut p = 10usize;
        loop {
            let Some(flags) = be_u16(s, p) else { return };
            let Some(sub_gid) = be_u16(s, p + 2) else { return };
            p += 4;
            let (arg1, arg2) = if flags & 0x0001 != 0 {
                let (Some(a), Some(b)) = (be_i16(s, p), be_i16(s, p + 2)) else { return };
                p += 4;
                (f32::from(a), f32::from(b))
            } else {
                let (Some(&a), Some(&b)) = (s.get(p), s.get(p + 1)) else { return };
                p += 2;
                (f32::from(a as i8), f32::from(b as i8))
            };
            let (dx, dy) = if flags & 0x0002 != 0 { (arg1, arg2) } else { (0.0, 0.0) };
            let (mut a, mut b, mut c, mut d) = (1.0f32, 0.0f32, 0.0f32, 1.0f32);
            if flags & 0x0008 != 0 {
                let Some(sc) = be_i16(s, p) else { return };
                p += 2;
                a = f32::from(sc) / 16384.0;
                d = a;
            } else if flags & 0x0040 != 0 {
                let (Some(sx), Some(sy)) = (be_i16(s, p), be_i16(s, p + 2)) else { return };
                p += 4;
                a = f32::from(sx) / 16384.0;
                d = f32::from(sy) / 16384.0;
            } else if flags & 0x0080 != 0 {
                let (Some(m0), Some(m1), Some(m2), Some(m3)) =
                    (be_i16(s, p), be_i16(s, p + 2), be_i16(s, p + 4), be_i16(s, p + 6))
                else {
                    return;
                };
                p += 8;
                a = f32::from(m0) / 16384.0;
                b = f32::from(m1) / 16384.0;
                c = f32::from(m2) / 16384.0;
                d = f32::from(m3) / 16384.0;
            }
            let sub_xf = [
                xf[0] * a + xf[2] * b,
                xf[1] * a + xf[3] * b,
                xf[0] * c + xf[2] * d,
                xf[1] * c + xf[3] * d,
                xf[0] * dx + xf[2] * dy + xf[4],
                xf[1] * dx + xf[3] * dy + xf[5],
            ];
            self.outline_glyph(sub_gid, sub_xf, depth, segs);
            if flags & 0x0020 == 0 {
                break;
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Segment {
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
}

#[inline]
fn push_seg(segs: &mut Vec<Segment>, ax: f32, ay: f32, bx: f32, by: f32) {
    let dx = bx - ax;
    let dy = by - ay;
    if dx * dx + dy * dy > 1e-6 {
        segs.push(Segment { ax, ay, bx, by });
    }
}

fn push_quad(segs: &mut Vec<Segment>, x0: f32, y0: f32, x1: f32, y1: f32, x2: f32, y2: f32) {
    const STEPS: usize = 6;
    let mut px = x0;
    let mut py = y0;
    for step in 1..=STEPS {
        let t = step as f32 / STEPS as f32;
        let u = 1.0 - t;
        let nx = u * u * x0 + 2.0 * u * t * x1 + t * t * x2;
        let ny = u * u * y0 + 2.0 * u * t * y1 + t * t * y2;
        push_seg(segs, px, py, nx, ny);
        px = nx;
        py = ny;
    }
}

#[derive(Clone, Copy, Default)]
pub struct GlyphMetric {
    pub has_outline: bool,
    pub advance_em: f32,
    pub quad_x_em: f32,
    pub quad_y_em: f32,
    pub quad_w_em: f32,
    pub quad_h_em: f32,
    pub uv_rect: [f32; 4],
}

/// Baked `512x512` `R8G8B8A8Unorm` analytical TrueType SDF glyph atlas for ASCII `32..=126`.
pub struct SdfFontAtlas {
    pub pixels: Vec<u8>,
    pub ascender_em: f32,
    pub descender_em: f32,
    pub line_height_em: f32,
    glyphs: [GlyphMetric; GLYPH_COUNT],
}

impl SdfFontAtlas {
    /// Parses a TrueType (`.ttf`) font and computes exact analytical subpixel SDFs for ASCII `32..=126`.
    pub fn from_ttf(ttf_bytes: &[u8]) -> Option<Self> {
        let ttf = TtfTables::parse(ttf_bytes)?;
        let _ = ttf.head;
        let upem = f32::from(ttf.units_per_em);
        let ascender_em = f32::from(ttf.ascender) / upem;
        let descender_em = f32::from(ttf.descender) / upem;
        let line_height_em = ascender_em - descender_em;
        let base_scale = BASE_ATLAS_EM_PX / upem;

        let mut pixels = vec![0u8; ATLAS_BYTES];
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut glyphs = [GlyphMetric::default(); GLYPH_COUNT];
        let mut segs: Vec<Segment> = Vec::with_capacity(128);

        for idx in 0..GLYPH_COUNT {
            let cp = u16::from(FIRST_CHAR + idx as u8);
            let Some(gid) = ttf.glyph_index(cp) else {
                glyphs[idx].advance_em = 0.5;
                continue;
            };
            glyphs[idx].advance_em = f32::from(ttf.advance_width(gid)) / upem;

            let Some([x_min, y_min, x_max, y_max]) = ttf.glyph_bbox(gid) else {
                continue;
            };
            segs.clear();
            ttf.outline_glyph(gid, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0], 0, &mut segs);
            if segs.is_empty() {
                continue;
            }

            let bw = (x_max - x_min).max(1.0);
            let bh = (y_max - y_min).max(1.0);
            let max_dim = if bw > bh { bw } else { bh };
            let g_scale = base_scale.min(MAX_GLYPH_INNER_PX / max_dim);
            let gw_at = bw * g_scale;
            let gh_at = bh * g_scale;
            let pad_x = (CELL_PX as f32 - gw_at) * 0.5;
            let pad_y = (CELL_PX as f32 - gh_at) * 0.5;

            for s in &mut segs {
                s.ax = (s.ax - x_min) * g_scale + pad_x;
                s.ay = (y_max - s.ay) * g_scale + pad_y;
                s.bx = (s.bx - x_min) * g_scale + pad_x;
                s.by = (y_max - s.by) * g_scale + pad_y;
            }

            let rx0 = floor_nonneg(pad_x - TIGHT_MARGIN_PX).min(CELL_PX - 1);
            let rx1 = ceil_nonneg(pad_x + gw_at + TIGHT_MARGIN_PX).clamp(rx0 + 1, CELL_PX);
            let ry0 = floor_nonneg(pad_y - TIGHT_MARGIN_PX).min(CELL_PX - 1);
            let ry1 = ceil_nonneg(pad_y + gh_at + TIGHT_MARGIN_PX).clamp(ry0 + 1, CELL_PX);

            let cell_x0 = (idx % GRID_COLS) * CELL_PX;
            let cell_y0 = (idx / GRID_COLS) * CELL_PX;
            let inv_2spread = 0.5 / SDF_SPREAD;

            for ly in ry0..ry1 {
                let py = ly as f32 + 0.5;
                let row_base = (cell_y0 + ly) * ATLAS_STRIDE as usize;
                for lx in rx0..rx1 {
                    let px = lx as f32 + 0.5;
                    let mut min_d2 = f32::MAX;
                    let mut winding = 0i32;
                    for s in &segs {
                        let dx = s.bx - s.ax;
                        let dy = s.by - s.ay;
                        let len2 = dx * dx + dy * dy;
                        let t = if len2 > 1e-10 {
                            (((px - s.ax) * dx + (py - s.ay) * dy) / len2).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let cx = s.ax + dx * t - px;
                        let cy = s.ay + dy * t - py;
                        let d2 = cx * cx + cy * cy;
                        if d2 < min_d2 {
                            min_d2 = d2;
                        }
                        if s.ay <= py {
                            if s.by > py && dx * (py - s.ay) - (px - s.ax) * dy > 0.0 {
                                winding += 1;
                            }
                        } else if s.by <= py && dx * (py - s.ay) - (px - s.ax) * dy < 0.0 {
                            winding -= 1;
                        }
                    }
                    let dist = sqrt_f32(min_d2);
                    let signed = if winding != 0 { dist } else { -dist };
                    let norm = (0.5 + signed * inv_2spread).clamp(0.0, 1.0);
                    let v = (norm * 255.0 + 0.5) as u8;
                    let at = row_base + (cell_x0 + lx) * 4;
                    pixels[at] = v;
                    pixels[at + 1] = v;
                    pixels[at + 2] = v;
                    pixels[at + 3] = 255;
                }
            }

            let em_per_at = 1.0 / (g_scale * upem);
            let rw = (rx1 - rx0) as f32;
            let rh = (ry1 - ry0) as f32;
            let inv_w = 1.0 / ATLAS_WIDTH as f32;
            let inv_h = 1.0 / ATLAS_HEIGHT as f32;
            glyphs[idx] = GlyphMetric {
                has_outline: true,
                advance_em: glyphs[idx].advance_em,
                quad_x_em: x_min / upem - (pad_x - rx0 as f32) * em_per_at,
                quad_y_em: -(y_max / upem) - (pad_y - ry0 as f32) * em_per_at,
                quad_w_em: rw * em_per_at,
                quad_h_em: rh * em_per_at,
                uv_rect: [
                    (cell_x0 + rx0) as f32 * inv_w,
                    (cell_y0 + ry0) as f32 * inv_h,
                    rw * inv_w,
                    rh * inv_h,
                ],
            };
        }

        Some(Self { pixels, ascender_em, descender_em, line_height_em, glyphs })
    }

    #[inline]
    pub fn metric(&self, ch: char) -> GlyphMetric {
        let code = ch as u32;
        if (u32::from(FIRST_CHAR)..=u32::from(LAST_CHAR)).contains(&code) {
            self.glyphs[(code - u32::from(FIRST_CHAR)) as usize]
        } else {
            self.glyphs[(b'?' - FIRST_CHAR) as usize]
        }
    }

    /// Measures the horizontal advance width in screen pixels of `text` at `px_size`.
    pub fn measure_width(&self, px_size: f32, text: &str) -> f32 {
        let mut w = 0.0f32;
        for ch in text.chars() {
            w += self.metric(ch).advance_em * px_size;
        }
        w
    }

    /// Emits `SPLASH_TEXT` instance records (`[uv_rect(4), rect(4), color(4)]` — exact `SassDrawInfo`
    /// field order!) with `y` as the top of the text box (`baseline = y + ascender_em * px_size`).
    pub fn push_text(
        &self,
        out: &mut Vec<f32>,
        x: f32,
        y: f32,
        px_size: f32,
        color: [f32; 4],
        text: &str,
    ) -> f32 {
        let baseline = y + self.ascender_em * px_size;
        let mut pen_x = x;
        for ch in text.chars() {
            let m = self.metric(ch);
            if m.has_outline {
                out.extend_from_slice(&[
                    m.uv_rect[0],
                    m.uv_rect[1],
                    m.uv_rect[2],
                    m.uv_rect[3],
                    pen_x + m.quad_x_em * px_size,
                    baseline + m.quad_y_em * px_size,
                    m.quad_w_em * px_size,
                    m.quad_h_em * px_size,
                    color[0],
                    color[1],
                    color[2],
                    color[3],
                ]);
            }
            pen_x += m.advance_em * px_size;
        }
        pen_x - x
    }

    /// Emits text centered horizontally and optically centered vertically inside `[x, y, box_w, box_h]`.
    #[allow(clippy::too_many_arguments)]
    pub fn push_text_centered(
        &self,
        out: &mut Vec<f32>,
        x: f32,
        y: f32,
        box_w: f32,
        box_h: f32,
        px_size: f32,
        color: [f32; 4],
        text: &str,
    ) {
        let tw = self.measure_width(px_size, text);
        let cap_h = 0.72 * px_size;
        let baseline = y + (box_h + cap_h) * 0.5;
        let top_y = baseline - self.ascender_em * px_size;
        self.push_text(out, x + (box_w - tw) * 0.5, top_y, px_size, color, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IBM_PLEX_SANS: &[u8] =
        include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf");

    #[test]
    fn ibm_plex_sans_analytical_sdf_atlas_parses_and_distinguishes_inside_hole_outside() {
        let atlas = SdfFontAtlas::from_ttf(IBM_PLEX_SANS).expect("parse IBMPlexSans-Text.ttf");
        assert_eq!(atlas.pixels.len(), ATLAS_BYTES);
        assert!(atlas.ascender_em > 0.7 && atlas.ascender_em < 1.3);
        assert!(atlas.descender_em < -0.1 && atlas.descender_em > -0.6);

        // Space has advance but no outline; visible letters/digits have outlines and valid UVs.
        assert!(!atlas.metric(' ').has_outline);
        assert!(atlas.metric(' ').advance_em > 0.15);
        for ch in "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789.:-+/%*".chars() {
            let m = atlas.metric(ch);
            assert!(m.has_outline, "missing outline for {ch:?}");
            assert!(m.advance_em > 0.1, "zero advance for {ch:?}");
            assert!(m.uv_rect[0] >= 0.0 && m.uv_rect[0] + m.uv_rect[2] <= 1.0);
            assert!(m.uv_rect[1] >= 0.0 && m.uv_rect[1] + m.uv_rect[3] <= 1.0);
        }

        // Inspect glyph 'O': center hole MUST be outside (< 115), ring strokes MUST be inside (> 150)!
        let o = atlas.metric('O');
        let x0 = (o.uv_rect[0] * ATLAS_WIDTH as f32) as usize;
        let y0 = (o.uv_rect[1] * ATLAS_HEIGHT as f32) as usize;
        let w = (o.uv_rect[2] * ATLAS_WIDTH as f32) as usize;
        let h = (o.uv_rect[3] * ATLAS_HEIGHT as f32) as usize;
        let sample = |x: usize, y: usize| atlas.pixels[y * ATLAS_STRIDE as usize + x * 4];
        let center_hole = sample(x0 + w / 2, y0 + h / 2);
        let mut max_stroke = 0u8;
        let mut inside_px = 0usize;
        for y in y0..y0 + h {
            for x in x0..x0 + w {
                let v = sample(x, y);
                if v > max_stroke {
                    max_stroke = v;
                }
                if v > 135 {
                    inside_px += 1;
                }
            }
        }
        assert!(center_hole < 110, "'O' center hole must be outside, got {center_hole}");
        assert!(max_stroke > 155, "'O' ring stroke must be inside, got {max_stroke}");
        assert!(inside_px >= 60, "'O' should have solid stroke area, got {inside_px}");

        // Verify instance packing layout (`12 f32s` per non-space glyph).
        let mut inst = Vec::new();
        let w_px = atlas.push_text(&mut inst, 10.0, 20.0, 24.0, [1.0, 1.0, 1.0, 1.0], "M4 AGX");
        assert!(w_px > 40.0);
        assert_eq!(inst.len(), 5 * 12);
    }
}
