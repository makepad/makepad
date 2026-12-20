#![forbid(unsafe_code)]
//! Text measurement and deterministic software glyph rasterization.

use super::software_font::{positional_id, resolve_base, ResolvedGlyph, RunFaces, SfntFace, SoftwareFonts};
use super::software_svg_geom::{premul_f32, raster_subpaths, PaintShader};
use super::Raster;
use crate::software_arabic::{choices, strong_arabic, Choice};
use makepad_web_types::{
    BorderRadii, Color, FixedTextMeasurer, FontMetrics, FontSpec, Point, Rect, TextDecoration, TextMeasurer,
};

/// True when `font.families` names the W3C Ahem test font (case-insensitive).
pub fn is_ahem_font(font: &FontSpec) -> bool {
    font.families.iter().any(|f| f.trim().trim_matches(|c| c == '"' || c == '\'').eq_ignore_ascii_case("ahem"))
}

/// The inked part of an Ahem glyph within its `1em` square.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AhemGlyphShape {
    /// Spaces and zero-width invisible characters.
    Blank,
    /// `X` and every other printable glyph: `y` in `[0, 1em]`.
    FullSquare,
    /// `É` (U+00C9): `y` in `[0, 0.8em]`, above the baseline (ascent).
    /// Note: lowercase `x` (U+0078) in official WPT `fonts/Ahem.ttf` has `glyf` bbox
    /// `(0, -200, 1000, 800)` (full `1em × 1em` square), identical to `X`.
    AscenderBar,
    /// `p`: `y` in `[0.8em, 1em]`, below the baseline.
    DescenderBar,
    /// `Υ` (U+03A5) and `纵` (U+7EB5): vertical bar `x` in `[0.2em, 0.4em]`, `y` in `[0, 1em]`.
    VerticalBar,
    /// `Χ` (U+03A7) and `横` (U+6A2A): horizontal bar `x` in `[0, 1em]`, `y` in `[0.2em, 0.4em]`.
    HorizontalBar,
}

impl AhemGlyphShape {
    /// The synthetic face covers the precomposed Latin-1 letters but has no
    /// mark glyphs. A decomposed pair uses its single equivalent cell, including
    /// the short capital E with acute. Uncomposable pairs retain their advances.
    pub(crate) fn compose(base: char, suffix: &str) -> Option<Self> {
        let mark = suffix.chars().next()?;
        let (letters, composed) = match mark {
            '\u{300}' => ("AEIOUaeiou", "ÀÈÌÒÙàèìòù"),
            '\u{301}' => ("AEIOUYaeiouy", "ÁÉÍÓÚÝáéíóúý"),
            '\u{302}' => ("AEIOUaeiou", "ÂÊÎÔÛâêîôû"),
            '\u{303}' => ("ANOano", "ÃÑÕãñõ"),
            '\u{308}' => ("AEIOUaeiouy", "ÄËÏÖÜäëïöüÿ"),
            '\u{30a}' => ("Aa", "Åå"),
            '\u{327}' => ("Cc", "Çç"),
            _ => return None,
        };
        composed.chars().nth(letters.find(base)?).map(ahem_glyph_shape)
    }

    /// Bounds of the rectangular outline in a unit em cell.
    pub(crate) fn bounds(self) -> Option<Rect> {
        Some(match self {
            Self::Blank => return None,
            Self::FullSquare => Rect::new(0., 0., 1., 1.),
            Self::AscenderBar => Rect::new(0., 0., 1., 0.8),
            Self::DescenderBar => Rect::new(0., 0.8, 1., 0.2),
            Self::VerticalBar => Rect::new(0.2, 0., 0.2, 1.),
            Self::HorizontalBar => Rect::new(0., 0.2, 1., 0.2),
        })
    }
}

