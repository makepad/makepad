#![forbid(unsafe_code)]
//! Downloaded font faces for software text measurement and painting.

use crate::software_glyf::Outlines;
use harfrust::{Direction, FontRef, GlyphBuffer, ShapeOptions, ShaperData, UnicodeBuffer};
use makepad_web_css::font_weight_rank;
use makepad_web_types::{spacing_clusters, FontSpec};
use std::{collections::HashMap, fmt, ops::Range, sync::Arc};

const WGHT: ttf_parser::Tag = ttf_parser::Tag::from_bytes(b"wght");

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

fn table_range(data: &[u8], record: &[u8]) -> Option<Range<usize>> {
    let start = usize::try_from(u32_at(record, 8)?).ok()?;
    let len = usize::try_from(u32_at(record, 12)?).ok()?;
    let range = start..start.checked_add(len)?;
    data.get(range.clone())?;
    Some(range)
}

type Word = [u8; 2];

struct Segments<'a> {
    ends: &'a [Word],
    starts: &'a [Word],
    deltas: &'a [Word],
    // Each idRangeOffset is relative to its own address in this array.
    ranges_and_glyphs: &'a [u8],
}

impl<'a> Segments<'a> {
    fn read(sub: &'a [u8]) -> Option<Self> {
        let bytes = usize::from(u16_at(sub, 6)?); // segCountX2
        if bytes == 0 || bytes % 2 != 0 { return None; }
        let (ends, tail) = sub.get(14..)?.split_at_checked(bytes)?;
        let (starts, tail) = tail.get(2..)?.split_at_checked(bytes)?;
        let (deltas, ranges_and_glyphs) = tail.split_at_checked(bytes)?;
        ranges_and_glyphs.get(..bytes)?;
        Some(Self {
            ends: ends.as_chunks().0,
            starts: starts.as_chunks().0,
            deltas: deltas.as_chunks().0,
            ranges_and_glyphs,
        })
    }

    fn glyph(&self, code: u16) -> Option<u16> {
        let i = self.ends.partition_point(|end| u16::from_be_bytes(*end) < code);
        let end = u16::from_be_bytes(*self.ends.get(i)?);
        let start = u16::from_be_bytes(*self.starts.get(i)?);
        if end < start || code > end { return None; }
        let index = code.checked_sub(start)?;
        let delta = u16::from_be_bytes(*self.deltas.get(i)?);
        let range_word = self.ranges_and_glyphs.get(i.checked_mul(2)?..)?;
        let offset = usize::from(u16_at(range_word, 0)?);
        let base = if offset == 0 {
            code
        } else {
            // Offsets point past the remaining idRangeOffset words into glyphIdArray.
            if offset % 2 != 0 || offset < self.ends.len().checked_sub(i)?.checked_mul(2)? {
                return None;
            }
            let glyphs = range_word.get(offset..)?;
            let base = u16_at(glyphs, usize::from(index).checked_mul(2)?)?;
            if base == 0 { return None; }
            base
        };
        Some(base.wrapping_add(delta))
    }
}

fn cmap12_groups(sub: &[u8]) -> Option<&[[u8; 12]]> {
    let count = usize::try_from(u32_at(sub, 12)?).ok()?;
    Some(sub.get(16..)?.get(..count.checked_mul(12)?)?.as_chunks().0)
}

struct CharacterMap {
    base: Range<usize>,
    variants: Option<Range<usize>>,
}

fn cmap_subtables(cmap: &[u8], base: usize) -> Option<CharacterMap> {
    let count = usize::from(u16_at(cmap, 2)?);
    let records = cmap.get(4..)?.get(..count.checked_mul(8)?)?;
    let mut variants = None;
    let (_, base) = records.chunks_exact(8).filter_map(|record| {
        let offset = usize::try_from(u32_at(record, 4)?).ok()?;
        let sub = cmap.get(offset..)?;
        let start = base + offset;
        let format = u16_at(sub, 0)?;
        let rank = match (u16_at(record, 0)?, u16_at(record, 2)?, format) {
            (3, 10, 12) => 0,
            (3, 1, 4) => 1,
            (0, _, 4 | 12) => 2,
            (0, 5, 14) => {
                let sub = sub.get(..usize::try_from(u32_at(sub, 2)?).ok()?)?;
                ttf_parser::cmap::Subtable14::parse(sub)?;
                variants = Some(start..start + sub.len());
                return None;
            }
            _ => return None,
        };
        let sub = if format == 4 {
            let sub = sub.get(..usize::from(u16_at(sub, 2)?))?;
            Segments::read(sub)?;
            sub
        } else {
            let sub = sub.get(..usize::try_from(u32_at(sub, 4)?).ok()?)?;
            cmap12_groups(sub)?;
            sub
        };
        Some((rank, start..start + sub.len()))
    }).min_by_key(|(rank, _)| *rank)?;
    Some(CharacterMap { base, variants })
}

