use {
    super::{
        font_face::FontFace,
        rasterizer::{RasterizedGlyph, Rasterizer},
    },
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
        let has_color_bitmaps = face.with_ttf_parser_face(|f| {
            f.tables().cbdt.is_some() || f.tables().sbix.is_some()
        });
        Self {
            has_color_bitmaps,
            core: CoreFont::new(id, face, ascender_fudge_in_ems, descender_fudge_in_ems),
            rasterizer,
        }
    }

    pub(super) fn has_color_bitmaps(&self) -> bool {
        self.has_color_bitmaps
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