/// Unicode `Default_Ignorable_Code_Point`s: zero advance and invisible in all fonts
/// (excluding Cc controls, which render visibly in non-Ahem per CSS Text 3 §4.1.2).
fn default_ignorable(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Characters that take no advance in Ahem: default-ignorables and control characters.
fn zero_width(ch: char) -> bool {
    default_ignorable(ch) || ch.is_control()
}

fn special_space_advance(ch: char) -> Option<f32> {
    match ch {
        '\u{2001}' | '\u{2003}' => Some(1.0),
        '\u{2000}' | '\u{2002}' | '\u{2008}' => Some(0.5),
        '\u{2004}' => Some(0.333),
        '\u{2005}' | '\u{202F}' => Some(0.25),
        '\u{2006}' => Some(0.167),
        '\u{2009}' => Some(0.2),
        '\u{200A}' => Some(0.1),
        '\u{205F}' => Some(4.0 / 18.0),
        _ => None,
    }
}

/// Horizontal advance of `ch` in the W3C Ahem font, in units of `em`.
fn ahem_advance(ch: char) -> f32 {
    if zero_width(ch) {
        return 0.0;
    }
    special_space_advance(ch).unwrap_or(1.0)
}

/// Combining marks stay with their base in `makepad_web_types::spacing_clusters`.
fn combining_mark(ch: char) -> bool {
    matches!(ch as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// Horizontal advance of `ch` in non-Ahem fallback metrics, in units of `em`.
fn non_ahem_advance(ch: char) -> f32 {
    if default_ignorable(ch) || combining_mark(ch) {
        return 0.0;
    }
    if let Some(adv) = special_space_advance(ch) {
        return adv;
    }
    if wide_glyph(ch) { 1.0 } else { 0.6 }
}

pub fn ahem_glyph_shape(ch: char) -> AhemGlyphShape {
    if zero_width(ch) {
        return AhemGlyphShape::Blank;
    }
    match ch {
        ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => AhemGlyphShape::Blank,
        '\u{C9}' => AhemGlyphShape::AscenderBar,
        'p' => AhemGlyphShape::DescenderBar,
        '\u{03A5}' | '\u{7EB5}' => AhemGlyphShape::VerticalBar,
        '\u{03A7}' | '\u{6A2A}' => AhemGlyphShape::HorizontalBar,
        _ => AhemGlyphShape::FullSquare,
    }
}

/// East Asian wide and fullwidth characters: `1em` wide in every font, as in the fonts that have them.
fn wide_glyph(ch: char) -> bool {
    matches!(ch as u32, 0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x4DBF | 0x4E00..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F | 0xFF01..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1AFF0..=0x1B2FF | 0x1F300..=0x1F64F | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD)
}

/// Ahem metrics (`ascent 0.8em`, `descent 0.2em`, `line-height 1em`, widths from
/// the W3C Ahem font); every other font measures as [`FixedTextMeasurer`],
/// with East Asian wide characters `1em` wide and default-ignorable controls zero-width.
#[derive(Clone, Copy, Debug, Default)]
pub struct AhemTextMeasurer;

fn font_metrics(font: &FontSpec, primary_is_ahem: bool) -> FontMetrics {
    let em = font.size_px.max(0.0);
    if primary_is_ahem {
        return FontMetrics { ascent: em * 0.8, descent: em * 0.2, line_height: em };
    }
    if em <= 0.0 {
        return FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
    }
    FixedTextMeasurer.font_metrics(font)
}

impl TextMeasurer for AhemTextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        font_metrics(font, is_ahem_font(font))
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        RunFont::resolve(font, None).run_width(font, text)
    }
}

/// Software layout metrics using the same snapshot of downloaded faces as the rasterizer.
#[derive(Clone, Debug, Default)]
pub struct SoftwareTextMeasurer {
    pub fonts: SoftwareFonts,
}

impl TextMeasurer for SoftwareTextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        if self.fonts.is_empty() { return AhemTextMeasurer.font_metrics(font); }
        font_metrics(font, self.fonts.run(font).primary_is_ahem())
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        RunFont::resolve(font, Some(&self.fonts)).run_width(font, text)
    }
}

#[derive(Clone, Copy)]
enum GlyphKind<'a> {
    Ahem(AhemGlyphShape),
    Bitmap,
    /// Face, glyph index and baseline offset. Marks may have zero advance.
    Outline(&'a SfntFace, u16, f32),
}

fn is_emoji_base(ch: char) -> bool {
    matches!(ch as u32, 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0x1F000..=0x1FAFF)
}

fn is_zwj_emoji_cluster(cluster: &str) -> bool {
    cluster.chars().next().is_some_and(is_emoji_base) && cluster.contains('\u{200D}')
}

enum RunFont<'a> {
    Ahem,
    Synthetic,
    Faces(RunFaces<'a>),
}

/// One glyph of a logical walk: scalar, ink, pen position and advance in pixels, and
/// whether it starts a unit that RTL mirroring keeps whole (a base with the zero-advance
/// marks, joiners and consumed ligature letters after it).
type Walked<'a> = (char, GlyphKind<'a>, f32, f32, bool);

/// Horizontal origin that centres an unattached mark's ink on its base.
fn mark_origin(face: &SfntFace, id: u16, em: f32, centre: f32) -> Option<f32> {
    let (left, right) = face.outlines()?.x_extent(id)?;
    Some(centre - (left + right) * 0.5 * em / face.units_per_em())
}

impl<'a> RunFont<'a> {
    fn resolve(font: &FontSpec, fonts: Option<&'a SoftwareFonts>) -> Self {
        if let Some(fonts) = fonts.filter(|fonts| !fonts.is_empty()) {
            Self::Faces(fonts.run(font))
        } else if is_ahem_font(font) {
            Self::Ahem
        } else {
            Self::Synthetic
        }
    }

