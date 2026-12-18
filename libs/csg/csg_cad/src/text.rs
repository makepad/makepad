//! Text as sketch regions and exact curves: glyph outlines from a TrueType/OpenType font
//! (single fonts, `.ttc` collections, and variable fonts), shaped with optical kerning,
//! tracking, line height, alignment, and full caret/selection layout metrics.

use crate::region::{regions_from_loops, Loop, Region, P2};
use crate::sketch::{Seg, Shape, Sketch, Tolerance};
use ttf_parser::GlyphId;

/// Reference to a font face (single font or `.ttc` face index) plus optional variation axes
/// (e.g. `wght` = 700.0).
#[derive(Clone, Copy, Debug)]
pub struct FontFaceRef<'a> {
    pub bytes: &'a [u8],
    pub index: u32,
    pub variations: &'a [(u32, f32)],
}

impl<'a> FontFaceRef<'a> {
    pub const fn bytes(bytes: &'a [u8]) -> Self {
        Self { bytes, index: 0, variations: &[] }
    }
}

/// How a block of text is laid out.
#[derive(Clone, Debug)]
pub struct TextStyle {
    /// Height of a capital letter (mm).
    pub cap_height: f64,
    /// Extra tracking between letters (mm); may be negative.
    pub spacing: f64,
    /// Line spacing as a factor of the cap height (for `\n`).
    pub line_height: f64,
    /// 0 left, 0.5 centre, 1 right (of the widest line), at x = 0.
    pub align: f64,
    /// 0 baseline at y = 0, 0.5 caps centred on y = 0.
    pub valign: f64,
    /// Enable optical pair kerning (`kern` / GPOS).
    pub kerning: bool,
    /// Render text in uppercase without mutating the source string.
    pub uppercase: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        TextStyle {
            cap_height: 5.0,
            spacing: 0.0,
            line_height: 1.6,
            align: 0.0,
            valign: 0.0,
            kerning: true,
            uppercase: false,
        }
    }
}

/// One positioned glyph in local text coordinates (mm).
#[derive(Clone, Copy, Debug)]
pub struct PlacedGlyph {
    pub gid: u16,
    pub x: f64,
    pub y: f64,
}

/// One laid-out line of text, including exact byte-offset → local X caret stops.
#[derive(Clone, Debug)]
pub struct TextLayoutLine {
    pub byte_start: usize,
    pub byte_end: usize,
    pub baseline_y: f64,
    pub x_start: f64,
    pub width: f64,
    /// Monotonic `(byte_offset_in_source_text, local_x)` stops for every character boundary on this line.
    pub caret_stops: Vec<(usize, f64)>,
    pub glyphs: Vec<PlacedGlyph>,
}

/// Complete shaped text layout used identically by 2D preview, B-rep extrusion, and inline 3D caret/selection.
#[derive(Clone, Debug)]
pub struct TextLayout {
    pub scale: f64,
    pub cap_height: f64,
    pub ascender: f64,
    pub descender: f64,
    pub line_step: f64,
    pub widest: f64,
    pub total_height: f64,
    pub y_top: f64,
    pub lines: Vec<TextLayoutLine>,
    pub missing: Vec<char>,
}

impl TextLayout {
    /// Local-space `[min, max]` box covering all lines (stays non-empty even for empty text).
    pub fn bounds(&self) -> (P2, P2) {
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let top_pad = self.ascender.max(self.cap_height);
        let bot_pad = self.descender.min(0.0);
        for line in &self.lines {
            let x0 = line.x_start;
            let x1 = line.x_start + line.width.max(self.cap_height * 0.55);
            min_x = min_x.min(x0);
            max_x = max_x.max(x1);
            min_y = min_y.min(line.baseline_y + bot_pad);
            max_y = max_y.max(line.baseline_y + top_pad);
        }
        if !min_x.is_finite() {
            let h = self.cap_height.max(1.0);
            return ([-h * 0.3, -h * 0.5], [h * 0.3, h * 0.5]);
        }
        ([min_x, min_y], [max_x, max_y])
    }

