#![forbid(unsafe_code)]
//! Extensible style metadata held behind `Option<Box<StyleExt>>` on `BoxStyle`
//! and `Option<Arc<InheritedExt>>` on `InheritedStyle` so adding CSS Cascade /
//! Color / Values / Display metadata never bloats the hot structs or breaks
//! downstream crate struct literals.

use crate::prop_id::PropId;
use crate::tokenizer::Token;
use std::sync::Arc;

/// Per-element non-inherited cascade/CSSOM metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleExt {
    /// Bitset of `PropId`s whose winning declaration in the cascade had `!important`.
    /// Used so `@keyframes` animations never override author `!important` declarations.
    pub important_props: [u64; 4],
    /// Bits `256..320` of the `!important` set, so the set covers every `PropId`.
    pub important_props_hi: u64,
    /// Unresolved token streams for color properties containing `currentcolor` inside
    /// `color-mix()` or relative color syntax, so `inherit` re-resolves against the
    /// child's `color`.
    pub deferred_colors: Vec<(PropId, Arc<[Token]>)>,
    /// CSS Color 4 serialized computed color strings for non-legacy color spaces
    /// (`lab()`, `lch()`, `oklab()`, `oklch()`, `color(...)`) where `Color` (u8 sRGB)
    /// alone loses the source space or out-of-gamut precision.
    pub computed_colors: Vec<(PropId, String)>,
    /// Canonical CSS Display 3 keyword string when `Display` alone cannot distinguish
    /// multi-keyword forms (e.g. `inline list-item`, `inline flow-root`, `ruby`).
    pub display_css: Option<&'static str>,
    /// Logical `float` (`inline-start` / `inline-end`) preserved for `getComputedStyle`.
    pub float_logical: Option<&'static str>,
    /// Logical `clear` (`inline-start` / `inline-end`) preserved for `getComputedStyle`.
    pub clear_logical: Option<&'static str>,
    /// 3D `z` offset of `transform-origin` in px (CSS Transforms 2).
    pub transform_origin_z: f32,
    /// `<string>` value for `text-overflow` (CSS Overflow 4).
    pub text_overflow_str: Option<String>,
    /// Exact `(rows, cols)` of `grid-template-areas` so trailing `.` cells serialize properly.
    pub grid_areas_dims: Option<(usize, usize)>,
    /// Computed `background-clip` list when extended keywords (`border-area`, `text`) are present.
    pub bg_clips_css: Option<Vec<&'static str>>,
    /// Blend data in background layer order. Allocated only for a cross-fade layer.
    pub bg_cross_fades: Option<Vec<Option<crate::CrossFade>>>,
    /// Computed `mask-composite` list when `subtract` / `exclude` are present.
    pub mask_composites_css: Option<Vec<&'static str>>,
    /// Computed `object-fit` string for CSS Images 4 combinations (`contain scale-down`, `cover scale-down`).
    pub object_fit_css: Option<&'static str>,
    /// Computed `filter` / `backdrop-filter` string when `url(...)` references are present.
    pub filter_css: Option<String>,
    pub backdrop_filter_css: Option<String>,
    /// Computed `perspective-origin` position (CSS Transforms 2).
    pub perspective_origin: Option<crate::bg_parse::BackgroundPosition>,
    /// Element's 1-based `(sibling_index, sibling_count)` preserved for `@keyframes` `sibling-*()`.
    pub sibling_info: Option<(u32, u32)>,
    /// Vertical corner radii when any corner's vertical radius differs from `BoxStyle::border_radius`.
    pub border_radius_v: Option<[crate::LengthPercentage; 4]>,
    /// Line names declared inside `repeat(...)` entries of `grid-template-columns` / `grid-template-rows`,
    /// keyed by the `TrackEntry::Repeat` index with `tracks.len() + 1` line-name slots per repeat.
    pub grid_col_repeat_names: Option<Vec<(usize, Vec<Vec<String>>)>>,
    pub grid_row_repeat_names: Option<Vec<(usize, Vec<Vec<String>>)>>,
    /// Authored `subgrid` line-name lists of `[columns, rows]`, beside their
    /// layout text in `extra_props`.
    pub subgrid_lines: [Option<Arc<crate::grid_shorthand::SubgridLineList>>; 2],
    /// `[columns, rows]` declared `subgrid` axes that do not share the parent
    /// grid's tracks, decided at style finalization.
    pub subgrid_standalone: [bool; 2],
    /// On a `display: contents` box, the grid formatting context its children join.
    pub contents_grid: Option<crate::grid_shorthand::GridContext>,
    /// Additional non-inherited properties stored cleanly outside `BoxStyle`.
    pub extra_props: Vec<(PropId, String)>,
    /// `background-position-x` / `-y` lists, kept only while their lengths differ: then
    /// `BoxStyle::background_positions` holds their pairing over the least common multiple.
    pub bg_pos_x: Option<Vec<crate::LengthPercentage>>,
    pub bg_pos_y: Option<Vec<crate::LengthPercentage>>,
    /// Matched `::first-line` style, computed with this element's style as parent.
    /// Set only when a sheet in scope has a `::first-line` rule.
    pub first_line: Option<Arc<crate::ComputedStyle>>,
    /// The decoded `list-style-image` marker picture, chosen like a background
    /// layer's (`image-set()` resolution included). Filled by the embedder.
    pub marker_picture: Option<crate::BgPicture>,
}