    /// The advance in `em` and the ink of `ch` in the form `choice` asks for, at CSS `weight`. A
    /// lam that ligates records its alef's byte in `ligated`; the alef then draws nothing.
    fn glyph(&self, ch: char, suffix: &str, choice: Choice, weight: u16, ligated: &mut Option<usize>) -> (f32, GlyphKind<'a>) {
        if default_ignorable(ch) { return (0.0, GlyphKind::Bitmap); }
        let ahem = || (ahem_advance(ch), GlyphKind::Ahem(ahem_glyph_shape(ch)));
        let run = match self {
            Self::Ahem if triangle_bitmap(ch).is_none() => return ahem(),
            Self::Ahem | Self::Synthetic => return (non_ahem_advance(ch), GlyphKind::Bitmap),
            Self::Faces(run) => run,
        };
        let (face, id) = match resolve_base(run, ch, suffix) {
            ResolvedGlyph::Ahem => return ahem(),
            ResolvedGlyph::Synthetic => return (non_ahem_advance(ch), GlyphKind::Bitmap),
            ResolvedGlyph::Face { face, id } => (face, id),
        };
        let id = match choice {
            Choice::Base => id,
            Choice::Form(form) => positional_id(face, id, Some(form)),
            Choice::LamAlef { ligature, alef, at, fallback } => {
                let same = matches!(resolve_base(run, alef, ""), ResolvedGlyph::Face { face: f, .. } if std::ptr::eq(f, face));
                match face.glyph(ligature).filter(|_| same) {
                    Some(lig) => {
                        *ligated = Some(at);
                        lig
                    }
                    None => positional_id(face, id, fallback),
                }
            }
        };
        let kind = if face.has_outlines() { GlyphKind::Outline(face, id, 0.0) } else { GlyphKind::Bitmap };
        (face.advance_em_at(id, weight), kind)
    }

