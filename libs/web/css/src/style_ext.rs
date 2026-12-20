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
    /// The query container's parent values for style(--property: inherit).
    pub query_parent_custom: Option<Arc<crate::style::CustomProperties>>,
    /// Bitset of `PropId`s whose winning declaration in the cascade had `!important`.
    /// Used so `@keyframes` animations never override author `!important` declarations.
    pub important_props: [u64; 4],
    /// Bits `256..512` of the `!important` set, so the set covers every `PropId`.
    pub important_props_hi: [u64; 4],
    /// Unresolved token streams for color properties containing `currentcolor` inside
    /// `color-mix()` or relative color syntax, so `inherit` re-resolves against the
    /// child's `color`.
    pub deferred_colors: Vec<(PropId, Arc<[Token]>)>,
    /// CSS Color 4 serialized computed color strings for non-legacy color spaces
    /// (`lab()`, `lch()`, `oklab()`, `oklch()`, `color(...)`) where `Color` (u8 sRGB)
    /// alone loses the source space or out-of-gamut precision.
    pub computed_colors: Vec<(PropId, String)>,
    /// Paint-only RGB for :visited gap rules. CSSOM and inheritance see the
    /// ordinary color, which also supplies the alpha when painting.
    pub visited_rule_colors: [Option<makepad_web_types::Color>; 2],
    /// Canonical CSS Display 3 keyword string when `Display` alone cannot distinguish
    /// multi-keyword forms (e.g. `inline list-item`, `inline flow-root`, `ruby`).
    pub display_css: Option<&'static str>,
    /// The case-sensitive inner display name. Display carries its outer type and fallback.
    pub layout_name: Option<Box<str>>,
    /// The document element carries the HTML percentage-height quirk into layout.
    pub quirks_root: bool,
    /// Ruby inlinification continues through inline and boxless descendants.
    pub inlinify_children: bool,
    /// An HTML select displaying a list of options instead of a drop-down.
    pub select_listbox: bool,
    /// Generated CSS Forms boxes, styled against their originating control.
    pub control_parts: Option<Arc<crate::ua::ControlParts>>,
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
    /// Non-default device scale for resnapping an interpolated outline offset.
    pub outline_offset_dpi: Option<f32>,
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
    /// Matched `::backdrop` style of an element in the top layer (CSS Position 4 §4.2),
    /// computed with this element's style as parent.
    pub backdrop: Option<Arc<crate::ComputedStyle>>,
    /// Generated marker boxes expose the inherited list longhands even though
    /// list styling only applies to their originating element.
    pub is_marker: bool,
    /// The decoded `list-style-image` marker picture, chosen like a background
    /// layer's (`image-set()` resolution included). Filled by the embedder.
    pub marker_picture: Option<crate::BgPicture>,
    /// Generated content with alternative text or mixed images. The embedder
    /// reads the single replacement image separately through extra(Content).
    pub content_css: Option<String>,
    /// The used `content-visibility: hidden` stands for an `auto` box that is off screen.
    pub auto_offscreen: bool,
    /// Anchor Positioning values that wait for layout.
    pub anchor: Option<Box<crate::AnchorStyle>>,
}

/// Sparse property storage. Replace a value in place and fill a removed slot
/// with the last entry, keeping lookups allocation-free.
fn set_property<T>(entries: &mut Vec<(PropId, T)>, id: PropId, value: Option<T>) {
    if let Some(pos) = entries.iter().position(|(p, _)| *p == id) {
        match value {
            Some(value) => entries[pos].1 = value,
            None => { entries.swap_remove(pos); }
        }
    } else if let Some(value) = value {
        entries.push((id, value));
    }
}

fn property<T>(entries: &[(PropId, T)], id: PropId) -> Option<&T> {
    entries.iter().find(|(p, _)| *p == id).map(|(_, value)| value)
}

impl StyleExt {
    pub fn set_extra(&mut self, id: PropId, val: Option<String>) {
        // The embedder skips an off-screen `auto` box by using `hidden`; unlike an authored
        // one, its top-layer descendants still show (CSS Contain 2 §4.1).
        if id == PropId::ContentVisibility {
            self.auto_offscreen = val.as_deref() == Some("hidden") && self.extra(id) == Some("auto");
        }
        set_property(&mut self.extra_props, id, val);
    }