    fn line_index_for_byte(&self, byte_offset: usize) -> usize {
        for (i, line) in self.lines.iter().enumerate() {
            if byte_offset <= line.byte_end {
                return i;
            }
        }
        self.lines.len().saturating_sub(1)
    }

    fn caret_x_in_line(line: &TextLayoutLine, byte_offset: usize) -> f64 {
        if line.caret_stops.is_empty() {
            return line.x_start;
        }
        for &(b, x) in &line.caret_stops {
            if b >= byte_offset {
                return x;
            }
        }
        line.caret_stops.last().map_or(line.x_start + line.width, |&(_, x)| x)
    }

    /// Caret vertical segment `(bottom, top)` in local text mm for `byte_offset`.
    pub fn caret_segment(&self, byte_offset: usize) -> (P2, P2) {
        let Some(line) = self.lines.get(self.line_index_for_byte(byte_offset)) else {
            let h = self.cap_height.max(1.0);
            return ([0.0, -h * 0.5], [0.0, h * 0.5]);
        };
        let x = Self::caret_x_in_line(line, byte_offset);
        let y0 = line.baseline_y + (self.descender * 0.72).min(-self.cap_height * 0.18);
        let y1 = line.baseline_y + self.ascender.max(self.cap_height * 1.06);
        ([x, y0], [x, y1])
    }

    /// Selection highlight rectangles `(min, max)` in local text mm for byte range `a..b`.
    pub fn selection_rects(&self, a: usize, b: usize) -> Vec<(P2, P2)> {
        let (lo, hi) = (a.min(b), a.max(b));
        if lo == hi {
            return Vec::new();
        }
        let mut rects = Vec::new();
        for line in &self.lines {
            if hi < line.byte_start || lo > line.byte_end {
                continue;
            }
            if lo == line.byte_end && hi > line.byte_end {
                // Selection begins at the newline at the end of this line; show a thin newline pill.
                let x0 = Self::caret_x_in_line(line, line.byte_end);
                let x1 = x0 + self.cap_height * 0.25;
                let y0 = line.baseline_y + (self.descender * 0.65).min(-self.cap_height * 0.16);
                let y1 = line.baseline_y + self.ascender.max(self.cap_height * 1.06);
                rects.push(([x0, y0], [x1, y1]));
                continue;
            }
            if hi == line.byte_start {
                continue;
            }
            let s = lo.max(line.byte_start);
            let e = hi.min(line.byte_end);
            let x0 = Self::caret_x_in_line(line, s);
            let mut x1 = Self::caret_x_in_line(line, e);
            if hi > line.byte_end {
                x1 += self.cap_height * 0.25;
            }
            if (x1 - x0).abs() > 1e-6 {
                let y0 = line.baseline_y + (self.descender * 0.65).min(-self.cap_height * 0.16);
                let y1 = line.baseline_y + self.ascender.max(self.cap_height * 1.06);
                rects.push(([x0.min(x1), y0], [x0.max(x1), y1]));
            }
        }
        rects
    }

    /// Nearest character boundary byte offset for local point `[x, y]` (mm).
    pub fn byte_offset_at(&self, pt: P2) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let mid_y = |l: &TextLayoutLine| l.baseline_y + self.cap_height * 0.5;
        let line = self
            .lines
            .iter()
            .min_by(|a, b| (mid_y(a) - pt[1]).abs().total_cmp(&(mid_y(b) - pt[1]).abs()))
            .unwrap();
        line.caret_stops
            .iter()
            .min_by(|a, b| (a.1 - pt[0]).abs().total_cmp(&(b.1 - pt[0]).abs()))
            .map_or(line.byte_start, |&(b, _)| b)
    }

    /// Move `byte_offset` vertically by `delta_lines` while preserving horizontal column `desired_x`.
    /// Returns `(new_byte_offset, preserved_x)`.
    pub fn move_vertical(&self, byte_offset: usize, delta_lines: isize, desired_x: Option<f64>) -> (usize, f64) {
        if self.lines.is_empty() {
            return (0, 0.0);
        }
        let cur = self.line_index_for_byte(byte_offset);
        let x = desired_x.unwrap_or_else(|| Self::caret_x_in_line(&self.lines[cur], byte_offset));
        let next_i = (cur as isize + delta_lines).clamp(0, self.lines.len().saturating_sub(1) as isize) as usize;
        if next_i == cur {
            let edge = if delta_lines < 0 {
                self.lines[cur].byte_start
            } else {
                self.lines[cur].byte_end
            };
            return (edge, x);
        }
        let target = &self.lines[next_i];
        let b = target
            .caret_stops
            .iter()
            .min_by(|a, b| (a.1 - x).abs().total_cmp(&(b.1 - x).abs()))
            .map_or(target.byte_start, |&(b, _)| b);
        (b, x)
    }
}