    /// Glyphs in logical order with their pen positions; returns the run's advance.
    fn walk(&self, font: &FontSpec, text: &str, choices: Option<&[Choice]>, mut place: impl FnMut(Walked<'a>)) -> f32 {
        let em = font.size_px.max(0.0);
        let (mut advance, mut spacing, mut scalar, mut at) = (0.0, 0.0, 0, 0);
        let (mut ligated, mut base) = (None, None::<(f32, f32)>);
        for cluster in makepad_web_types::spacing_clusters(text) {
            let mut composed = false;
            for (i, ch) in cluster.char_indices() {
                let choice = choices.and_then(|c| c.get(scalar)).copied().unwrap_or(Choice::Base);
                scalar += 1;
                if composed {
                    composed = false;
                    continue;
                }
                let (width, mut kind) = if ligated == Some(at + i) {
                    ligated = None;
                    (0.0, GlyphKind::Bitmap)
                } else {
                    self.glyph(ch, &cluster[i + ch.len_utf8()..], choice, font.weight, &mut ligated)
                };
                if i == 0 && ch.len_utf8() < cluster.len() && matches!(kind, GlyphKind::Ahem(_)) {
                    if let Some(shape) = AhemGlyphShape::compose(ch, &cluster[ch.len_utf8()..]) {
                        kind = GlyphKind::Ahem(shape);
                        composed = true;
                    }
                }
                // The bitmap represents a joined emoji by its base glyph. Ahem paints each character.
                let joined = i == 0 && ch.len_utf8() < cluster.len() && !matches!(kind, GlyphKind::Ahem(_))
                    && is_zwj_emoji_cluster(cluster);
                let (mut x, w) = (advance * em + spacing, width * em);
                // Without mark positioning tables, a zero-advance mark centres its ink over
                // the glyph it follows (HarfBuzz's fallback), not at the pen after it.
                if let (GlyphKind::Outline(face, id, _), true, Some((bx, bw))) = (kind, w == 0.0, base) {
                    x = mark_origin(face, id, em, bx + bw * 0.5).unwrap_or(x);
                }
                place((ch, kind, x, w, w > 0.0 || base.is_none()));
                if w > 0.0 { base = Some((x, w)); }
                advance += width;
                if joined {
                    scalar += cluster[ch.len_utf8()..].chars().count();
                    break;
                }
            }
            spacing += font.cluster_spacing(cluster);
            at += cluster.len();
        }
        advance * em + spacing
    }

    /// Shape a single-face run as a whole so layout and ink share substitutions,
    /// pair adjustments and mark offsets. A fallback boundary keeps the per-scalar walk.
    fn shaped(&self, font: &FontSpec, text: &str, place: &mut impl FnMut(char, GlyphKind<'a>, f32, f32)) -> Option<f32> {
        let Self::Faces(run) = self else { return None };
        let mut glyphs = text.char_indices().filter(|&(_, ch)| !default_ignorable(ch))
            .map(|(i, ch)| (ch, resolve_base(run, ch, &text[i + ch.len_utf8()..])));
        let (_, ResolvedGlyph::Face { face, .. }) = glyphs.next()? else { return None };
        // A missing mark can still compose with its base in this face. The
        // shaper rejects any remaining .notdef, retaining normal fallback.
        if !face.can_shape() || glyphs.any(|(ch, glyph)| !matches!(glyph,
            ResolvedGlyph::Face { face: other, .. } if std::ptr::eq(face, other))
            && !(combining_mark(ch) && face.glyph(ch).is_none())) {
            return None;
        }
        let glyphs = face.shape(text, font.letter_spacing != 0.0)?;
        let infos = glyphs.glyph_infos();
        let scale = font.size_px.max(0.0) / face.units_per_em();
        let (mut x, mut space, mut mark_shift) = (0.0, None, 0.0);
        for (i, (g, p)) in infos.iter().zip(glyphs.glyph_positions()).enumerate() {
            let cluster = &text[g.cluster as usize..];
            let ch = cluster.chars().next()?;
            let w = p.x_advance as f32 * scale;
            let kind = GlyphKind::Outline(face, g.glyph_id as u16, -(p.y_offset as f32) * scale);
            // A face can have GPOS mark lookups but no base anchor on a space.
            // Centre an unattached mark there and carry its attached marks along.
            if w > 0.0 {
                space = ch.is_whitespace().then_some((g.cluster, x + w * 0.5));
                mark_shift = 0.0;
            } else if let Some((_, centre)) = space.filter(|&(start, _)| start == g.cluster) {
                if p.x_offset == 0 && p.y_offset == 0 {
                    mark_shift = mark_origin(face, g.glyph_id as u16, font.size_px, centre).unwrap_or(x) - x;
                }
            } else {
                mark_shift = 0.0;
            }
            place(ch, kind, x + p.x_offset as f32 * scale + mark_shift, w);
            x += w;
            if font.is_spaced() && infos.get(i + 1).is_none_or(|next| next.cluster != g.cluster) {
                x += font.cluster_spacing(cluster);
            }
        }
        Some(x)
    }

    /// Places each glyph at a run-relative pen position and returns the run's advance;
    /// measuring and drawing share this walk. Arabic arrives in logical order at the
    /// run's visual left edge: letters take their joined forms, and each span of Arabic
    /// units (a base with its marks, or a zero-width joiner) is laid out mirrored, so
    /// the first logical unit ends at the span's right edge.
    fn place_glyphs(&self, font: &FontSpec, text: &str, mut place: impl FnMut(char, GlyphKind<'a>, f32, f32)) -> f32 {
        if let Some(width) = self.shaped(font, text, &mut place) { return width; }
        let Some(choices) = choices(text) else {
            return self.walk(font, text, None, |(ch, kind, x, w, _)| place(ch, kind, x, w));
        };
        let mut glyphs: Vec<Walked<'a>> = Vec::with_capacity(choices.len());
        let total = self.walk(font, text, Some(&choices), |g| glyphs.push(g));
        let starts: Vec<usize> = (0..glyphs.len()).filter(|&g| g == 0 || glyphs[g].4).collect();
        let bounds = |u: usize| (glyphs[starts[u]].2, starts.get(u + 1).map_or(total, |&g| glyphs[g].2));
        let glyphs_of = |u: usize| starts[u]..starts.get(u + 1).copied().unwrap_or(glyphs.len());
        let rtl = |u: usize| strong_arabic(glyphs[starts[u]].0) || bounds(u).1 <= bounds(u).0;
        let mut emit = |v: usize, shift: f32| {
            for &(ch, kind, x, w, _) in &glyphs[glyphs_of(v)] {
                place(ch, kind, x + shift, w);
            }
        };
        let mut u = 0;
        while u < starts.len() {
            if !rtl(u) {
                emit(u, 0.0);
                u += 1;
                continue;
            }
            // Unit [u0, u1) of span [s, e) moves to [s + e - u1, s + e - u0).
            let end = (u..starts.len()).find(|&v| !rtl(v)).unwrap_or(starts.len());
            let span = bounds(u).0 + bounds(end - 1).1;
            for v in (u..end).rev() {
                emit(v, span - bounds(v).1 - bounds(v).0);
            }
            u = end;
        }
        total
    }

    fn run_width(&self, font: &FontSpec, text: &str) -> f32 {
        self.place_glyphs(font, text, |_, _, _, _| {})
    }
}

/// CFF charstrings use cubic contours in font coordinates (positive y points up).
struct GlyphPath {
    pen: Point,
    k: f32,
    path: makepad_svg::path::VectorPath,
}

impl ttf_parser::OutlineBuilder for GlyphPath {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.pen.x + x * self.k, self.pen.y - y * self.k);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.pen.x + x * self.k, self.pen.y - y * self.k);
    }
    fn quad_to(&mut self, a: f32, b: f32, x: f32, y: f32) {
        let (p, k) = (self.pen, self.k);
        self.path.quad_to(p.x + a * k, p.y - b * k, p.x + x * k, p.y - y * k);
    }
    fn curve_to(&mut self, a: f32, b: f32, c: f32, d: f32, x: f32, y: f32) {
        let (p, k) = (self.pen, self.k);
        self.path.bezier_to(p.x + a * k, p.y - b * k, p.x + c * k, p.y - d * k, p.x + x * k, p.y - y * k);
    }
    fn close(&mut self) { self.path.close(); }
}

