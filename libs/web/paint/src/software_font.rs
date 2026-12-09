#![forbid(unsafe_code)]
//! Downloaded font faces for software text measurement and painting.

use crate::software_glyf::Outlines;
use makepad_web_types::FontSpec;
use std::{collections::HashMap, fmt, sync::Arc};

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))
}

fn table_slice<'a>(data: &'a [u8], record: &[u8]) -> Option<&'a [u8]> {
    let start = usize::try_from(u32_at(record, 8)?).ok()?;
    let len = usize::try_from(u32_at(record, 12)?).ok()?;
    data.get(start..)?.get(..len)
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

fn cmap_subtable(cmap: &[u8]) -> Option<&[u8]> {
    let count = usize::from(u16_at(cmap, 2)?);
    let records = cmap.get(4..)?.get(..count.checked_mul(8)?)?;
    records.chunks_exact(8).filter_map(|record| {
        let sub = cmap.get(usize::try_from(u32_at(record, 4)?).ok()?..)?;
        let format = u16_at(sub, 0)?;
        let rank = match (u16_at(record, 0)?, u16_at(record, 2)?, format) {
            (3, 10, 12) => 0,
            (3, 1, 4) => 1,
            (0, _, 4 | 12) => 2,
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
        Some((rank, sub))
    }).min_by_key(|(rank, _)| *rank).map(|(_, sub)| sub)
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

/// The character map, horizontal advances, family identity and (TrueType only) the
/// glyph outlines of one sfnt face. Faces without `glyf` draw bitmap stand-ins.
pub struct SfntFace {
    upem: f32,
    advances: Box<[u16]>,
    cmap: Box<[u8]>,
    ahem: bool,
    outlines: Option<Outlines>,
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
        for record in directory.chunks_exact(16) {
            // Collection directories also use offsets from the start of the entire file.
            let table = Some(table_slice(sfnt, record)?);
            match record.get(..4)? {
                b"head" => head = table,
                b"hhea" => hhea = table,
                b"maxp" => maxp = table,
                b"hmtx" => hmtx = table,
                b"cmap" => cmap = table,
                b"name" => name = table,
                b"loca" => loca = table,
                b"glyf" => glyf = table,
                _ => {}
            }
        }
        let head = head?;
        let upem = u16_at(head, 18)?;
        if !(16..=16384).contains(&upem) { return None; }
        let hmtx = hmtx?;
        let nh = usize::from(u16_at(hhea?, 34)?.min(u16_at(maxp?, 4)?)).min(hmtx.len() / 4);
        if nh == 0 { return None; }
        let cmap = cmap_subtable(cmap?)?;
        let advances = hmtx.get(..nh.checked_mul(4)?)?.chunks_exact(4)
            .map(|metric| u16_at(metric, 0)).collect::<Option<_>>()?;
        Some(Self {
            upem: f32::from(upem),
            advances,
            cmap: cmap.into(),
            ahem: name.and_then(ahem_family_name).unwrap_or(false),
            // Optional: a CFF face, or unreadable outline tables, keeps the bitmap fallback.
            outlines: loca.zip(glyf).and_then(|(loca, glyf)| Outlines::new(u16_at(head, 50)? as i16, loca, glyf)),
        })
    }

    pub fn glyph(&self, ch: char) -> Option<u16> {
        let id = match u16_at(&self.cmap, 0)? {
            4 => Segments::read(&self.cmap)?.glyph(u16::try_from(ch as u32).ok()?)?,
            12 => {
                let groups = cmap12_groups(&self.cmap)?;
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

    pub fn advance_em(&self, glyph: u16) -> f32 {
        // Parsing guarantees at least one long metric. Later glyphs repeat its last advance.
        f32::from(self.advances[usize::from(glyph).min(self.advances.len() - 1)]) / self.upem
    }

    pub fn is_ahem(&self) -> bool { self.ahem }

    pub(crate) fn units_per_em(&self) -> f32 { self.upem }

    pub(crate) fn outlines(&self) -> Option<&Outlines> { self.outlines.as_ref() }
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
        let Some(parsed) = SfntFace::parse(sfnt) else { return false };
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
        for family in &font.families {
            let family = family_name(family);
            if family.eq_ignore_ascii_case("ahem") {
                families.push(FamilySlot::Ahem);
                break;
            }
            let mut list: Vec<_> = self.faces.iter().rev()
                .filter(|f| f.family.eq_ignore_ascii_case(family)).collect();
            if !list.is_empty() {
                // Stable sort preserves reverse document order for equally ranked faces.
                list.sort_by_key(|f| {
                    let nearest_weight = font.weight.clamp(f.weight.0, f.weight.1);
                    (f.italic != font.italic, font.weight.abs_diff(nearest_weight))
                });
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

/// Selects the face for the *source* character `base` by family, style, weight and
/// `unicode-range` (CSS Fonts 4 §5), and its glyph there.
pub(crate) fn resolve_base<'a>(faces: &RunFaces<'a>, base: char) -> ResolvedGlyph<'a> {
    for family in &faces.families {
        let FamilySlot::Faces(list) = family else { return ResolvedGlyph::Ahem };
        for &f in list {
            if !f.ranges.is_empty() && !f.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&(base as u32))) {
                continue;
            }
            if let Some(id) = f.sfnt.glyph(base) {
                return if f.sfnt.is_ahem() { ResolvedGlyph::Ahem } else { ResolvedGlyph::Face { face: &f.sfnt, id } };
            }
        }
    }
    ResolvedGlyph::Synthetic
}

/// The glyph of a contextual form `candidate` in the face the source character already
/// selected, or `base_id` when that face lacks it. Never a fresh CSS fallback: the
/// form's own `unicode-range` and cmap elsewhere must not move a letter to another face.
pub(crate) fn positional_id(face: &SfntFace, base_id: u16, candidate: Option<char>) -> u16 {
    candidate.and_then(|c| face.glyph(c)).unwrap_or(base_id)
}

impl RunFaces<'_> {
    pub(crate) fn primary_is_ahem(&self) -> bool { matches!(resolve_base(self, ' '), ResolvedGlyph::Ahem) }
}