    pub fn extra(&self, id: PropId) -> Option<&str> {
        property(&self.extra_props, id).map(String::as_str)
    }
    /// The word and bit of `id` in the `!important` set.
    fn important_word(&mut self, id: PropId) -> (&mut u64, u64) {
        const _: () = assert!(PropId::COUNT <= 512, "widen StyleExt::important_props_hi");
        let idx = id as usize;
        let word = if idx < 256 { &mut self.important_props[idx >> 6] } else { &mut self.important_props_hi[(idx - 256) >> 6] };
        (word, 1u64 << (idx & 63))
    }

    pub fn set_important(&mut self, id: PropId) {
        let (word, bit) = self.important_word(id);
        *word |= bit;
    }

    pub fn clear_important(&mut self, id: PropId) {
        let (word, bit) = self.important_word(id);
        *word &= !bit;
    }

    pub fn is_important(&self, id: PropId) -> bool {
        let idx = id as usize;
        let word = if idx < 256 { self.important_props[idx >> 6] } else { self.important_props_hi[(idx - 256) >> 6] };
        word & (1u64 << (idx & 63)) != 0
    }

    pub fn set_computed_color(&mut self, id: PropId, css: Option<String>) {
        set_property(&mut self.computed_colors, id, css);
    }

    pub fn computed_color(&self, id: PropId) -> Option<&str> {
        property(&self.computed_colors, id).map(String::as_str)
    }

    pub fn set_deferred_color(&mut self, id: PropId, toks: Option<Arc<[Token]>>) {
        set_property(&mut self.deferred_colors, id, toks);
    }

    pub fn deferred_color(&self, id: PropId) -> Option<&Arc<[Token]>> {
        property(&self.deferred_colors, id)
    }
}

/// Per-element inherited CSSOM/color metadata.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InheritedExt {
    /// Space excluded from viewport units by unconditional root scrollbars.
    pub viewport_gutters: (f32, f32),
    /// Axis bases for container units computed in style queries and keyframes.
    pub container_sizes: (Option<f32>, Option<f32>),
    /// Product of zoom factors for converting used geometry back to CSS pixels.
    pub effective_zoom: Option<f64>,
    /// CSS Color 4 serialized computed `color` when non-legacy (e.g. `oklch(...)`).
    pub color_css: Option<String>,
    /// Inherited currentcolor keywords, alongside the colors used by paint.
    pub accent_color_current: bool,
    pub caret_color_current: bool,
    /// Inherited percentages resolve against the decorating element's font.
    pub underline_offset: Option<crate::LengthPercentage>,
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
    /// `(x-height, cap height)` of the first available font in em, kept when
    /// `text-box-edge` names `ex` or `cap`.
    pub edge_ratios: Option<(f32, f32)>,
    /// What `font-size-adjust` multiplies the font size by for the font that is used; the
    /// computed `font-size`, and so `em`, stays.
    pub size_scale: Option<f32>,
    /// Line metric overrides of the first available face.
    pub font_metrics: Option<Arc<crate::FontMetricOverrides>>,
}

impl crate::ComputedStyle {
    /// Source-space serialization when an RGBA byte color would lose information.
    pub(crate) fn color_css(&self, id: PropId) -> Option<&str> {
        if id == PropId::Color {
            self.inherited.ext.as_ref()?.color_css.as_deref()
        } else {
            self.box_style.ext.as_ref()?.computed_color(id)
        }
    }

    /// Whether the computed color is the keyword itself, before CSSOM resolves it.
    pub fn is_current_color(&self, id: PropId) -> bool {
        use PropId as P;
        let b = &self.box_style;
        match id {
            P::AccentColor => self.inherited.ext.as_ref().is_some_and(|e| e.accent_color_current),
            P::CaretColor => self.inherited.ext.as_ref().is_some_and(|e| e.caret_color_current),
            P::BorderTopColor => b.paint.border_color_current & 1 != 0,
            P::BorderRightColor => b.paint.border_color_current & 2 != 0,
            P::BorderBottomColor => b.paint.border_color_current & 4 != 0,
            P::BorderLeftColor => b.paint.border_color_current & 8 != 0,
            P::OutlineColor => b.paint.outline_color_current,
            P::TextDecorationColor => b.paint.text_decoration_color.is_none(),
            P::BackgroundColor | P::FloodColor | P::LightingColor => b.ext.as_ref().and_then(|e| e.deferred_color(id))
                .is_some_and(|v| matches!(&v[..], [Token::Ident(word)] if word.eq_ignore_ascii_case("currentcolor"))),
            _ => crate::props_ext::computed_str(b, &self.inherited, id) == "currentcolor",
        }
    }
}