impl Raster<'_> {
    pub(super) fn text(&mut self, pos: Point, max_width: f32, text: &str, font: &FontSpec, color: Color, decoration: TextDecoration) {
        let em = font.size_px.max(0.0);
        let run = RunFont::resolve(font, Some(&self.res.fonts));
        let run_width = if decoration.underline || decoration.overline || decoration.line_through {
            run.run_width(font, text)
        } else { 0.0 };
        let deco_width = if max_width.is_finite() && max_width > 0. { max_width } else { run_width };
        // Snap an explicit, positive thickness before constructing the stroke,
        // so dots, waves and solid lines all use the same pixel width.
        let thickness = match decoration.thickness {
            Some(t) if t > 0.0 => t.round().max(1.0),
            Some(_) => 0.0,
            None => (em / 12.0).max(1.0),
        };
        let ink = if decoration.color.a == 0 { color } else { decoration.color };
        // An empty run draws nothing, as on the GPU; a transparent " " is decoration only,
        // drawn over its whole `max_width` whatever the space's own advance.
        let deco_only = color.a == 0 && text == " " && max_width.is_finite() && max_width > 0.0;
        let has_deco = (run_width > 0.0 || deco_only) && deco_width > 0.0 && thickness > 0.0;
        // CSS 2.1 Appendix E.2 / Text Decoration 3: underline and overline paint under the glyphs.
        if has_deco && (decoration.underline || decoration.overline) {
            if decoration.underline {
                let underline = decoration.underline_offset.map_or(em * 0.9, |offset| {
                    self.res.text_measurer().font_metrics(font).ascent + offset
                });
                self.decoration(Rect::new(pos.x, pos.y + underline, deco_width, thickness), decoration.style, ink, false);
            }
            if decoration.overline {
                self.decoration(Rect::new(pos.x, pos.y, deco_width, thickness), decoration.style, ink, true);
            }
        }
        if em > 0.0 {
            self.draw_glyphs(pos, text, font, color, &run);
        }
        // Line-through paints over the glyphs.
        if has_deco && decoration.line_through {
            let top = pos.y + (em - thickness) * 0.5;
            self.decoration(Rect::new(pos.x, top, deco_width, thickness), decoration.style, ink, false);
        }
    }

    fn draw_glyphs(&mut self, pos: Point, text: &str, font: &FontSpec, color: Color, run: &RunFont<'_>) {
        run.place_ink(pos, font, text, |ink| match ink {
            GlyphInk::Outline(pen, face, id) => self.outline_glyph(pen, face, id, font, color),
            GlyphInk::Cell(rect) => self.fill(rect, BorderRadii::ZERO, color),
        });
    }

    /// Fills glyph `id`'s outline with its origin at `pen` on the baseline, through the
    /// nonzero-winding path rasterizer so transforms, clips and opacity apply.
    fn outline_glyph(&mut self, pen: Point, face: &SfntFace, id: u16, font: &FontSpec, color: Color) {
        let Some(sp) = self.space() else { return };
        if self.hidden > 0 || color.a == 0 {
            return;
        }
        // A chord differs from the curve by at most 0.2 device pixels at the largest stretch.
        let contours = glyph_contours(pen, face, id, font, 0.2 / sp.max_scale);
        if contours.is_empty() { return; }
        let rgba = [color.r, color.g, color.b, color.a].map(|c| f32::from(c) / 255.0);
        let paint = PaintShader::Solid(premul_f32((rgba[0], rgba[1], rgba[2], rgba[3]), 1.0));
        raster_subpaths(self, &contours, false, &paint, sp);
    }
}

enum GlyphInk<'a> {
    Outline(Point, &'a SfntFace, u16),
    Cell(Rect),
}

