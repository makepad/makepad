use {
    super::{
        font_face::{FontFace, ParsedFontFace},
        glyph_outline::Builder as GlyphOutlineBuilder,
        glyph_raster_image::GlyphRasterImage,
        rasterizer::{RasterizedGlyph, Rasterizer},
    },
    fxhash::FxHashMap,
    harfrust::UnicodeBuffer,
    makepad_font_core::font::Font as CoreFont,
    std::{
        cell::RefCell,
        hash::{Hash, Hasher},
        ops::Deref,
        rc::Rc,
    },
};

pub use makepad_font_core::font::{FontId, GlyphId};

/// A font as the text stack uses it: the shared font tables and outlines
/// ([`makepad_font_core::font::Font`], reached through `Deref`) and the atlas its glyphs are
/// rasterised into.
#[derive(Debug)]
pub struct Font {
    core: CoreFont,
    has_color_bitmaps: bool,
    /// The emoji clusters asked of this colour face, and whether it draws each ([`Self::draws_emoji`]).
    emoji_clusters: RefCell<FxHashMap<Box<str>, bool>>,
    rasterizer: Rc<RefCell<Rasterizer>>,
}

impl Deref for Font {
    type Target = CoreFont;

    fn deref(&self) -> &CoreFont {
        &self.core
    }
}

impl Font {
    pub(super) fn worker_definition(&self) -> super::async_labels::FontSnapshot {
        let (data, index, variations) = self.core.face().worker_source();
        let units_per_em = self.core.units_per_em();
        let (ascender, descender) = self.core.with_ttf_parser_face(|f| {
            (f.ascender() as f32 / units_per_em, f.descender() as f32 / units_per_em)
        });
        super::async_labels::FontSnapshot {
            id: self.core.id(),
            data,
            index,
            variations,
            ascender_fudge: self.core.ascender_in_ems() - ascender,
            descender_fudge: self.core.descender_in_ems() - descender,
        }
    }

    pub fn new(
        id: FontId,
        rasterizer: Rc<RefCell<Rasterizer>>,
        face: FontFace,
        ascender_fudge_in_ems: f32,
        descender_fudge_in_ems: f32,
    ) -> Self {
        let has_color_bitmaps = face.with_ttf_parser_face(has_color_bitmaps);
        Self {
            has_color_bitmaps,
            emoji_clusters: RefCell::default(),
            core: CoreFont::new(id, face, ascender_fudge_in_ems, descender_fudge_in_ems),
            rasterizer,
        }
    }

    pub(super) fn has_color_bitmaps(&self) -> bool {
        self.has_color_bitmaps
    }

    /// Whether this face draws the emoji cluster `cluster` in colour ([`draws_emoji_in_colour`]):
    /// each cluster is shaped once per face.
    pub(super) fn draws_emoji(&self, cluster: &str) -> bool {
        if !self.has_color_bitmaps {
            return false;
        }
        if let Some(&draws) = self.emoji_clusters.borrow().get(cluster) {
            return draws;
        }
        let draws = draws_emoji_in_colour(self.face().parsed(), cluster);
        self.emoji_clusters.borrow_mut().insert(cluster.into(), draws);
        draws
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub(super) fn web_glyph_style(&self, prefer_emoji: bool) -> super::web_fallback::WebGlyphStyle {
        let (weight, italic) = self.with_ttf_parser_face(|face| (face.weight().to_number(), face.is_italic() || face.is_oblique()));
        let mut style = super::web_fallback::WebGlyphStyle { weight, italic, prefer_emoji };
        for (tag, value) in self.variation_coords() {
            match &tag.to_be_bytes() {
                b"wght" => style.weight = value.round().clamp(100.0, 900.0) as u16,
                b"ital" | b"slnt" => style.italic |= value != 0.0,
                _ => {}
            }
        }
        style
    }

    #[cfg(target_arch = "wasm32")]
    pub fn rasterize_web_fallback(&self, id: super::web_fallback::WebFallbackGlyphId, dpxs_per_em: f32) -> Option<RasterizedGlyph> {
        let mut rasterizer = self.rasterizer.borrow_mut();
        let image = rasterizer.rasterize_web_fallback(id, dpxs_per_em);
        // Empty ink is intentional. When Canvas readback or allocation fails,
        // draw the primary .notdef for now; a later preparation can retry.
        if image.is_none() && !rasterizer.web_fallback_is_empty(id, dpxs_per_em) {
            return rasterizer.rasterize_glyph(self, 0, dpxs_per_em);
        }
        image
    }

    pub fn rasterize_glyph(&self, glyph_id: GlyphId, dpxs_per_em: f32) -> Option<RasterizedGlyph> {
        self.rasterizer
            .borrow_mut()
            .rasterize_glyph(self, glyph_id, dpxs_per_em)
    }
}

impl Eq for Font {}

impl Hash for Font {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.core.id().hash(state);
    }
}