struct Flatten {
    loops: Vec<Loop>,
    cur: Loop,
    at: P2,
    scale: f64,
    dx: f64,
    dy: f64,
    steps: usize,
}

impl Flatten {
    fn p(&self, x: f32, y: f32) -> P2 {
        [x as f64 * self.scale + self.dx, y as f64 * self.scale + self.dy]
    }
}

impl ttf_parser::OutlineBuilder for Flatten {
    fn move_to(&mut self, x: f32, y: f32) {
        if self.cur.len() >= 3 {
            self.loops.push(std::mem::take(&mut self.cur));
        }
        self.cur.clear();
        self.at = self.p(x, y);
        self.cur.push(self.at);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.at = self.p(x, y);
        self.cur.push(self.at);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (p0, c, p1) = (self.at, self.p(x1, y1), self.p(x, y));
        for i in 1..=self.steps {
            let t = i as f64 / self.steps as f64;
            let u = 1.0 - t;
            self.cur.push([
                u * u * p0[0] + 2.0 * u * t * c[0] + t * t * p1[0],
                u * u * p0[1] + 2.0 * u * t * c[1] + t * t * p1[1],
            ]);
        }
        self.at = p1;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (p0, c1, c2, p1) = (self.at, self.p(x1, y1), self.p(x2, y2), self.p(x, y));
        for i in 1..=self.steps {
            let t = i as f64 / self.steps as f64;
            let u = 1.0 - t;
            let f = |a: f64, b: f64, c: f64, d: f64| {
                u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
            };
            self.cur.push([f(p0[0], c1[0], c2[0], p1[0]), f(p0[1], c1[1], c2[1], p1[1])]);
        }
        self.at = p1;
    }
    fn close(&mut self) {
        if self.cur.len() >= 3 {
            self.loops.push(std::mem::take(&mut self.cur));
        }
        self.cur.clear();
    }
}

/// Parse a `ttf_parser::Face` with variation coordinates applied, plus scale from font units to mm.
fn parse_face<'a>(font: FontFaceRef<'a>, cap_height: f64) -> Result<(ttf_parser::Face<'a>, f64), String> {
    if !(cap_height > 0.0) {
        return Err("the text needs a positive height".into());
    }
    let mut face = ttf_parser::Face::parse(font.bytes, font.index)
        .map_err(|e| format!("the font does not read: {e:?}"))?;
    for &(tag, val) in font.variations {
        let _ = face.set_variation(ttf_parser::Tag(tag), val);
    }
    let upem = face.units_per_em() as f64;
    let cap_units = face
        .capital_height()
        .map(|h| h as f64)
        .filter(|h| *h > 0.0)
        .unwrap_or(upem * 0.7);
    let scale = cap_height / cap_units;
    Ok((face, scale))
}