impl<'a> RunFont<'a> {
    /// Share the positioned glyphs, including mark offsets and pen snapping,
    /// between the rasterizer and callers measuring the ink of a run.
    fn place_ink(&self, pos: Point, font: &FontSpec, text: &str, mut emit: impl FnMut(GlyphInk<'a>)) -> f32 {
        let baseline = (pos.y + font_metrics(font, false).ascent).round();
        self.place_glyphs(font, text, |ch, kind, x, advance| {
            let origin = Point::new(pos.x + x, pos.y);
            match kind {
                GlyphKind::Outline(face, id, dy) => {
                    let pen = Point::new((origin.x * 4.0).round() / 4.0, baseline + dy);
                    emit(GlyphInk::Outline(pen, face, id));
                }
                _ if advance <= 0.0 => {}
                GlyphKind::Ahem(shape) => {
                    let Some(r) = shape.bounds() else { return };
                    let em = font.size_px;
                    emit(GlyphInk::Cell(Rect::new(origin.x + r.x * em, origin.y + r.y * em, r.width * advance, r.height * em)));
                }
                GlyphKind::Bitmap => Self::bitmap_glyph(origin, ch, font, advance, |r| emit(GlyphInk::Cell(r))),
            }
        })
    }

    fn bitmap_glyph(pos: Point, ch: char, font: &FontSpec, advance: f32, mut emit: impl FnMut(Rect)) {
        let em = font.size_px;
        let cell_w = advance / 6.0;
        let cell_h = 0.8 * em / 8.0;
        // The fallback face has a fixed advance. Its bold master uses the spare
        // half-cell between strokes, and italic rows lean about the baseline.
        let bold = if font.weight >= 600 { 0.5 * cell_w } else { 0.0 };
        let slant = if font.italic { cell_h * 14.0_f32.to_radians().tan() } else { 0.0 };
        let code = ch as u32;
        // CSS Text 3 §4.1.2: controls left by layout render visibly.
        let bits = if (0x20..0x7F).contains(&code) {
            FONT_5X7[(code - 0x20) as usize]
        } else if !ch.is_control() && ch.is_whitespace() {
            return;
        } else {
            triangle_bitmap(ch).unwrap_or(BOX_GLYPH)
        };
        for row in 0..7 {
            let line = (bits >> ((6 - row) * 5)) & 0x1F;
            let mut col = 0;
            while col < 5 {
                if line & (0x10 >> col) == 0 {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < 5 && line & (0x10 >> col) != 0 {
                    col += 1;
                }
                let cell = Rect::new(
                    pos.x + start as f32 * cell_w + (6.5 - row as f32) * slant,
                    pos.y + (row + 1) as f32 * cell_h,
                    (col - start) as f32 * cell_w + bold,
                    cell_h,
                );
                emit(cell);
            }
        }
    }
}

impl SoftwareTextMeasurer {
    /// Advance and ink bounds at the given line origin, in CSS pixels.
    /// Whitespace can advance the pen without contributing any ink.
    pub fn measure_ink(&self, pos: Point, font: &FontSpec, text: &str) -> (f32, Option<Rect>) {
        let run = RunFont::resolve(font, Some(&self.fonts));
        let mut bounds: Option<Rect> = None;
        let width = run.place_ink(pos, font, text, |ink| {
            let r = match ink {
                GlyphInk::Cell(rect) => rect,
                GlyphInk::Outline(pen, face, id) => {
                    // Measure the contour at subpixel precision. Header bounds include
                    // off-curve control points and may extend well past the ink.
                    let paths = glyph_contours(pen, face, id, font, 1.0 / 64.0);
                    let Some([l, t, r, b]) = makepad_svg::geometry::subpaths_bbox(&paths) else { return };
                    Rect::new(l, t, r - l, b - t)
                }
            };
            if r.width <= 0.0 || r.height <= 0.0 { return; }
            bounds = Some(bounds.map_or(r, |q| {
                let (x, y) = (q.x.min(r.x), q.y.min(r.y));
                Rect::new(x, y, q.right().max(r.right()) - x, q.bottom().max(r.bottom()) - y)
            }));
        });
        (width, bounds)
    }
}

/// The contours of glyph `id` at `font`'s size, and at its weight in a variable face.
fn glyph_contours(pen: Point, face: &SfntFace, id: u16, font: &FontSpec, tolerance: f32) -> Vec<makepad_svg::geometry::Polyline> {
    let k = font.size_px / face.units_per_em();
    let mut contours = Vec::new();
    if let Some(varied) = face.wght(font.weight).and_then(|wght| face.varied(wght)) {
        let mut path = GlyphPath { pen, k, path: Default::default() };
        if varied.outline_glyph(ttf_parser::GlyphId(id), &mut path).is_some() {
            contours = makepad_svg::geometry::flatten_path(&path.path, tolerance, crate::software_glyf::WORK_BUDGET);
        }
    } else if let Some(outlines) = face.outlines() {
        outlines.outline(id, [k, 0.0, 0.0, -k, pen.x, pen.y], tolerance, &mut contours);
    } else if let Some(cff) = face.cff() {
        let mut path = GlyphPath { pen, k, path: Default::default() };
        if cff.outline(ttf_parser::GlyphId(id), &mut path).is_ok() {
            contours = makepad_svg::geometry::flatten_path(&path.path, tolerance, crate::software_glyf::WORK_BUDGET);
        }
    }
    contours
}

/// Black small triangles in the fallback face, seven rows of five bits.
/// These geometric symbols are outside the synthetic Ahem character set.
pub(crate) fn triangle_bitmap(ch: char) -> Option<u64> {
    Some(match ch {
        '▴' => 0b00000_00000_00100_01110_11111_00000_00000,
        '▸' => 0b00000_01000_01100_01110_01100_01000_00000,
        '▾' => 0b00000_00000_11111_01110_00100_00000_00000,
        '◂' => 0b00000_00010_00110_01110_00110_00010_00000,
        _ => return None,
    })
}

/// A hollow box for missing characters.
const BOX_GLYPH: u64 = 0x7e318c63f;

/// 5x7 glyphs for U+0020..=U+007E: seven rows of five bits, top row first.
const FONT_5X7: [u64; 95] = [
    0x000000000, 0x108421004, 0x294000000, 0x2bea52bea, 0x11f4717c4, 0x632222263, 0x32544564d, 0x108000000,
    0x088842082, 0x208210888, 0x009575480, 0x0084f9080, 0x000003088, 0x0000f8000, 0x00000018c, 0x002222200,
    0x3a33ae62e, 0x11842108e, 0x3a211111f, 0x7c441062e, 0x08ca97c42, 0x7e1e0862e, 0x1910f462e, 0x7c2222108,
    0x3a317462e, 0x3a317844c, 0x018c03180, 0x018c03088, 0x088882082, 0x001f07c00, 0x208208888, 0x3a2111004,
    0x3a216d6ae, 0x3a31fc631, 0x7a31f463e, 0x3a308422e, 0x72518c65c, 0x7e10f421f, 0x7e10f4210, 0x3a30bc62f,
    0x4631fc631, 0x38842108e, 0x1c4210a4c, 0x4654c5251, 0x42108421f, 0x4775ac631, 0x4639ace31, 0x3a318c62e,
    0x7a31f4210, 0x3a318d64d, 0x7a31f5251, 0x3e107043e, 0x7c8421084, 0x46318c62e, 0x46318c544, 0x4631ad6aa,
    0x462a22a31, 0x462a21084, 0x7c222221f, 0x39084210e, 0x020820820, 0x38421084e, 0x115100000, 0x00000001f,
    0x208000000, 0x000e0be2f, 0x4216cc63e, 0x000e8422e, 0x042d9c62f, 0x000e8fe0e, 0x1928e2108, 0x01f18bc2e,
    0x4216cc631, 0x100c2108e, 0x080610a4c, 0x4212a6292, 0x30842108e, 0x001aad631, 0x0016cc631, 0x000e8c62e,
    0x001e8fa10, 0x000d9bc21, 0x0016cc210, 0x000e8383e, 0x211c42126, 0x00118c66d, 0x00118c544, 0x00118d6aa,
    0x001151151, 0x00118bc2e, 0x001f1111f, 0x088441082, 0x108421084, 0x208411088, 0x0008a8800,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rasterize_display_list, SoftwareResources};
    use makepad_web_types::{DisplayList, Size};

    #[test]
    fn ahem_shapes_spaces_and_unicode_ignorables() {
        assert_eq!(ahem_glyph_shape('X'), AhemGlyphShape::FullSquare);
        assert_eq!(ahem_glyph_shape('x'), AhemGlyphShape::FullSquare);
        assert_eq!(ahem_glyph_shape('\u{00C9}'), AhemGlyphShape::AscenderBar);
        assert_eq!(ahem_glyph_shape('p'), AhemGlyphShape::DescenderBar);
        assert_eq!(ahem_glyph_shape('\u{03A5}'), AhemGlyphShape::VerticalBar);
        assert_eq!(ahem_glyph_shape('\u{03A7}'), AhemGlyphShape::HorizontalBar);
        assert_eq!(ahem_glyph_shape('\u{2009}'), AhemGlyphShape::Blank);

        let ahem = FontSpec { size_px: 10.0, families: FontSpec::families_from_strs(&["Ahem"]), ..FontSpec::default() };
        assert!((AhemTextMeasurer.measure_width(&ahem, "\u{2009}") - 2.0).abs() < 1e-3);
        assert!((AhemTextMeasurer.measure_width(&ahem, "\u{200A}") - 1.0).abs() < 1e-3);

        let zero = FontSpec { size_px: 0.0, ..FontSpec::default() };
        assert_eq!(AhemTextMeasurer.font_metrics(&zero), FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 });
        assert_eq!(AhemTextMeasurer.measure_width(&zero, "abc"), 0.0);

        let sans = FontSpec { size_px: 10.0, ..FontSpec::default() };
        assert_eq!(AhemTextMeasurer.measure_width(&sans, "\u{200C}\u{200D}\u{FE00}\u{E0100}\u{00AD}"), 0.0);
        assert!(AhemTextMeasurer.measure_width(&sans, "\u{000B}") > 0.0, "Cc controls keep non-zero advance in non-Ahem");
    }