impl crate::InheritedStyle {
    pub(crate) fn ext_mut(style: &mut Arc<Self>) -> &mut InheritedExt {
        Arc::make_mut(Arc::make_mut(style).ext.get_or_insert_with(Default::default))
    }

    pub(crate) fn set_ui_color_current(style: &mut Arc<Self>, id: PropId, current: bool) {
        let accent = id == PropId::AccentColor;
        if style.ext.as_ref().is_some_and(|e| if accent { e.accent_color_current } else { e.caret_color_current }) != current {
            let ext = Self::ext_mut(style);
            if accent { ext.accent_color_current = current; } else { ext.caret_color_current = current; }
        }
    }

    pub(crate) fn underline_offset(&self) -> Option<&crate::LengthPercentage> {
        self.ext.as_ref()?.underline_offset.as_ref()
    }

    pub(crate) fn set_underline_offset(style: &mut Arc<Self>, offset: Option<crate::LengthPercentage>) {
        if style.underline_offset() != offset.as_ref() {
            Self::ext_mut(style).underline_offset = offset;
        }
    }
}

impl InheritedExt {
    pub fn set_extra(&mut self, id: PropId, val: Option<String>) {
        set_property(&mut self.extra_props, id, val);
    }

    pub fn extra(&self, id: PropId) -> Option<&str> {
        property(&self.extra_props, id).map(String::as_str)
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
    /// A new color replaces both the CSS serialization and any currentcolor expression.
    pub(crate) fn set_color_metadata(&mut self, id: PropId, css: Option<String>, deferred: Option<&[Token]>) {
        if css.is_some() || deferred.is_some() || self.ext.is_some() {
            let ext = self.ext.get_or_insert_with(Default::default);
            ext.set_computed_color(id, css);
            ext.set_deferred_color(id, deferred.map(Arc::from));
        }
    }

    /// Clearing a property must not allocate an extension.
    pub(crate) fn set_extra(&mut self, id: PropId, value: Option<String>) {
        if value.is_some() || self.ext.is_some() {
            self.ext.get_or_insert_with(Default::default).set_extra(id, value);
        }
    }

    /// The `background-position-x` (`is_y` false) or `-y` list as specified per layer.
    pub fn bg_position_axis(&self, is_y: bool) -> Vec<crate::LengthPercentage> {
        self.bg_position_axis_iter(is_y).cloned().collect()
    }

    /// Borrow an axis at its own length, before repetition to match the opposite axis.
    pub fn bg_position_axis_iter(&self, is_y: bool) -> impl ExactSizeIterator<Item = &crate::LengthPercentage> + Clone {
        const ZERO: &crate::LengthPercentage = &crate::LengthPercentage::Percent(0.0);
        let kept = self.ext.as_ref().and_then(|e| if is_y { e.bg_pos_y.as_ref() } else { e.bg_pos_x.as_ref() });
        let pairs = &self.paint.background_positions;
        let len = kept.map_or(pairs.len().max(1), Vec::len);
        (0..len).map(move |i| match kept {
            Some(list) => &list[i],
            None if pairs.is_empty() => ZERO,
            None if is_y => &pairs[i].y,
            None => &pairs[i].x,
        })
    }

    /// Sets one axis list and re-pairs `background_positions`: layer `i` takes
    /// `(xs[i % xs.len()], ys[i % ys.len()])`, so a reader cycling the pairs sees both lists.
    pub fn set_bg_position_axis(&mut self, is_y: bool, vals: Vec<crate::LengthPercentage>) {
        if let Some(ext) = &mut self.ext {
            ext.set_extra(if is_y { PropId::BackgroundPositionY } else { PropId::BackgroundPositionX }, None);
        }
        let other = self.ext.as_mut().and_then(|e| if is_y { e.bg_pos_x.take() } else { e.bg_pos_y.take() })
            .unwrap_or_else(|| self.bg_position_axis(!is_y));
        let (xs, ys) = if is_y { (other, vals) } else { (vals, other) };
        let (a, b) = (xs.len().max(1), ys.len().max(1));
        let gcd = |mut m: usize, mut n: usize| { while n != 0 { (m, n) = (n, m % n); } m };
        // The pairing repeats after the least common multiple of the two lengths.
        let n = a / gcd(a, b) * b;
        let zero = crate::LengthPercentage::Percent(0.0);
        self.paint_mut().background_positions = (0..n)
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
    fn inherited_box_colors_resolve_against_the_child() {
        use crate::ua::tests::El;
        use crate::{parse_inline_style, StyleEngine};
        let engine = StyleEngine::new();
        let parent = parse_inline_style("color: red; background-color: color-mix(in srgb, currentcolor, red);
            border-color: currentcolor; outline-color: auto; text-decoration-color: currentcolor");
        let parent = engine.compute_style(El("div"), None, &parent, Default::default());
        let child = parse_inline_style("color: blue; background-color: inherit; border-color: inherit;
            outline-color: inherit; text-decoration-color: inherit");
        let child = engine.compute_style(El("div"), Some(&parent), &child, Default::default());
        let paint = &child.box_style.paint;
        assert_eq!(paint.background_color, makepad_web_types::Color::rgb(128, 0, 128));
        assert_eq!(paint.border_color, [child.inherited.color; 4]);
        assert!(paint.outline_color_current);
        assert!(paint.text_decoration_color.is_none());
        assert_ne!(child.color_css(PropId::BackgroundColor), parent.color_css(PropId::BackgroundColor));
    }

    #[test]
    fn child_style_clears_inherited_extras_without_editing_the_parent() {
        use crate::ua::tests::El;
        use crate::{parse_inline_style, StyleEngine};
        let engine = StyleEngine::new();
        let parent = parse_inline_style("text-align: justify-all; word-break: manual; font-style: oblique; letter-spacing: 12%");
        let reset = parse_inline_style("text-align: start; word-break: normal; font-style: normal; letter-spacing: normal");
        let parent = engine.compute_style(El("div"), None, &parent, Default::default());
        let child = engine.compute_style(El("div"), Some(&parent), &reset, Default::default());
        let ext = parent.inherited.ext.as_ref().unwrap();
        assert_eq!(ext.text_align_css, Some("justify-all"));
        assert_eq!(ext.word_break_css, Some("manual"));
        assert_eq!(ext.extra(PropId::FontStyle), Some("oblique"));
        assert!(ext.letter_spacing_lp.is_some());
        if let Some(ext) = &child.inherited.ext {
            assert_eq!(ext.text_align_css, None);
            assert_eq!(ext.word_break_css, None);
            assert_eq!(ext.extra(PropId::FontStyle), None);
            assert!(ext.letter_spacing_lp.is_none());
        }
    }

    #[test]
    fn prop_id_unicode_bidi_excluded_from_all_and_important_bitset() {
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
        // Every id sets exactly its own bit.
        let top = all.iter().chain([PropId::Direction, PropId::UnicodeBidi].iter()).map(|id| *id as usize).max().unwrap();
        assert_eq!(top + 1, PropId::COUNT);
        let mut ext = StyleExt::default();
        ext.set_important(PropId::BreakInside);
        let bits = |e: &StyleExt| e.important_props.iter().chain(&e.important_props_hi).map(|w| w.count_ones()).sum::<u32>();
        assert_eq!(bits(&ext), 1, "break-inside sets one bit");
        assert!(ext.is_important(PropId::BreakInside) && !ext.is_important(PropId::BreakAfter) && !ext.is_important(PropId::UnicodeBidi));
        for &id in all.iter().chain([PropId::Direction, PropId::UnicodeBidi].iter()) {
            ext.set_important(id);
        }
        assert!(all.iter().all(|&id| ext.is_important(id)) && ext.is_important(PropId::UnicodeBidi), "every id round-trips");
        assert_eq!(bits(&ext) as usize, PropId::COUNT);
        let last = all[all.len() - 1];
        ext.clear_important(last);
        assert!(!ext.is_important(last) && bits(&ext) as usize == PropId::COUNT - 1);
    }
}