fn shape_and_layout<'a>(
    font: FontFaceRef<'a>,
    text: &str,
    style: &TextStyle,
) -> Result<(ttf_parser::Face<'a>, TextLayout), String> {
    let (face, scale) = parse_face(font, style.cap_height)?;
    let mut rb_face = rustybuzz::Face::from_face(face.clone());
    if !font.variations.is_empty() {
        let vars: Vec<rustybuzz::Variation> = font
            .variations
            .iter()
            .map(|&(tag, value)| rustybuzz::Variation { tag: ttf_parser::Tag(tag), value })
            .collect();
        rb_face.set_variations(&vars);
    }
    let features = [
        rustybuzz::Feature::new(ttf_parser::Tag::from_bytes(b"kern"), u32::from(style.kerning), ..),
        // Keep individual glyph contours distinct for clean 3D B-rep extrusion, beveling, and tracking.
        rustybuzz::Feature::new(ttf_parser::Tag::from_bytes(b"liga"), 0, ..),
        rustybuzz::Feature::new(ttf_parser::Tag::from_bytes(b"clig"), 0, ..),
    ];

    let fallback_q = face.glyph_index('?');
    let ascender = (face.ascender() as f64 * scale).max(style.cap_height);
    let descender = (face.descender() as f64 * scale).min(-style.cap_height * 0.25);

    // Split text into lines preserving exact byte ranges.
    let mut raw_lines: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            raw_lines.push((start, idx));
            start = idx + 1;
        }
    }
    raw_lines.push((start, text.len()));

    struct ShapedLine {
        byte_start: usize,
        byte_end: usize,
        width: f64,
        /// `(gid, rel_x, rel_y)` relative to `x_start`, `baseline_y`.
        glyphs: Vec<(u16, f64, f64)>,
        /// `(orig_byte_offset, rel_x)` relative to `x_start`.
        stops: Vec<(usize, f64)>,
    }

    let mut shaped_lines = Vec::with_capacity(raw_lines.len());
    let mut missing = Vec::new();

    for (byte_start, byte_end) in raw_lines {
        let slice = &text[byte_start..byte_end];
        if slice.is_empty() {
            shaped_lines.push(ShapedLine {
                byte_start,
                byte_end,
                width: 0.0,
                glyphs: Vec::new(),
                stops: vec![(byte_start, 0.0)],
            });
            continue;
        }

        // Optional uppercase mapping while preserving source byte offsets for every shaped byte.
        let (shaped_str, byte_to_orig): (std::borrow::Cow<'_, str>, Option<Vec<usize>>) = if style.uppercase {
            let mut upper = String::with_capacity(slice.len());
            let mut map = Vec::with_capacity(slice.len() + 1);
            for (rel_b, ch) in slice.char_indices() {
                let orig = byte_start + rel_b;
                for uch in ch.to_uppercase() {
                    let mut buf = [0u8; 4];
                    let s = uch.encode_utf8(&mut buf);
                    for _ in 0..s.len() {
                        map.push(orig);
                    }
                    upper.push_str(s);
                }
            }
            map.push(byte_end);
            (std::borrow::Cow::Owned(upper), Some(map))
        } else {
            (std::borrow::Cow::Borrowed(slice), None)
        };

        let mut buf = rustybuzz::UnicodeBuffer::new();
        buf.push_str(&shaped_str);
        buf.guess_segment_properties();
        let glyph_buf = rustybuzz::shape(&rb_face, &features, buf);
        let infos = glyph_buf.glyph_infos();
        let positions = glyph_buf.glyph_positions();

        let map_cluster = |cluster: usize| -> usize {
            match &byte_to_orig {
                Some(m) => m.get(cluster).copied().unwrap_or(byte_end),
                None => byte_start + cluster.min(slice.len()),
            }
        };

        let n_glyphs = infos.len();
        let mut glyphs = Vec::with_capacity(n_glyphs);
        let mut stops: Vec<(usize, f64)> = vec![(byte_start, 0.0)];
        let mut cur_x = 0.0f64;

        for (gi, (info, pos)) in infos.iter().zip(positions.iter()).enumerate() {
            let orig_start = map_cluster(info.cluster as usize);
            let (gid, mut adv) = if info.glyph_id == 0 {
                let ch = text[orig_start..byte_end].chars().next().unwrap_or('?');
                missing.push(ch);
                match fallback_q {
                    Some(q) => (q.0, face.glyph_hor_advance(q).unwrap_or(0) as f64 * scale),
                    None => (0, pos.x_advance as f64 * scale),
                }
            } else {
                (info.glyph_id as u16, pos.x_advance as f64 * scale)
            };
            let gx = cur_x + pos.x_offset as f64 * scale;
            let gy = pos.y_offset as f64 * scale;
            if gid != 0 {
                glyphs.push((gid, gx, gy));
            }
            if gi + 1 < n_glyphs {
                adv += style.spacing;
            }
            let next_x = cur_x + adv;

            // Advance caret stops across any original characters covered up to the next cluster.
            let next_orig = if gi + 1 < n_glyphs {
                map_cluster(infos[gi + 1].cluster as usize).max(orig_start)
            } else {
                byte_end
            };
            if next_orig > orig_start && orig_start >= byte_start && next_orig <= byte_end {
                let char_ends: Vec<usize> = text[orig_start..next_orig]
                    .char_indices()
                    .map(|(off, ch)| orig_start + off + ch.len_utf8())
                    .collect();
                let count = char_ends.len().max(1);
                for (ci, end_b) in char_ends.into_iter().enumerate() {
                    let frac = (ci + 1) as f64 / count as f64;
                    let sx = cur_x + (next_x - cur_x) * frac;
                    if stops.last().is_none_or(|&(b, _)| end_b > b) {
                        stops.push((end_b, sx));
                    }
                }
            }
            cur_x = next_x;
        }
        if stops.last().is_none_or(|&(b, _)| b < byte_end) {
            stops.push((byte_end, cur_x));
        }

        shaped_lines.push(ShapedLine {
            byte_start,
            byte_end,
            width: cur_x.max(0.0),
            glyphs,
            stops,
        });
    }

    let widest = shaped_lines.iter().map(|l| l.width).fold(0.0, f64::max);
    let line_step = style.cap_height * style.line_height.max(0.2);
    let total_height = style.cap_height + line_step * (shaped_lines.len().saturating_sub(1) as f64);
    let y_top = -style.valign * total_height + line_step * (shaped_lines.len().saturating_sub(1) as f64);

    let mut lines = Vec::with_capacity(shaped_lines.len());
    for (li, sl) in shaped_lines.into_iter().enumerate() {
        let x_start = -style.align * widest + (widest - sl.width) * style.align;
        let baseline_y = y_top - line_step * li as f64;
        let glyphs = sl
            .glyphs
            .into_iter()
            .map(|(gid, rx, ry)| PlacedGlyph { gid, x: x_start + rx, y: baseline_y + ry })
            .collect();
        let caret_stops = sl
            .stops
            .into_iter()
            .map(|(b, rx)| (b, x_start + rx))
            .collect();
        lines.push(TextLayoutLine {
            byte_start: sl.byte_start,
            byte_end: sl.byte_end,
            baseline_y,
            x_start,
            width: sl.width,
            caret_stops,
            glyphs,
        });
    }

    let layout = TextLayout {
        scale,
        cap_height: style.cap_height,
        ascender,
        descender,
        line_step,
        widest,
        total_height,
        y_top,
        lines,
        missing,
    };
    Ok((face, layout))
}