fn ahem_family_name(table: &[u8]) -> Option<bool> {
    if u16_at(table, 0)? > 1 { return None; }
    let count = usize::from(u16_at(table, 2)?);
    let strings = table.get(usize::from(u16_at(table, 4)?)..)?;
    let records = table.get(6..)?.get(..count.checked_mul(12)?)?;
    Some(records.chunks_exact(12).filter_map(|record| {
        if u16_at(record, 6)? != 1 { return None; }
        let name = strings.get(usize::from(u16_at(record, 10)?)..)?
            .get(..usize::from(u16_at(record, 8)?))?;
        Some(match u16_at(record, 0)? {
            0 | 3 => name.len() == 8 && name.as_chunks::<2>().0.iter().zip(b"Ahem")
                .all(|(word, letter)| u8::try_from(u16::from_be_bytes(*word))
                    .is_ok_and(|ascii| ascii.eq_ignore_ascii_case(letter))),
            1 => name.eq_ignore_ascii_case(b"Ahem"),
            _ => false,
        })
    }).any(|matched| matched))
}

/// One copy of the sfnt bytes backs the shaper and all outline tables.
pub struct SfntFace {
    bytes: Box<[u8]>,
    upem: f32,
    advances: Box<[u16]>,
    cmap: CharacterMap,
    ahem: bool,
    glyf: Option<(i16, Range<usize>, Range<usize>)>,
    cff: Option<Range<usize>>,
    shaper: Option<Box<ShaperData>>,
    legacy_kern: bool,
    /// A variable face's `wght` axis: `(min, default, max)`.
    wght_axis: Option<(f32, f32, f32)>,
    /// The weights its `@font-face` rule declares it for (CSS Fonts 4 §4.4).
    declared_weights: (u16, u16),
}

impl SfntFace {
    pub fn parse(sfnt: &[u8]) -> Option<Self> {
        let font = if sfnt.starts_with(b"ttcf") {
            if u32_at(sfnt, 8)? == 0 { return None; }
            sfnt.get(usize::try_from(u32_at(sfnt, 12)?).ok()?..)?
        } else { sfnt };
        if !matches!(font.get(..4)?, b"\x00\x01\x00\x00" | b"OTTO" | b"true") { return None; }
        let count = usize::from(u16_at(font, 4)?);
        let directory = font.get(12..)?.get(..count.checked_mul(16)?)?;
        let (mut head, mut hhea, mut maxp, mut hmtx, mut cmap, mut name, mut loca, mut glyf) = Default::default();
        let (mut cff, mut shaping, mut positioning, mut kern, mut variable) = (None, false, false, false, false);
        for record in directory.chunks_exact(16) {
            // Collection directories also use offsets from the start of the entire file.
            let range = table_range(sfnt, record)?;
            let table = sfnt.get(range.clone());
            match record.get(..4)? {
                b"head" => head = table,
                b"hhea" => hhea = table,
                b"maxp" => maxp = table,
                b"hmtx" => hmtx = table,
                b"cmap" => cmap = cmap_subtables(table?, range.start),
                b"name" => name = table,
                b"loca" => loca = Some(range),
                b"glyf" => glyf = Some(range),
                // CID-keyed fonts can have a separate FontMatrix per font
                // dictionary. The outline path below uses a single em scale.
                b"CFF " => cff = ttf_parser::cff::Table::parse(table?)
                    .filter(|t| t.glyph_cid(ttf_parser::GlyphId(0)).is_none()).map(|_| range),
                b"GSUB" | b"morx" => shaping = true,
                b"kern" => kern = true,
                b"GPOS" => positioning = true,
                b"fvar" => variable = true,
                _ => {}
            }
        }
        let head = head?;
        let upem = u16_at(head, 18)?;
        if !(16..=16384).contains(&upem) { return None; }
        let hmtx = hmtx?;
        let nh = usize::from(u16_at(hhea?, 34)?.min(u16_at(maxp?, 4)?)).min(hmtx.len() / 4);
        if nh == 0 { return None; }
        let advances = hmtx.get(..nh.checked_mul(4)?)?.chunks_exact(4)
            .map(|metric| u16_at(metric, 0)).collect::<Option<_>>()?;
        let glyf = loca.zip(glyf).and_then(|(loca, glyf)| {
            let format = u16_at(head, 50)? as i16;
            Outlines::new(format, &sfnt[loca.clone()], &sfnt[glyf.clone()])?;
            Some((format, loca, glyf))
        });
        // The display list does not carry variation coordinates. Keep advances
        // and outlines on the same static face until it can identify an instance.
        let shaper = if !variable && (shaping || positioning || kern) && (glyf.is_some() || cff.is_some()) {
            FontRef::from_index(sfnt, 0).ok().map(|font| Box::new(ShaperData::new(&font)))
        } else { None };
        let wght_axis = if variable && glyf.is_some() {
            let face = ttf_parser::Face::parse(sfnt, 0).ok();
            face.and_then(|face| face.variation_axes().into_iter().find(|a| a.tag == WGHT)
                .map(|a| (a.min_value, a.def_value, a.max_value)))
        } else { None };
        Some(Self {
            bytes: sfnt.into(),
            upem: f32::from(upem),
            advances,
            cmap: cmap?,
            ahem: name.and_then(ahem_family_name).unwrap_or(false),
            glyf, cff, shaper, legacy_kern: kern && !positioning,
            wght_axis, declared_weights: (1, 1000),
        })
    }