impl PartialEq for Font {
    fn eq(&self, other: &Self) -> bool {
        self.core.id() == other.core.id()
    }
}

/// Whether `face` holds colour bitmap glyphs (emoji): the shaper draws a cluster of emoji
/// presentation with such a face where it has one.
pub(super) fn has_color_bitmaps(face: &ttf_parser::Face<'_>) -> bool {
    face.tables().cbdt.is_some() || face.tables().sbix.is_some()
}

/// Whether glyph `id` of `face` has a colour bitmap we can read (not one in another format).
fn has_color_bitmap(face: &ttf_parser::Face<'_>, id: ttf_parser::GlyphId) -> bool {
    face.glyph_raster_image(id, u16::MAX).and_then(GlyphRasterImage::from_raster_glyph_image).is_some()
}

/// Whether the colour face `face` has something to draw for its glyph `id`: a colour bitmap we can
/// read, or, for a glyph without any bitmap, an outline. The outline beside a bitmap is no drawing:
/// Apple's emoji face gives each such glyph the same empty box.
pub(super) fn colour_face_draws_glyph(face: &ttf_parser::Face<'_>, id: ttf_parser::GlyphId) -> bool {
    has_color_bitmap(face, id)
        || !has_any_bitmap(face, id) && face.outline_glyph(id, &mut GlyphOutlineBuilder::new()).is_some()
}

/// Whether `face` holds a bitmap for glyph `id`, also one in a format the parser does not read
/// (iOS's emoji).
fn has_any_bitmap(face: &ttf_parser::Face<'_>, id: ttf_parser::GlyphId) -> bool {
    face.glyph_raster_image(id, u16::MAX).is_some()
        || face.tables().sbix.and_then(|table| table.best_strike(u16::MAX)).is_some_and(|strike| strike.has_data(id))
}

/// Whether the glyphs the emoji cluster `cluster` was shaped into draw it in colour: none is
/// .notdef and one has a colour bitmap (a flag or keycap may only have one after substitution).
/// A skin-tone modifier or a flag's regional indicators draw whole only substituted into one
/// colour glyph: a face that leaves them apart (`👯` `🏽`, `🇺` `🇸`) draws part of the emoji.
pub(super) fn is_colour_emoji(face: &ttf_parser::Face<'_>, cluster: &str, mut glyph_ids: impl Iterator<Item = u16> + Clone) -> bool {
    if glyph_ids.clone().any(|id| id == 0) {
        return false;
    }
    let is_colour = |&id: &u16| has_color_bitmap(face, ttf_parser::GlyphId(id));
    let regional_indicators = cluster.chars().filter(|ch| matches!(ch, '\u{1F1E6}'..='\u{1F1FF}')).count();
    if regional_indicators > 1 || cluster.chars().any(|ch| matches!(ch, '\u{1F3FB}'..='\u{1F3FF}' | '\u{200D}')) {
        // Counted by colour: a selector left over after a sequence (`🏌🏽‍♂️`) stays a blank glyph.
        return glyph_ids.filter(is_colour).count() == 1;
    }
    glyph_ids.any(|id| is_colour(&id))
}

/// Whether the colour face `face` draws the emoji cluster `cluster` in colour, shaped whole as
/// the shaper draws it: `#⃣` and `#️⃣`, or `🇺🇸` and `🇺🇳`, share a first character, not a glyph.
pub(super) fn draws_emoji_in_colour(face: &ParsedFontFace, cluster: &str) -> bool {
    let mut buffer = UnicodeBuffer::new();
    buffer.push_str(cluster);
    let shaped = face.shape(&[], buffer);
    is_colour_emoji(face.face(), cluster, shaped.glyph_infos().iter().map(|glyph| glyph.glyph_id as u16))
}

#[cfg(test)]
mod tests {
    use super::{Font, FontId};
    use crate::{
        makepad_platform::HostBuf,
        text::{
            font_face::FontFace,
            layouter,
            loader::FontData,
            rasterizer::Rasterizer,
        },
    };
    #[cfg(target_arch = "wasm32")]
    use crate::text::rasterizer::AtlasKind;
    use std::{cell::RefCell, path::PathBuf, rc::Rc};