/// Lay out `text` in `font` with full metrics, glyph positions, and per-character caret stops.
/// Succeeds even for empty or whitespace-only text so inline editing can position the caret.
pub fn layout_text(font: FontFaceRef<'_>, text: &str, style: &TextStyle) -> Result<TextLayout, String> {
    let (_, layout) = shape_and_layout(font, text, style)?;
    Ok(layout)
}

/// The width of `text`'s widest line as [`text_regions_with`] lays it out.
pub fn text_width_with(font: FontFaceRef<'_>, text: &str, style: &TextStyle) -> Result<f64, String> {
    if text.trim().is_empty() {
        return Err("the text is empty".into());
    }
    Ok(layout_text(font, text, style)?.widest)
}

/// Backwards-compatible wrapper for single-face font bytes (index 0, no variations).
pub fn text_width(font: &[u8], text: &str, style: &TextStyle) -> Result<f64, String> {
    text_width_with(FontFaceRef::bytes(font), text, style)
}

/// The regions of `text` set in `font` (TrueType/OpenType bytes + face index + variations).
pub fn text_regions_with(
    font: FontFaceRef<'_>,
    text: &str,
    style: &TextStyle,
    tol: &Tolerance,
) -> Result<Vec<Region>, String> {
    if text.trim().is_empty() {
        return Err("the text is empty".into());
    }
    let (face, layout) = shape_and_layout(font, text, style)?;
    let steps = ((style.cap_height / (tol.chord * 20.0).max(0.01)).sqrt().ceil() as usize).clamp(3, 16);
    let mut loops = Vec::new();
    for line in &layout.lines {
        for g in &line.glyphs {
            let mut f = Flatten {
                loops: Vec::new(),
                cur: Vec::new(),
                at: [0.0; 2],
                scale: layout.scale,
                dx: g.x,
                dy: g.y,
                steps,
            };
            face.outline_glyph(GlyphId(g.gid), &mut f);
            if f.cur.len() >= 3 {
                let l = std::mem::take(&mut f.cur);
                f.loops.push(l);
            }
            loops.extend(f.loops);
        }
    }
    if !layout.missing.is_empty() && loops.is_empty() {
        return Err(format!("the font has none of the characters {:?}", layout.missing.iter().collect::<String>()));
    }
    let regions = regions_from_loops(loops);
    if regions.is_empty() {
        return Err("the text has no outlines (only spaces?)".into());
    }
    Ok(regions)
}