    /// The `wght` a run asking for CSS `weight` draws this face at (CSS Fonts 4 §4.4, §7.2):
    /// the weight within the range the face is declared for, then within its axis. `None` for
    /// a face without a `wght` axis, or at the axis default, which the static tables already hold.
    pub(crate) fn wght(&self, weight: u16) -> Option<f32> {
        let (min, default, max) = self.wght_axis?;
        let (lo, hi) = self.declared_weights;
        let wght = f32::from(weight.clamp(lo, hi)).clamp(min, max);
        (wght != default).then_some(wght)
    }

    /// The face with its `wght` axis at `wght`: its outlines and advances vary with it (`gvar`, `HVAR`).
    pub(crate) fn varied(&self, wght: f32) -> Option<ttf_parser::Face<'_>> {
        let mut face = ttf_parser::Face::parse(&self.bytes, 0).ok()?;
        face.set_variation(WGHT, wght)?;
        Some(face)
    }

    pub fn glyph(&self, ch: char) -> Option<u16> {
        let cmap = &self.bytes[self.cmap.base.clone()];
        let id = match u16_at(cmap, 0)? {
            4 => Segments::read(cmap)?.glyph(u16::try_from(ch as u32).ok()?)?,
            12 => {
                let groups = cmap12_groups(cmap)?;
                let code = ch as u32;
                let i = groups.partition_point(|group| u32_at(group, 4).is_some_and(|end| end < code));
                let group = groups.get(i)?;
                let index = code.checked_sub(u32_at(group, 0)?)?;
                if code > u32_at(group, 4)? { return None; }
                u16::try_from(u32_at(group, 8)?.checked_add(index)?).ok()?
            }
            _ => return None,
        };
        (id != 0).then_some(id)
    }

    fn variant(&self, base: char, selector: char) -> Option<u16> {
        use ttf_parser::cmap::{GlyphVariationResult, Subtable14};
        let variants = Subtable14::parse(&self.bytes[self.cmap.variants.clone()?])?;
        match variants.glyph_index(base as u32, selector as u32)? {
            GlyphVariationResult::UseDefault => self.glyph(base),
            GlyphVariationResult::Found(id) => (id.0 != 0).then_some(id.0),
        }
    }

    pub fn advance_em(&self, glyph: u16) -> f32 {
        // Parsing guarantees at least one long metric. Later glyphs repeat its last advance.
        f32::from(self.advances[usize::from(glyph).min(self.advances.len() - 1)]) / self.upem
    }

    /// [`Self::advance_em`] for a run asking for CSS `weight`, which a variable face draws at its `wght`.
    pub(crate) fn advance_em_at(&self, glyph: u16, weight: u16) -> f32 {
        self.wght(weight).and_then(|wght| self.varied(wght)?.glyph_hor_advance(ttf_parser::GlyphId(glyph)))
            .map_or_else(|| self.advance_em(glyph), |advance| f32::from(advance) / self.upem)
    }

    pub fn is_ahem(&self) -> bool { self.ahem }

    pub(crate) fn units_per_em(&self) -> f32 { self.upem }

    pub(crate) fn has_outlines(&self) -> bool { self.glyf.is_some() || self.cff.is_some() }

    pub(crate) fn can_shape(&self) -> bool { self.shaper.is_some() }

    pub(crate) fn outlines(&self) -> Option<Outlines<&[u8]>> {
        let (format, loca, glyf) = self.glyf.as_ref()?;
        Outlines::new(*format, &self.bytes[loca.clone()], &self.bytes[glyf.clone()])
    }

    pub(crate) fn cff(&self) -> Option<ttf_parser::cff::Table<'_>> {
        ttf_parser::cff::Table::parse(&self.bytes[self.cff.clone()?])
    }

    pub(crate) fn shape(&self, text: &str, spaced: bool) -> Option<GlyphBuffer> {
        let data = self.shaper.as_ref()?;
        let font = FontRef::from_index(&self.bytes, 0).ok()?;
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        // The layout engine already orders bidi runs and resolves Arabic
        // joining across fragment boundaries. Never reverse that output again.
        if buffer.direction() != Direction::LeftToRight { return None; }
        // FontSpec has no feature settings or neighbouring fragment context.
        // For auto kerning use only the legacy pair table. Keep GPOS mark
        // placement and the default OpenType substitutions within clusters.
        let disable = [*b"kern", *b"liga", *b"clig", *b"dlig", *b"hlig", *b"calt"]
            .map(|tag| harfrust::Feature::new(harfrust::Tag::new(&tag), 0, ..));
        let options = |spaced| ShapeOptions::new().features(
            &disable[usize::from(self.legacy_kern)..if spaced { disable.len() } else { 1 }]);
        let shaper = data.shaper(&font).build();
        let mut glyphs = shaper.shape(buffer, options(spaced));
        // Layout can split a run at any spacing cluster. As for letter-spaced
        // text (CSS Text 3 §8.2), avoid optional ligatures that consume such
        // boundaries. Keep required shaping even when it combines clusters.
        if !spaced && glyphs.glyph_infos().len() < spacing_clusters(text).count() {
            let mut buffer = glyphs.clear();
            buffer.push_str(text);
            buffer.guess_segment_properties();
            glyphs = shaper.shape(buffer, options(true));
        }
        glyphs.glyph_infos().iter().all(|g| g.glyph_id != 0 && g.glyph_id <= u32::from(u16::MAX)
            && (g.cluster as usize) < text.len() && text.is_char_boundary(g.cluster as usize)).then_some(glyphs)
    }
}