    fn bundled_emoji_font_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/NotoColorEmoji.ttf")
    }

    fn bundled_font_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../widgets/resources")
            .join(name)
    }

    fn load_font_data(path: PathBuf) -> FontData {
        HostBuf::from_file_mmap_or_read(path).expect("font bytes should load")
    }

    fn make_font(path: PathBuf) -> Font {
        Font::new(
            FontId::from(0xE0E1_u64),
            Rc::new(RefCell::new(Rasterizer::new(
                layouter::Settings::default().loader.rasterizer,
            ))),
            FontFace::from_data_and_index(load_font_data(path), 0).expect("font face should load"),
            0.0,
            0.0,
        )
    }

    /// The theme's text faces have to hand out a cap height, or every boxed
    /// label falls back to line-box centering and sits high again.
    #[test]
    fn text_faces_report_a_cap_height() {
        for name in [
            "IBMPlexSans-Text.ttf",
            "IBMPlexSans-SemiBold.ttf",
            "LiberationMono-Regular.ttf",
            "NotoSans-Regular.ttf",
        ] {
            let cap = make_font(bundled_font_path(name)).cap_height_in_ems();
            assert!(
                (0.5..0.85).contains(&cap),
                "{name}: cap height {cap} ems is not a plausible capital"
            );
        }
    }

    /// The fudge the themes apply to the ascender is a line-box tweak; the ink
    /// metric must not move with it, or the centering it feeds would chase its
    /// own tail.
    #[test]
    fn cap_height_ignores_the_ascender_fudge() {
        let path = bundled_font_path("IBMPlexSans-Text.ttf");
        let plain = make_font(path.clone());
        let fudged = Font::new(
            FontId::from(0xE0E2_u64),
            Rc::new(RefCell::new(Rasterizer::new(
                layouter::Settings::default().loader.rasterizer,
            ))),
            FontFace::from_data_and_index(load_font_data(path), 0).expect("font face should load"),
            -0.1,
            0.0,
        );
        assert_eq!(plain.cap_height_in_ems(), fudged.cap_height_in_ems());
        assert!((plain.ascender_in_ems() - fudged.ascender_in_ems() - 0.1).abs() < 1e-6);
    }

    #[test]
    fn noto_color_emoji_prefers_raster_images() {
        let font = make_font(bundled_emoji_font_path());
        let glyph_id = font
            .with_ttf_parser_face(|face| face.glyph_index('😀').map(|glyph| glyph.0))
            .expect("emoji glyph should exist");
        let dpxs_per_em = 128.0;

        assert!(
            font.has_glyph_raster_image(glyph_id, dpxs_per_em),
            "emoji glyph should expose a raster image"
        );

        // The rasteriser draws the bitmap into the atlas it owns; under the HAL the host's font
        // service does (its tests render this same glyph).
        #[cfg(target_arch = "wasm32")]
        {
            let rasterized = font
                .rasterize_glyph(glyph_id, dpxs_per_em)
                .expect("emoji glyph should rasterize");
            assert_eq!(rasterized.atlas_kind, AtlasKind::Color);
        }
    }

    /// Noto Color Emoji has `👯` and `🏽` but no glyph for the two together: drawn apart, they are
    /// part of the emoji, and a face that draws it whole is looked for. The same applies to an
    /// unsubstituted regional-indicator pair (`🇺`, `🇸`), whereas substituted flags, modifiers, and
    /// keycaps draw whole in colour.
    #[test]
    fn an_emoji_drawn_in_parts_is_not_drawn_in_colour() {
        let font = make_font(bundled_emoji_font_path());
        for parts in ["\u{1F46F}\u{1F3FD}", "\u{1F9D1}\u{200D}\u{1FA70}"] {
            assert!(!font.draws_emoji(parts), "{parts}");
        }
        font.with_ttf_parser_face(|face| {
            let (u, s) = (face.glyph_index('\u{1F1FA}').unwrap().0, face.glyph_index('\u{1F1F8}').unwrap().0);
            assert!(!super::is_colour_emoji(face, "\u{1F1FA}\u{1F1F8}", [u, s].into_iter()));
        });
        for whole in [
            "\u{1F600}", "\u{1F3FD}", "\u{1F44D}\u{1F3FD}", "\u{261D}\u{1F3FD}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", "\u{1F3CC}\u{1F3FD}\u{200D}\u{2642}\u{FE0F}",
            "\u{1F1FA}\u{1F1F8}", "\u{1F1FA}\u{1F1F3}", "#\u{20E3}",
        ] {
            assert!(font.draws_emoji(whole), "{whole}");
        }
    }

    #[test]
    fn jetbrains_ui_symbol_fallback_has_permissive_license_and_required_cmap() {
        let chars = ['⌘', '⇧', '⌥', '⌃', '⏎', '←', '→', '↑', '↓', '•', '…'];
        let font = make_font(bundled_font_path("jetbrains_mono_variable.ttf"));
        font.with_ttf_parser_face(|face| {
            let license = face
                .names()
                .into_iter()
                .find(|record| record.name_id == 13)
                .and_then(|record| record.to_string())
                .expect("UI fallback must carry its license in the font name table");
            assert!(license.contains("SIL Open Font License, Version 1.1"));
            for ch in chars {
                assert!(face.glyph_index(ch).is_some(), "UI fallback is missing {ch:?}");
            }
        });
    }
}
