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
    /// Additional non-inherited properties stored cleanly outside `BoxStyle`.
    pub extra_props: Vec<(PropId, String)>,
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
        }
    }

    pub fn is_important(&self, id: PropId) -> bool {
        let idx = id as usize;
        idx < 256 && (self.important_props[idx >> 6] & (1u64 << (idx & 63))) != 0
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