#[derive(Clone)]
struct Face {
    handle: u64,
    family: String,
    weight: (u16, u16),
    italic: bool,
    ranges: Box<[(u32, u32)]>,
    sfnt: Arc<SfntFace>,
}

fn family_name(family: &str) -> &str {
    family.trim().trim_matches(['\'', '"']).trim()
}

/// The document's downloaded faces in CSS font-face order. Clones share a snapshot.
#[derive(Clone, Default)]
pub struct SoftwareFonts {
    faces: Arc<Vec<Face>>,
}

impl fmt::Debug for SoftwareFonts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SoftwareFonts").field("face_count", &self.faces.len()).finish()
    }
}

impl SoftwareFonts {
    /// Install or replace a handle in place. Invalid font data leaves the registry intact.
    #[allow(clippy::too_many_arguments)]
    pub fn put(&mut self, handle: u64, family: &str, weight_min: u16, weight_max: u16,
        italic: bool, unicode_ranges: &[(u32, u32)], sfnt: &[u8]) -> bool {
        let Some(mut parsed) = SfntFace::parse(sfnt) else { return false };
        parsed.declared_weights = (weight_min.min(weight_max), weight_min.max(weight_max));
        let face = Face {
            handle,
            family: family_name(family).to_ascii_lowercase(),
            weight: (weight_min.min(weight_max), weight_min.max(weight_max)),
            italic,
            ranges: unicode_ranges.into(),
            sfnt: Arc::new(parsed),
        };
        let faces = Arc::make_mut(&mut self.faces);
        if let Some(old) = faces.iter_mut().find(|f| f.handle == handle) {
            *old = face;
        } else {
            faces.push(face);
        }
        true
    }

    pub fn remove(&mut self, handle: u64) -> bool {
        let Some(i) = self.faces.iter().position(|f| f.handle == handle) else { return false };
        Arc::make_mut(&mut self.faces).remove(i);
        true
    }