/// Backwards-compatible wrapper for single-face font bytes (index 0, no variations).
pub fn text_regions(font: &[u8], text: &str, style: &TextStyle, tol: &Tolerance) -> Result<Vec<Region>, String> {
    text_regions_with(FontFaceRef::bytes(font), text, style, tol)
}

struct ExactOutline {
    shapes: Vec<Shape>,
    start: Option<P2>,
    at: P2,
    segs: Vec<Seg>,
    scale: f64,
    dx: f64,
    dy: f64,
}

impl ExactOutline {
    fn p(&self, x: f32, y: f32) -> P2 {
        [x as f64 * self.scale + self.dx, y as f64 * self.scale + self.dy]
    }

    fn dist(a: P2, b: P2) -> f64 {
        (b[0] - a[0]).hypot(b[1] - a[1])
    }

    fn is_collinear_quad(p0: P2, c: P2, p1: P2) -> bool {
        let dx = p1[0] - p0[0];
        let dy = p1[1] - p0[1];
        let len = dx.hypot(dy);
        if len < 1e-6 {
            return true;
        }
        let cross = ((c[0] - p0[0]) * dy - (c[1] - p0[1]) * dx).abs() / len;
        let dot = ((c[0] - p0[0]) * dx + (c[1] - p0[1]) * dy) / (len * len);
        cross < 1e-5 && (-1e-4..=1.0 + 1e-4).contains(&dot)
    }

    fn is_collinear_cubic(p0: P2, c1: P2, c2: P2, p1: P2) -> bool {
        Self::is_collinear_quad(p0, c1, p1) && Self::is_collinear_quad(p0, c2, p1)
    }

    fn push_line(&mut self, to: P2) {
        if Self::dist(self.at, to) < 1e-6 {
            return;
        }
        // Coalesce consecutive collinear line segments into one edge so font outlines
        // never create redundant zero-angle vertices along straight stems.
        let prev_from = if self.segs.len() >= 2 {
            match self.segs[self.segs.len() - 2] {
                Seg::Line(p) | Seg::Cubic { to: p, .. } => Some(p),
                _ => None,
            }
        } else {
            self.start
        };
        if let (Some(a), Some(Seg::Line(prev_to))) = (prev_from, self.segs.last_mut()) {
            let b = *prev_to;
            let u = [b[0] - a[0], b[1] - a[1]];
            let v = [to[0] - b[0], to[1] - b[1]];
            let lu = u[0].hypot(u[1]);
            let lv = v[0].hypot(v[1]);
            if lu > 1e-6 && lv > 1e-6 {
                let cos = (u[0] * v[0] + u[1] * v[1]) / (lu * lv);
                if cos > 0.999999 {
                    *prev_to = to;
                    self.at = to;
                    return;
                }
            }
        }
        self.segs.push(Seg::Line(to));
        self.at = to;
    }