impl StyleExt {
    pub fn set_extra(&mut self, id: PropId, val: Option<String>) {
        if let Some(pos) = self.extra_props.iter().position(|(p, _)| *p == id) {
            match val {
                Some(s) => self.extra_props[pos].1 = s,
                None => { self.extra_props.swap_remove(pos); }
            }
        } else if let Some(s) = val {
            self.extra_props.push((id, s));
        }
    }

    pub fn extra(&self, id: PropId) -> Option<&str> {
        self.extra_props.iter().find(|(p, _)| *p == id).map(|(_, s)| s.as_str())
    }
    pub fn set_important(&mut self, id: PropId) {
        let idx = id as usize;
        if idx < 256 {
            self.important_props[idx >> 6] |= 1u64 << (idx & 63);
        } else if idx < 320 {
            self.important_props_hi |= 1u64 << (idx - 256);
        }
    }

    pub fn is_important(&self, id: PropId) -> bool {
        let idx = id as usize;
        if idx < 256 {
            (self.important_props[idx >> 6] & (1u64 << (idx & 63))) != 0
        } else {
            idx < 320 && (self.important_props_hi & (1u64 << (idx - 256))) != 0
        }
    }

    pub fn set_computed_color(&mut self, id: PropId, css: Option<String>) {
        if let Some(pos) = self.computed_colors.iter().position(|(p, _)| *p == id) {
            match css {
                Some(s) => self.computed_colors[pos].1 = s,
                None => { self.computed_colors.swap_remove(pos); }
            }
        } else if let Some(s) = css {
            self.computed_colors.push((id, s));
        }
    }

    pub fn computed_color(&self, id: PropId) -> Option<&str> {
        self.computed_colors.iter().find(|(p, _)| *p == id).map(|(_, s)| s.as_str())
    }

    pub fn set_deferred_color(&mut self, id: PropId, toks: Option<Arc<[Token]>>) {
        if let Some(pos) = self.deferred_colors.iter().position(|(p, _)| *p == id) {
            match toks {
                Some(t) => self.deferred_colors[pos].1 = t,
                None => { self.deferred_colors.swap_remove(pos); }
            }
        } else if let Some(t) = toks {
            self.deferred_colors.push((id, t));
        }
    }

    pub fn deferred_color(&self, id: PropId) -> Option<&Arc<[Token]>> {
        self.deferred_colors.iter().find(|(p, _)| *p == id).map(|(_, t)| t)
    }
}

/// Per-element inherited CSSOM/color metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InheritedExt {
    /// CSS Color 4 serialized computed `color` when non-legacy (e.g. `oklch(...)`).
    pub color_css: Option<String>,
    /// Percentage/calc `<length-percentage>` for `letter-spacing` when not a plain pixel length.
    pub letter_spacing_lp: Option<crate::LengthPercentage>,
    /// Percentage/calc `<length-percentage>` for `word-spacing` when not a plain pixel length.
    pub word_spacing_lp: Option<crate::LengthPercentage>,
    /// Extended `text-align` keyword (`justify-all`).
    pub text_align_css: Option<&'static str>,
    /// Extended `text-transform` computed string (`full-width`, `full-size-kana`, etc.).
    pub text_transform_css: Option<String>,
    /// Extended `word-break` keyword (`auto-phrase`, `manual`).
    pub word_break_css: Option<&'static str>,
    /// `text-indent` flags: bit 0 = `hanging`, bit 1 = `each-line`.
    pub text_indent_flags: u8,
    /// Custom property names whose values are `attr()`-tainted (for CSS Values 5 `inherit()`).
    pub custom_taint: Vec<String>,
    /// Custom property names whose values are animation-tainted (from `@keyframes`, CSS Variables 1).
    pub anim_taint: Vec<String>,
    /// Additional inherited properties stored cleanly outside `InheritedStyle`.
    pub extra_props: Vec<(PropId, String)>,
    /// The content language (HTML §3.2.6.2): the nearest `xml:lang` / `lang`
    /// attribute, else the document's language (`Content-Language`).
    pub lang: Option<Arc<str>>,
}

impl InheritedExt {
    pub fn set_extra(&mut self, id: PropId, val: Option<String>) {
        if let Some(pos) = self.extra_props.iter().position(|(p, _)| *p == id) {
            match val {
                Some(s) => self.extra_props[pos].1 = s,
                None => { self.extra_props.swap_remove(pos); }
            }
        } else if let Some(s) = val {
            self.extra_props.push((id, s));
        }
    }