    /// Move the listed handles first, keeping the others in their existing relative order.
    pub fn set_order(&mut self, handles: &[u64]) -> bool {
        let mut positions = HashMap::with_capacity(handles.len());
        for (i, &handle) in handles.iter().enumerate() {
            positions.entry(handle).or_insert(i);
        }
        let position = |f: &Face| positions.get(&f.handle).copied().unwrap_or(usize::MAX);
        if self.faces.iter().map(position).is_sorted() { return false; }
        Arc::make_mut(&mut self.faces).sort_by_key(position);
        true
    }

    pub fn clear(&mut self) -> bool {
        if self.is_empty() { return false; }
        *self = Self::default();
        true
    }

    pub fn is_empty(&self) -> bool { self.faces.is_empty() }

    pub(crate) fn run(&self, font: &FontSpec) -> RunFaces<'_> {
        let mut families = Vec::new();
        for family in font.families.iter() {
            let family = family_name(family);
            if family.eq_ignore_ascii_case("ahem") {
                families.push(FamilySlot::Ahem);
                continue;
            }
            let mut list: Vec<_> = self.faces.iter().rev()
                .filter(|f| f.family.eq_ignore_ascii_case(family)).collect();
            if !list.is_empty() {
                // Stable sort preserves reverse document order for equally ranked faces.
                list.sort_by_key(|f| (f.italic != font.italic, font_weight_rank(font.weight, f.weight)));
                families.push(FamilySlot::Faces(list));
            }
        }
        RunFaces { families }
    }
}

pub(crate) struct RunFaces<'a> {
    families: Vec<FamilySlot<'a>>,
}

enum FamilySlot<'a> {
    Ahem,
    Faces(Vec<&'a Face>),
}

/// The glyph a character draws with: Ahem's shapes, a face's glyph, or the synthetic fallback.
pub(crate) enum ResolvedGlyph<'a> {
    Ahem,
    Face { face: &'a SfntFace, id: u16 },
    Synthetic,
}

/// CSS Fonts 4 §5 cluster matching: prefer a face covering the entire variation
/// sequence. Keep the first match for the base if none supports the selector.
pub(crate) fn resolve_base<'a>(faces: &RunFaces<'a>, base: char, suffix: &str) -> ResolvedGlyph<'a> {
    let selector = suffix.chars().next().filter(|c| matches!(*c, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'));
    let mut fallback = None;
    for family in &faces.families {
        let FamilySlot::Faces(list) = family else {
            if super::software_text::triangle_bitmap(base).is_some() { continue; }
            if selector.is_none() { return ResolvedGlyph::Ahem; }
            fallback.get_or_insert(ResolvedGlyph::Ahem);
            continue;
        };
        for &f in list {
            if !f.ranges.is_empty() && !f.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&(base as u32))) {
                continue;
            }
            if let Some(id) = selector.and_then(|s| f.sfnt.variant(base, s)) {
                return ResolvedGlyph::Face { face: &f.sfnt, id };
            }
            if fallback.is_none() {
                if let Some(id) = f.sfnt.glyph(base) {
                    let glyph = if f.sfnt.is_ahem() { ResolvedGlyph::Ahem } else { ResolvedGlyph::Face { face: &f.sfnt, id } };
                    if selector.is_none() { return glyph; }
                    fallback = Some(glyph);
                }
            }
        }
    }
    fallback.unwrap_or(ResolvedGlyph::Synthetic)
}

/// The glyph of a contextual form `candidate` in the face the source character already
/// selected, or `base_id` when that face lacks it. Never a fresh CSS fallback: the
/// form's own `unicode-range` and cmap elsewhere must not move a letter to another face.
pub(crate) fn positional_id(face: &SfntFace, base_id: u16, candidate: Option<char>) -> u16 {
    candidate.and_then(|c| face.glyph(c)).unwrap_or(base_id)
}

impl RunFaces<'_> {
    pub(crate) fn primary_is_ahem(&self) -> bool { matches!(resolve_base(self, ' ', ""), ResolvedGlyph::Ahem) }
}

#[cfg(test)]
mod tests {
    use super::font_weight_rank;

    #[test]
    fn faces_are_searched_in_css_weight_order() {
        let order = |want: u16| {
            let mut weights = [100u16, 300, 400, 500, 600, 900];
            weights.sort_by_key(|&w| font_weight_rank(want, (w, w)));
            weights
        };
        assert_eq!(order(450), [500, 400, 300, 100, 600, 900]);
        assert_eq!(order(350), [300, 100, 400, 500, 600, 900]);
        assert_eq!(order(700), [900, 600, 500, 400, 300, 100]);
    }
}