    #[test]
    fn measured_cells_match_the_rasterized_ink() {
        let mut measurer = SoftwareTextMeasurer::default();
        for (families, text) in [("Ahem", "p É"), ("sans-serif", "H H"), ("Ahem", "ΥΧ")] {
            let font = FontSpec { size_px: 20.0, letter_spacing: 1.0, families: FontSpec::families_from_strs(&[families]), ..Default::default() };
            let pos = Point::new(2.0, 3.0);
            let (width, bounds) = measurer.measure_ink(pos, &font, text);
            assert_eq!(width, measurer.measure_width(&font, text));
            assert_eq!(measurer.measure_ink(pos, &font, " ").1, None);
            let mut list = DisplayList::new(Size::new(80.0, 32.0), Size::ZERO, Color::WHITE);
            list.push_text_run(pos, 80.0, text, &font, Color::BLACK, Default::default());
            let fb = rasterize_display_list(&list, &SoftwareResources::default());
            let mut ink = [80, 32, 0, 0];
            for y in 0..32 {
                for x in 0..80 {
                    if fb.pixel(x, y) != Color::WHITE {
                        ink = [ink[0].min(x), ink[1].min(y), ink[2].max(x + 1), ink[3].max(y + 1)];
                    }
                }
            }
            let r = bounds.unwrap();
            assert_eq!([r.x, r.y, r.right(), r.bottom()], ink.map(|n| n as f32), "{text}");
        }
    }

