//! Text measurement (`AhemTextMeasurer`) and deterministic software glyph rasterization.

use super::Raster;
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

/// Horizontal advance of `ch` in non-Ahem fallback metrics, in units of `em`.
fn non_ahem_advance(ch: char) -> f32 {
    if default_ignorable(ch) {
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

impl TextMeasurer for AhemTextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let em = font.size_px.max(0.0);
        if is_ahem_font(font) {
            return FontMetrics { ascent: em * 0.8, descent: em * 0.2, line_height: em };
        }
        if em <= 0.0 {
            return FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
        }
        FixedTextMeasurer.font_metrics(font)
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        let em = font.size_px.max(0.0);
        if is_ahem_font(font) {
            return text.chars().map(ahem_advance).sum::<f32>() * em + font.spacing(text);
        }
        text.chars().map(non_ahem_advance).sum::<f32>() * em + font.spacing(text)
    }
}

impl Raster<'_> {
    pub(super) fn text(&mut self, pos: Point, max_width: f32, text: &str, font: &FontSpec, color: Color, decoration: TextDecoration) {
        let em = font.size_px.max(0.0);
        let run_width = AhemTextMeasurer.measure_width(font, text);
        let deco_width = if max_width.is_finite() && max_width > 0. { max_width } else { run_width };
        let thickness = decoration.thickness.unwrap_or((em / 12.0).max(1.0));
        let ink = if decoration.color.a == 0 { color } else { decoration.color };
        let has_deco = run_width > 0.0 && thickness > 0.0;
        // CSS 2.1 Appendix E.2 / Text Decoration 3: underline and overline paint under the glyphs.
        if has_deco && (decoration.underline || decoration.overline) {
            let ascent = AhemTextMeasurer.font_metrics(font).ascent;
            let underline = decoration.underline_offset.map_or(em * 0.9, |o| ascent + o);
            if decoration.underline {
                self.decoration(Rect::new(pos.x, pos.y + underline, deco_width, thickness), decoration.style, ink, false);
            }
            if decoration.overline {
                self.decoration(Rect::new(pos.x, pos.y, deco_width, thickness), decoration.style, ink, true);
            }
        }
        let mut x = pos.x;
        // Each cluster ends with the letter and word spacing of its font; none is zero.
        let clusters = || makepad_web_types::spacing_clusters(text).map(|c| (c, font.cluster_spacing(c)));
        if is_ahem_font(font) {
            for (cluster, gap) in clusters() {
                for ch in cluster.chars() {
                    let adv = ahem_advance(ch) * em;
                    if adv <= 0.0 {
                        continue;
                    }
                    let box_rect = match ahem_glyph_shape(ch) {
                        AhemGlyphShape::Blank => None,
                        AhemGlyphShape::FullSquare => Some((0.0, 0.0, adv, em)),
                        AhemGlyphShape::AscenderBar => Some((0.0, 0.0, adv, 0.8 * em)),
                        AhemGlyphShape::DescenderBar => Some((0.0, 0.8 * em, adv, 0.2 * em)),
                        AhemGlyphShape::VerticalBar => Some((0.2 * em, 0.0, 0.2 * em, em)),
                        AhemGlyphShape::HorizontalBar => Some((0.0, 0.2 * em, adv, 0.2 * em)),
                    };
                    if let Some((gx, gy, gw, gh)) = box_rect {
                        self.fill(Rect::new(x + gx, pos.y + gy, gw, gh), BorderRadii::ZERO, color);
                    }
                    x += adv;
                }
                x += gap;
            }
        } else if em > 0.0 {
            let cell_h = 0.8 * em / 8.0;
            for (ch, gap) in clusters().flat_map(|(c, gap)| {
                let last = c.chars().count() - 1;
                c.chars().enumerate().map(move |(i, ch)| (ch, if i == last { gap } else { 0.0 }))
            }) {
                let advance = non_ahem_advance(ch) * em;
                if advance <= 0.0 {
                    x += gap;
                    continue;
                }
                let code = ch as u32;
                let cell_w = advance / 6.0;
                // CSS Text 3 §4.1.2: Cc control characters render visibly (except \t/\n/\r already handled by layout).
                let blank = !ch.is_control() && ch.is_whitespace();
                let bits = if (0x20..0x7F).contains(&code) {
                    FONT_5X7[(code - 0x20) as usize]
                } else if blank {
                    0
                } else {
                    BOX_GLYPH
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
                            x + start as f32 * cell_w,
                            pos.y + (row + 1) as f32 * cell_h,
                            (col - start) as f32 * cell_w,
                            cell_h,
                        );
                        self.fill(cell, BorderRadii::ZERO, color);
                    }
                }
                x += advance + gap;
            }
        }
        // Line-through paints over the glyphs.
        if has_deco && decoration.line_through {
            self.decoration(Rect::new(pos.x, pos.y + em * 0.45, deco_width, thickness), decoration.style, ink, false);
        }
    }
}

/// A hollow box for characters outside printable ASCII.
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
    use makepad_web_types::{DisplayItem, DisplayList, Size};

    #[test]
    fn ahem_shapes_spaces_and_unicode_ignorables() {
        assert_eq!(ahem_glyph_shape('X'), AhemGlyphShape::FullSquare);
        assert_eq!(ahem_glyph_shape('x'), AhemGlyphShape::FullSquare);
        assert_eq!(ahem_glyph_shape('\u{00C9}'), AhemGlyphShape::AscenderBar);
        assert_eq!(ahem_glyph_shape('p'), AhemGlyphShape::DescenderBar);
        assert_eq!(ahem_glyph_shape('\u{03A5}'), AhemGlyphShape::VerticalBar);
        assert_eq!(ahem_glyph_shape('\u{03A7}'), AhemGlyphShape::HorizontalBar);
        assert_eq!(ahem_glyph_shape('\u{2009}'), AhemGlyphShape::Blank);

        let ahem = FontSpec { size_px: 10.0, families: vec!["Ahem".into()], ..FontSpec::default() };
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
    fn underline_paints_under_glyphs_and_line_through_over_glyphs() {
        let ahem = FontSpec { size_px: 20.0, families: vec!["Ahem".into()], ..FontSpec::default() };
        let deco = TextDecoration { underline: true, line_through: true, color: Color::rgb(255, 0, 0), ..TextDecoration::default() };
        let list = DisplayList {
            viewport: Size::new(40.0, 30.0),
            content_size: Size::ZERO,
            background: Color::WHITE,
            items: vec![DisplayItem::TextRun {
                pos: Point::new(0.0, 0.0),
                max_width: 20.0,
                text: "X".into(),
                font: ahem,
                color: Color::rgb(0, 128, 0),
                decoration: deco,
            }],
        };
        let fb = rasterize_display_list(&list, &SoftwareResources::default());
        assert_eq!(fb.pixel(10, 18), Color::rgb(0, 128, 0), "underline stays behind opaque Ahem glyph");
        assert_eq!(fb.pixel(10, 9), Color::rgb(255, 0, 0), "line-through paints over the glyph");
    }
}