    fn finish_contour(&mut self) {
        let Some(start) = self.start.take() else {
            self.segs.clear();
            return;
        };
        if self.segs.is_empty() {
            return;
        }
        // Snap closing endpoint within tolerance so the path closes cleanly with no sliver.
        if Self::dist(self.at, start) < 1e-5 {
            match self.segs.last_mut() {
                Some(Seg::Line(p)) | Some(Seg::Cubic { to: p, .. }) => *p = start,
                _ => {}
            }
        } else {
            self.push_line(start);
        }
        // Drop degenerate contours with fewer than 2 non-trivial segments (or 2 straight lines).
        let has_curve = self.segs.iter().any(|s| matches!(s, Seg::Cubic { .. }));
        if (has_curve && self.segs.len() >= 2) || self.segs.len() >= 3 {
            let segs = std::mem::take(&mut self.segs);
            self.shapes.push(Shape::Path { start, segs });
        } else {
            self.segs.clear();
        }
    }
}

impl ttf_parser::OutlineBuilder for ExactOutline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.finish_contour();
        let p = self.p(x, y);
        self.start = Some(p);
        self.at = p;
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let to = self.p(x, y);
        self.push_line(to);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (p0, q, p1) = (self.at, self.p(x1, y1), self.p(x, y));
        if Self::dist(p0, p1) < 1e-6 {
            return;
        }
        if Self::is_collinear_quad(p0, q, p1) {
            self.push_line(p1);
            return;
        }
        // Exact degree elevation from quadratic Bezier [p0, q, p1] to cubic Bezier.
        let c1 = [p0[0] + (2.0 / 3.0) * (q[0] - p0[0]), p0[1] + (2.0 / 3.0) * (q[1] - p0[1])];
        let c2 = [p1[0] + (2.0 / 3.0) * (q[0] - p1[0]), p1[1] + (2.0 / 3.0) * (q[1] - p1[1])];
        self.segs.push(Seg::Cubic { c1, c2, to: p1 });
        self.at = p1;
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (p0, c1, c2, p1) = (self.at, self.p(x1, y1), self.p(x2, y2), self.p(x, y));
        if Self::dist(p0, p1) < 1e-6 {
            return;
        }
        if Self::is_collinear_cubic(p0, c1, c2, p1) {
            self.push_line(p1);
            return;
        }
        self.segs.push(Seg::Cubic { c1, c2, to: p1 });
        self.at = p1;
    }
    fn close(&mut self) {
        self.finish_contour();
    }
}

/// Exact curve sketch of `text` set in `font`: every glyph contour becomes a closed `Shape::Path`
/// of exact `Seg::Line` and degree-elevated `Seg::Cubic` segments using the exact same layout as
/// [`text_regions_with`].
pub fn text_sketch_with(font: FontFaceRef<'_>, text: &str, style: &TextStyle) -> Result<Sketch, String> {
    if text.trim().is_empty() {
        return Err("the text is empty".into());
    }
    let (face, layout) = shape_and_layout(font, text, style)?;
    let mut shapes = Vec::new();
    for line in &layout.lines {
        for g in &line.glyphs {
            let mut out = ExactOutline {
                shapes: Vec::new(),
                start: None,
                at: [0.0; 2],
                segs: Vec::new(),
                scale: layout.scale,
                dx: g.x,
                dy: g.y,
            };
            face.outline_glyph(GlyphId(g.gid), &mut out);
            out.finish_contour();
            shapes.extend(out.shapes);
        }
    }
    if !layout.missing.is_empty() && shapes.is_empty() {
        return Err(format!("the font has none of the characters {:?}", layout.missing.iter().collect::<String>()));
    }
    if shapes.is_empty() {
        return Err("the text has no outlines (only spaces?)".into());
    }
    Ok(Sketch::new(shapes))
}

/// Backwards-compatible wrapper for single-face font bytes (index 0, no variations).
pub fn text_sketch(font: &[u8], text: &str, style: &TextStyle) -> Result<Sketch, String> {
    text_sketch_with(FontFaceRef::bytes(font), text, style)
}
