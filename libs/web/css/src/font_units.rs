#![forbid(unsafe_code)]
//! Font-relative units for downloadable faces (CSS Values 4 §6.1.1).

use crate::{InheritedStyle, PropId, WritingMode};
use std::borrow::Cow;
use std::collections::HashMap;

/// Fractions of an em measured from one face. A missing measurement is distinct from zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FaceUnitMetrics {
    pub x_height: Option<f32>,
    pub cap_height: Option<f32>,
    pub zero_h: Option<f32>,
    pub zero_v: Option<f32>,
    pub water_h: Option<f32>,
    pub water_v: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FaceUnitEntry {
    pub family_lower: String,
    pub weight_min: u16,
    pub weight_max: u16,
    pub italic: bool,
    pub unicode_ranges: Vec<(u32, u32)>,
    pub metrics: Option<FaceUnitMetrics>,
}

pub type FontUnitTable = std::sync::Arc<[FaceUnitEntry]>;

#[derive(Clone, Copy, Debug)]
struct IndexedFace {
    weight_min: u16,
    weight_max: u16,
    italic: bool,
    covers_space: bool,
    covers_zero: bool,
    covers_water: bool,
    metrics: Option<FaceUnitMetrics>,
}

/// Pre-indexed font-unit metrics grouped by lowercased family name, with U+0020/U+0030/U+6C34
/// `unicode-range` coverage precomputed once when the table is installed.
#[derive(Clone, Default)]
pub(crate) struct FontUnitIndex {
    raw: FontUnitTable,
    by_family: HashMap<String, Vec<IndexedFace>>,
}

impl FontUnitIndex {
    pub(crate) fn is_empty(&self) -> bool {
        self.by_family.is_empty()
    }