    pub fn extra(&self, id: PropId) -> Option<&str> {
        self.extra_props.iter().find(|(p, _)| *p == id).map(|(_, s)| s.as_str())
    }
}

impl crate::InheritedStyle {
    /// The content language (`lang` / `xml:lang`, inherited, else the
    /// document's), `None` when unknown. `Some("")` is an explicitly unknown one.
    pub fn lang(&self) -> Option<&str> {
        self.ext.as_ref().and_then(|e| e.lang.as_deref())
    }
}

impl crate::BoxStyle {
    /// The `background-position-x` (`is_y` false) or `-y` list as specified per layer.
    pub fn bg_position_axis(&self, is_y: bool) -> Vec<crate::LengthPercentage> {
        let kept = self.ext.as_ref().and_then(|e| if is_y { e.bg_pos_y.as_ref() } else { e.bg_pos_x.as_ref() });
        match kept {
            Some(list) => list.clone(),
            None if self.background_positions.is_empty() => vec![crate::LengthPercentage::Percent(0.0)],
            None => self.background_positions.iter().map(|p| if is_y { p.y.clone() } else { p.x.clone() }).collect(),
        }
    }

    /// Sets one axis list and re-pairs `background_positions`: layer `i` takes
    /// `(xs[i % xs.len()], ys[i % ys.len()])`, so a reader cycling the pairs sees both lists.
    pub fn set_bg_position_axis(&mut self, is_y: bool, vals: Vec<crate::LengthPercentage>) {
        if let Some(ext) = &mut self.ext {
            ext.set_extra(if is_y { PropId::BackgroundPositionY } else { PropId::BackgroundPositionX }, None);
        }
        let other = self.bg_position_axis(!is_y);
        let (xs, ys) = if is_y { (other, vals) } else { (vals, other) };
        let (a, b) = (xs.len().max(1), ys.len().max(1));
        let gcd = |mut m: usize, mut n: usize| { while n != 0 { (m, n) = (n, m % n); } m };
        // The pairing repeats after the least common multiple of the two lengths.
        let n = a / gcd(a, b) * b;
        let zero = crate::LengthPercentage::Percent(0.0);
        self.background_positions = (0..n)
            .map(|i| crate::BackgroundPosition {
                x: xs.get(i % a).cloned().unwrap_or_else(|| zero.clone()),
                y: ys.get(i % b).cloned().unwrap_or_else(|| zero.clone()),
            })
            .collect();
        let same = xs.len() == ys.len();
        if !same || self.ext.as_ref().is_some_and(|e| e.bg_pos_x.is_some() || e.bg_pos_y.is_some()) {
            let ext = self.ext.get_or_insert_with(Default::default);
            (ext.bg_pos_x, ext.bg_pos_y) = if same { (None, None) } else { (Some(xs), Some(ys)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prop_id::shorthand_longhands;

    #[test]
    fn prop_id_unicode_bidi_excluded_from_all_and_important_bitset_320() {
        let all = shorthand_longhands("all").unwrap();
        // CSS Cascade 4 §3.2: `all` resets every longhand but `direction` and `unicode-bidi`.
        assert!(!all.contains(&PropId::Direction) && !all.contains(&PropId::UnicodeBidi), "all skips the bidi pair");
        for id in [PropId::ListStyleImage, PropId::Widows, PropId::ColumnCount, PropId::ColumnRuleColor, PropId::BreakInside] {
            assert!(all.contains(&id), "all resets {}", id.name());
        }
        let names = crate::computed_longhand_names();
        assert!(names.contains(&"direction") && names.contains(&"unicode-bidi"), "getComputedStyle still lists both");
        assert!(PropId::ListStyleImage.is_inherited() && PropId::Orphans.is_inherited(), "new inherited ids sit above direction");
        assert!(!PropId::UnicodeBidi.is_inherited() && !PropId::BreakInside.is_inherited());
        // Every id fits the 320-bit set, and each sets exactly its own bit.
        let top = all.iter().chain([PropId::Direction, PropId::UnicodeBidi].iter()).map(|id| *id as usize).max().unwrap();
        assert!(top < 320, "every id fits the important set: {top}");
        let mut ext = StyleExt::default();
        ext.set_important(PropId::BreakInside);
        let bits = |e: &StyleExt| e.important_props.iter().map(|w| w.count_ones()).sum::<u32>() + e.important_props_hi.count_ones();
        assert_eq!(bits(&ext), 1, "break-inside sets one bit");
        assert!(ext.is_important(PropId::BreakInside) && !ext.is_important(PropId::BreakAfter) && !ext.is_important(PropId::UnicodeBidi));
        for &id in all.iter().chain([PropId::Direction, PropId::UnicodeBidi].iter()) {
            ext.set_important(id);
        }
        assert!(all.iter().all(|&id| ext.is_important(id)) && ext.is_important(PropId::UnicodeBidi), "every id round-trips");
    }
}