    #[test]
    fn a_variable_downloaded_face_draws_and_measures_at_the_run_weight() {
        // Its default instance is the axis default; a run asking for another weight draws that
        // instance's outlines and advances (CSS Fonts 4 §7.2), within the weights its rule declares.
        let bytes = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../widgets/sheets/resources/LexendZetta-Variable.ttf")).expect("workspace font fixture");
        let mut fonts = SoftwareFonts::default();
        assert!(fonts.put(1, "Var", 100, 900, false, &[], &bytes));
        assert!(fonts.put(2, "Bold", 700, 700, false, &[], &bytes));
        let res = SoftwareResources { fonts: fonts.clone(), ..Default::default() };
        let mut measurer = SoftwareTextMeasurer { fonts };
        let font = |family: &str, weight| FontSpec { size_px: 40.0, weight, families: FontSpec::families_from_strs(&[family]), ..Default::default() };
        let ink = |font: &FontSpec| {
            let mut list = DisplayList::new(Size::new(160.0, 60.0), Size::ZERO, Color::WHITE);
            list.push_text_run(Point::new(2.0, 2.0), 160.0, "NO", font, Color::BLACK, Default::default());
            let fb = rasterize_display_list(&list, &res);
            (0..60).flat_map(|y| (0..160).map(move |x| (x, y))).filter(|&(x, y)| fb.pixel(x, y).r < 128).count()
        };
        let inks = [100, 400, 600, 900].map(|w| ink(&font("Var", w)));
        assert!(inks.windows(2).all(|w| w[0] < w[1]), "heavier weights ink more: {inks:?}");
        assert_eq!(ink(&font("Bold", 100)), ink(&font("Var", 700)), "a weight outside the declared range clamps to it");
        let widths = [100, 900].map(|w| measurer.measure_width(&font("Var", w), "NO"));
        assert!(widths[0] < widths[1], "advances follow the weight: {widths:?}");
        let (width, bounds) = measurer.measure_ink(Point::ZERO, &font("Var", 900), "NO");
        assert_eq!(width, widths[1]);
        assert!(bounds.is_some_and(|b| b.width > 0.0 && b.right() <= width + 1.0), "ink is measured on the same instance");
    }

    #[test]
    fn small_triangles_in_the_fallback_face_have_directional_ink() {
        let font = FontSpec { size_px: 20.0, ..Default::default() };
        let mut list = DisplayList::new(Size::new(48.0, 20.0), Size::ZERO, Color::WHITE);
        list.push_text_run(Point::ZERO, 48.0, "▸◂▴▾", &font, Color::BLACK, Default::default());
        let fb = rasterize_display_list(&list, &SoftwareResources::default());
        for (x, y) in [(3, 5), (19, 5), (25, 11), (37, 7)] {
            assert_eq!(fb.pixel(x, y), Color::BLACK);
        }
        for (x, y) in [(7, 5), (15, 5), (25, 7), (37, 11)] {
            assert_eq!(fb.pixel(x, y), Color::WHITE);
        }
    }

    #[test]
    fn an_empty_run_draws_nothing_and_a_transparent_space_decorates_its_whole_width() {
        let ahem = FontSpec { size_px: 20.0, families: FontSpec::families_from_strs(&["Ahem"]), ..FontSpec::default() };
        let underline = TextDecoration { underline: true, color: Color::rgb(255, 0, 0), ..TextDecoration::default() };
        let draw = |text: &str, color: Color| {
            let mut list = DisplayList::new(Size::new(80.0, 30.0), Size::ZERO, Color::WHITE);
            list.push_text_run(Point::ZERO, 60.0, text, &ahem, color, underline);
            rasterize_display_list(&list, &SoftwareResources::default())
        };
        let fb = draw("", Color::BLACK);
        assert!((0..80).all(|x| (0..30).all(|y| fb.pixel(x, y) == Color::WHITE)), "an empty run draws no decoration");
        // The 20px space is a third of the run: its underline still spans all 60px.
        let fb = draw(" ", Color::TRANSPARENT);
        assert_eq!((fb.pixel(5, 18), fb.pixel(55, 18), fb.pixel(65, 18)), (Color::rgb(255, 0, 0), Color::rgb(255, 0, 0), Color::WHITE));
    }

    #[test]
    fn line_through_stays_centered_as_its_thickness_changes() {
        let font = FontSpec { size_px: 20.0, ..Default::default() };
        for (requested, top, bottom) in [(0.3, 16, 17), (2.3, 15, 17), (24., 4, 28)] {
            let deco = TextDecoration { line_through: true, thickness: Some(requested), color: Color::BLACK, ..Default::default() };
            let mut list = DisplayList::new(Size::new(20., 32.), Size::ZERO, Color::WHITE);
            list.push_text_run(Point::new(0., 6.), 20., " ", &font, Color::TRANSPARENT, deco);
            let fb = rasterize_display_list(&list, &SoftwareResources::default());
            for y in 0..32 {
                assert_eq!(fb.pixel(5, y), if (top..bottom).contains(&y) { Color::BLACK } else { Color::WHITE });
            }
        }
    }

    #[test]
    fn underline_paints_under_glyphs_and_line_through_over_glyphs() {
        let ahem = FontSpec { size_px: 20.0, families: FontSpec::families_from_strs(&["Ahem"]), ..FontSpec::default() };
        let deco = TextDecoration { underline: true, line_through: true, color: Color::rgb(255, 0, 0), ..TextDecoration::default() };
        let mut list = DisplayList::new(Size::new(40.0, 30.0), Size::ZERO, Color::WHITE);
        list.push_text_run(Point::new(0.0, 0.0), 20.0, "X", &ahem, Color::rgb(0, 128, 0), deco);
        let fb = rasterize_display_list(&list, &SoftwareResources::default());
        assert_eq!(fb.pixel(10, 18), Color::rgb(0, 128, 0), "underline stays behind opaque Ahem glyph");
        assert_eq!(fb.pixel(10, 9), Color::rgb(255, 0, 0), "line-through paints over the glyph");
    }
}