    pub(crate) fn replace(&mut self, table: FontUnitTable) -> bool {
        if self.raw == table {
            return false;
        }
        let mut by_family: HashMap<String, Vec<IndexedFace>> = HashMap::new();
        // Push in reverse order so equal-rank `min_by_key` prefers the later `@font-face`.
        for f in table.iter().rev() {
            let key = if f.family_lower.bytes().any(|b| b.is_ascii_uppercase()) {
                f.family_lower.to_ascii_lowercase()
            } else {
                f.family_lower.clone()
            };
            by_family.entry(key).or_default().push(IndexedFace {
                weight_min: f.weight_min,
                weight_max: f.weight_max,
                italic: f.italic,
                covers_space: covers(&f.unicode_ranges, 0x20),
                covers_zero: covers(&f.unicode_ranges, 0x30),
                covers_water: covers(&f.unicode_ranges, 0x6c34),
                metrics: f.metrics,
            });
        }
        self.raw = table;
        self.by_family = by_family;
        true
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct UnitRatios {
    pub ex: Option<f32>,
    pub ch: Option<f32>,
    pub cap: Option<f32>,
    pub ic: Option<f32>,
}

pub(crate) fn for_style(index: &FontUnitIndex, style: &InheritedStyle) -> Option<UnitRatios> {
    if index.is_empty() { return None; }
    let vertical = matches!(style.writing_mode(), WritingMode::VerticalRl | WritingMode::VerticalLr);
    let orientation = style.ext.as_ref().and_then(|e| e.extra(PropId::TextOrientation)).unwrap_or("mixed");
    resolve_indexed(index, &style.font_family, style.font_weight, style.font_italic, vertical, orientation)
}

fn covers(ranges: &[(u32, u32)], cp: u32) -> bool {
    ranges.is_empty() || ranges.iter().any(|&(lo, hi)| lo <= cp && cp <= hi)
}

fn resolve_indexed(index: &FontUnitIndex, families: &[String], weight: u16, italic: bool,
    vertical: bool, orientation: &str) -> Option<UnitRatios> {
    if index.is_empty() { return None; }
    let mut ratios = UnitRatios::default();
    let upright_zero = vertical && orientation == "upright";
    let upright_water = vertical && orientation != "sideways";
    let rank = |f: &&IndexedFace| (f.italic != italic, weight.abs_diff(weight.clamp(f.weight_min, f.weight_max)));
    for family in families {
        let key: Cow<'_, str> = if family.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(family.to_ascii_lowercase())
        } else {
            Cow::Borrowed(family.as_str())
        };
        let Some(faces) = index.by_family.get(key.as_ref()) else { return Some(ratios) };
        if ratios.ex.is_none() || ratios.cap.is_none() {
            // CSS Fonts 3/4: the "first available font" for `ex`/`cap` must include U+0020 SPACE.
            if let Some(m) = faces.iter().filter(|f| f.covers_space).min_by_key(rank).and_then(|f| f.metrics) {
                ratios.ex.get_or_insert(m.x_height.unwrap_or(0.5));
                ratios.cap.get_or_insert(m.cap_height.unwrap_or(0.7));
            }
        }
        if ratios.ch.is_none() {
            if let Some(m) = faces.iter().filter(|f| f.covers_zero).min_by_key(rank).and_then(|f| f.metrics) {
                // Upright text advances by the measured vertical `0`; a face known to hold the
                // digit without vertical metrics advances 1em. A face without it falls through.
                ratios.ch = if upright_zero { m.zero_v.or(m.zero_h.map(|_| 1.0)) } else { m.zero_h };
            }
        }
        if ratios.ic.is_none() {
            if let Some(m) = faces.iter().filter(|f| f.covers_water).min_by_key(rank).and_then(|f| f.metrics) {
                if let Some(h) = m.water_h {
                    ratios.ic = Some(if upright_water { m.water_v.unwrap_or(1.0) } else { h });
                }
            }
        }
        if ratios.ex.is_some() && ratios.cap.is_some() && ratios.ch.is_some() && ratios.ic.is_some() { break; }
    }
    ratios.ch.get_or_insert(if upright_zero { 1.0 } else { 0.5 });
    ratios.ic.get_or_insert(1.0);
    Some(ratios)
}

#[cfg(test)]
pub(crate) fn resolve(table: &[FaceUnitEntry], families: &[String], weight: u16, italic: bool,
    vertical: bool, orientation: &str) -> Option<UnitRatios> {
    if table.is_empty() { return None; }
    let mut index = FontUnitIndex::default();
    index.replace(table.to_vec().into());
    resolve_indexed(&index, families, weight, italic, vertical, orientation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ua::tests::{read, El};
    use crate::{parse_inline_style, StyleEngine};

    fn face(name: &str, metrics: FaceUnitMetrics) -> FaceUnitEntry {
        FaceUnitEntry { family_lower: name.to_ascii_lowercase(), weight_min: 400, weight_max: 400, italic: false, unicode_ranges: Vec::new(), metrics: Some(metrics) }
    }

    fn width(engine: &StyleEngine, decl: &str) -> String {
        read(&engine.compute_style(El("div"), None, &parse_inline_style(decl), Default::default()), "width")
    }

    #[test]
    fn font_units_empty_table_keeps_default_ratios() {
        assert_eq!(resolve(&[], &["X".into()], 400, false, false, "mixed"), None);
        assert_eq!(width(&StyleEngine::new(), "width:10ex;font:80px X"), "400px");
    }

    #[test]
    fn font_units_ch_skips_face_without_zero_glyph() {
        let faces = [face("NoDigits", Default::default()), face("Z", FaceUnitMetrics { zero_h: Some(0.), ..Default::default() })];
        let families = ["NoDigits".into(), "Z".into()];
        assert_eq!(resolve(&faces, &families, 400, false, false, "mixed").unwrap().ch, Some(0.));
        for (vertical, orientation, want) in [(false, "upright", 0.5), (true, "upright", 1.0)] {
            assert_eq!(resolve(&faces, &families[..1], 400, false, vertical, orientation).unwrap().ch, Some(want));
        }
    }

    #[test]
    fn font_units_system_family_first_uses_defaults() {
        let table: FontUnitTable = vec![face("F", FaceUnitMetrics { x_height: Some(0.25), ..Default::default() })].into();
        assert_eq!(resolve(&table, &["serif".into(), "F".into()], 400, false, false, "mixed"), Some(UnitRatios::default()));
        let mut engine = StyleEngine::new();
        assert!(engine.set_font_unit_table(table.clone()));
        assert!(!engine.set_font_unit_table(table));
        assert_eq!(width(&engine, "width:10ex;font:80px Ahem"), "640px");
    }

    #[test]
    fn font_units_ic_and_vertical_advances() {
        let mut engine = StyleEngine::new();
        for water_h in [0.5, 0.] {
            let metrics = FaceUnitMetrics { zero_h: Some(0.5), zero_v: Some(0.25), water_h: Some(water_h), ..Default::default() };
            engine.set_font_unit_table(vec![face("F", metrics)].into());
            let h = format!("{}px", 80. * water_h);
            assert_eq!(width(&engine, "font:80px F;width:1ic"), h);
            assert_eq!(width(&engine, "font:80px F;width:1ic;writing-mode:vertical-rl;text-orientation:sideways"), h);
            assert_eq!(width(&engine, "font:80px F;width:1ic;writing-mode:vertical-rl"), "80px");
            assert_eq!(width(&engine, "font:80px F;width:1ch;writing-mode:vertical-rl;text-orientation:upright"), "20px");
        }
        // CSS Fonts 3/4: a face whose unicode-range excludes U+0020 SPACE is not the first available font for `ex`/`cap`.
        let mut no_space = face("NoSpace", FaceUnitMetrics { x_height: Some(0.125), cap_height: Some(0.25), ..Default::default() });
        no_space.unicode_ranges = vec![(0x21, 0xff)];
        let ratios = resolve(&[no_space], &["NoSpace".into(), "sans-serif".into()], 400, false, false, "mixed").unwrap();
        assert_eq!((ratios.ex, ratios.cap), (None, None));
    }
}
