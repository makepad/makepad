use {
    super::{
        font::{Font, FontId},
        font_face::FontFace,
        font_family::{FontDiagnostics, FontFamily, FontFamilyId},
        rasterizer,
        rasterizer::Rasterizer,
        shaper,
        shaper::Shaper,
    },
    crate::makepad_platform::HostBuf,
    fxhash::FxHashMap,
    std::{cell::RefCell, rc::Rc},
};

#[cfg(any(target_arch = "wasm32", test))]
use super::web_fallback::WebFallbackTable;

pub type FontData = HostBuf;

#[derive(Clone, Debug)]
pub struct Loader {
    #[cfg(any(target_arch = "wasm32", test))]
    web_fallback: Rc<RefCell<WebFallbackTable>>,
    shaper: Rc<RefCell<Shaper>>,
    rasterizer: Rc<RefCell<rasterizer::Rasterizer>>,
    pub(crate) font_family_definitions: FxHashMap<FontFamilyId, FontFamilyDefinition>,
    // How many of those still wait for some of their fonts.
    loading_font_family_count: usize,
    font_definitions: FxHashMap<FontId, FontDefinition>,
    font_family_cache: FxHashMap<FontFamilyId, Rc<FontFamily>>,
    font_cache: FxHashMap<FontId, Rc<Font>>,
    /// The OS faces found for characters no family member covers (see
    /// [`Loader::add_system_fallback`]), in the order they were found, with
    /// whether each is a heavy face. Every family ends with them.
    system_fallbacks: Vec<(FontId, bool)>,
}

impl Loader {
    pub fn new(settings: Settings) -> Self {
        #[cfg(any(target_arch = "wasm32", test))]
        { Self::new_with_web_fallback(settings, Rc::new(RefCell::new(WebFallbackTable::new_platform()))) }
        #[cfg(not(any(target_arch = "wasm32", test)))]
        { Self::from_parts(Shaper::new(settings.shaper), Rasterizer::new(settings.rasterizer)) }
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub fn new_with_web_fallback(settings: Settings, web_fallback: Rc<RefCell<WebFallbackTable>>) -> Self {
        let shaper = Shaper::new_with_web_fallback(settings.shaper, web_fallback.clone());
        #[cfg(target_arch = "wasm32")]
        let rasterizer = Rasterizer::new_with_web_fallback(settings.rasterizer, web_fallback.clone());
        #[cfg(not(target_arch = "wasm32"))]
        let rasterizer = Rasterizer::new(settings.rasterizer);
        Self::from_parts(shaper, rasterizer, web_fallback)
    }

    #[cfg(any(target_arch = "wasm32", test))]
    pub fn web_fallback(&self) -> &Rc<RefCell<WebFallbackTable>> { &self.web_fallback }

    fn from_parts(shaper: Shaper, rasterizer: Rasterizer,
        #[cfg(any(target_arch = "wasm32", test))] web_fallback: Rc<RefCell<WebFallbackTable>>,
    ) -> Self {
        Self {
            shaper: Rc::new(RefCell::new(shaper)),
            rasterizer: Rc::new(RefCell::new(rasterizer)),
            #[cfg(any(target_arch = "wasm32", test))]
            web_fallback,
            font_family_definitions: FxHashMap::default(),
            loading_font_family_count: 0,
            font_definitions: FxHashMap::default(),
            font_family_cache: FxHashMap::default(),
            font_cache: FxHashMap::default(),
            system_fallbacks: Vec::new(),
        }
    }

    pub fn rasterizer(&self) -> &Rc<RefCell<Rasterizer>> {
        &self.rasterizer
    }

    pub fn is_font_family_known(&self, id: FontFamilyId) -> bool {
        self.font_family_definitions.contains_key(&id) || self.font_family_cache.contains_key(&id)
    }

    pub fn is_font_known(&self, id: FontId) -> bool {
        if self.font_definitions.contains_key(&id) {
            return true;
        }
        if self.font_cache.contains_key(&id) {
            return true;
        }
        false
    }

    pub fn define_font_family(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        debug_assert!(
            !self.is_font_family_known(id),
            "can't redefine a font family that is already known"
        );
        self.insert_font_family_definition(id, definition);
    }

    /// Whether the family's faces changed (a lazy face arrived, a member
    /// became available).
    pub fn set_font_family_definition(
        &mut self,
        id: FontFamilyId,
        definition: FontFamilyDefinition,
    ) -> bool {
        // Skip cache eviction if the definition is unchanged.
        if let Some(existing) = self.font_family_definitions.get(&id) {
            if *existing == definition {
                return false;
            }
        }
        // A family transitioning out of loading (e.g. its only named face proved missing) must
        // record expected_member_count and evict its cached empty family so fallbacks attach.
        let was_loading = self.font_family_definitions.get(&id).is_some_and(FontFamilyDefinition::is_loading);
        if !was_loading {
            if let Some(cached) = self.font_family_cache.get(&id) {
                let cached_ids: Vec<FontId> = cached.fonts().iter().map(|f| f.id()).collect();
                if cached_ids == definition.font_ids
                    && definition.expected_member_count == definition.font_ids.len()
                    && cached.bundled_fonts().len() == definition.after_system_fallbacks.min(definition.font_ids.len())
                    && cached.diagnostics() == &definition.diagnostics
                {
                    return false;
                }
            }
        }
        self.font_family_cache.remove(&id);
        self.insert_font_family_definition(id, definition);
        true
    }

    fn insert_font_family_definition(&mut self, id: FontFamilyId, definition: FontFamilyDefinition) {
        self.loading_font_family_count += usize::from(definition.is_loading());
        if let Some(old) = self.font_family_definitions.insert(id, definition) {
            self.loading_font_family_count -= usize::from(old.is_loading());
        }
    }

    /// Returns whether a family still waits for some of its fonts.
    pub fn is_font_family_loading(&self, id: FontFamilyId) -> bool {
        self.loading_font_family_count > 0
            && self.font_family_definitions.get(&id).is_some_and(FontFamilyDefinition::is_loading)
    }

    pub fn define_font(&mut self, id: FontId, definition: FontDefinition) {
        debug_assert!(
            !self.is_font_known(id),
            "can't redefine a font that is already known"
        );
        self.font_definitions.insert(id, definition);
    }

    pub fn undefine_font(&mut self, id: FontId) -> bool {
        let definition = self.font_definitions.remove(&id);
        let cached = self.font_cache.remove(&id);
        if definition.is_none() && cached.is_none() {
            return false;
        }
        self.font_family_definitions.retain(|family, def| {
            if def.font_ids.contains(&id) {
                self.loading_font_family_count -= usize::from(def.is_loading());
                self.font_family_cache.remove(family);
                return false;
            }
            true
        });
        self.system_fallbacks.retain(|(font, _)| *font != id);
        self.font_family_cache.retain(|_, family| !family.fonts().iter().any(|font| font.id() == id));
        self.shaper.borrow_mut().evict_font(id);
        true
    }

    /// Appends an OS face (already defined with [`Self::define_font`]) to
    /// every family's chain: the loaded families are dropped and load again
    /// with it after their own faces, ahead of the lazy bundled faces a
    /// `System` font set keeps last ([`FontFamilyDefinition::after_system_fallbacks`]).
    /// A family whose first face is heavy (`bold`) tries the heavy OS faces
    /// before the regular ones, and the other way round; one with no face yet
    /// that waits for none takes them as its first.
    pub fn add_system_fallback(&mut self, id: FontId, bold: bool) {
        if self.system_fallbacks.iter().any(|(known, _)| *known == id) {
            return;
        }
        self.system_fallbacks.push((id, bold));
        self.font_family_cache.clear();
    }

    pub fn system_fallbacks(&self) -> &[(FontId, bool)] {
        &self.system_fallbacks
    }

    pub fn get_or_load_font_family(&mut self, id: FontFamilyId) -> &Rc<FontFamily> {
        if !self.font_family_cache.contains_key(&id) {
            let font_family = self.load_font_family(id);
            self.font_family_cache.insert(id, Rc::new(font_family));
        }
        self.font_family_cache.get(&id).unwrap()
    }

    pub fn get_or_load_font_family_rc(&mut self, id: FontFamilyId) -> Rc<FontFamily> {
        self.get_or_load_font_family(id).clone()
    }

    fn load_font_family(&mut self, id: FontFamilyId) -> FontFamily {
        let definition = self
            .font_family_definitions
            .get(&id)
            .cloned()
            .unwrap_or_else(|| panic!("font family {:?} is not defined", id));
        // Until its first face arrives a family draws nothing, not the OS faces' stand-ins.
        let waits_for_a_face = definition.font_ids.is_empty() && definition.is_loading();
        let mut fonts: Vec<Rc<Font>> = definition
            .font_ids
            .into_iter()
            .map(|font_id| self.get_or_load_font(font_id).clone())
            .collect();
        let bundled = definition.after_system_fallbacks.min(fonts.len());
        // Its own first face, not a bundled one it holds alone.
        let bold = fonts[..fonts.len() - bundled].first().is_some_and(|font| font_is_bold(font));
        if !self.system_fallbacks.is_empty() && !waits_for_a_face {
            let system: Vec<FontId> = self
                .system_fallbacks
                .iter()
                .filter(|(_, heavy)| *heavy == bold)
                .chain(self.system_fallbacks.iter().filter(|(_, heavy)| *heavy != bold))
                .map(|(font_id, _)| *font_id)
                .filter(|font_id| !fonts.iter().any(|font| font.id() == *font_id))
                .collect();
            let at = fonts.len() - bundled;
            let system: Vec<Rc<Font>> = system.into_iter().map(|font_id| self.get_or_load_font(font_id).clone()).collect();
            fonts.splice(at..at, system);
        }
        FontFamily::new(id, self.shaper.clone(), fonts.into(), definition.diagnostics, bundled, bold)
    }

    pub fn get_or_load_font(&mut self, id: FontId) -> &Rc<Font> {
        if !self.font_cache.contains_key(&id) {
            let font = self.load_font(id);
            self.font_cache.insert(id, Rc::new(font));
        }
        self.font_cache.get(&id).unwrap()
    }

    fn load_font(&mut self, id: FontId) -> Font {
        let definition = self
            .font_definitions
            .remove(&id)
            .expect("font is not defined");
        let face = FontFace::from_data_and_index(definition.data.clone(), definition.index)
            .expect("failed to load font from definition");
        self.font_with_face(id, face, definition)
    }

    /// Loads font `id`, defined and not loaded yet, from `face`: its definition's data and
    /// index, parsed elsewhere (by the worker that found an OS fallback face), not parsed again.
    pub fn load_parsed_font(&mut self, id: FontId, face: FontFace) {
        if let Some(definition) = self.font_definitions.remove(&id) {
            let font = self.font_with_face(id, face, definition);
            self.font_cache.insert(id, Rc::new(font));
        }
    }

    fn font_with_face(&self, id: FontId, mut face: FontFace, definition: FontDefinition) -> Font {
        let mut variations = definition.variations;
        if let Some(weight) = definition.weight {
            const FONT_WEIGHT_AXIS_TAG: u32 = u32::from_be_bytes(*b"wght");
            if let Some(existing) = variations
                .iter_mut()
                .find(|(tag, _)| *tag == FONT_WEIGHT_AXIS_TAG)
            {
                existing.1 = weight;
            } else {
                variations.push((FONT_WEIGHT_AXIS_TAG, weight));
            }
        }
        if !variations.is_empty() {
            face.set_variations(&variations);
        }
        Font::new(
            id,
            self.rasterizer.clone(),
            face,
            definition.ascender_fudge_in_ems,
            definition.descender_fudge_in_ems,
        )
    }
}

/// Whether a face draws heavy: its `wght` axis value where it has one,
/// else its OS/2 weight class, at semibold (600) or above.
pub fn font_is_bold(font: &Font) -> bool {
    const WGHT: u32 = u32::from_be_bytes(*b"wght");
    let weight = font
        .variation_coords()
        .iter()
        .find(|(tag, _)| *tag == WGHT)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| font.with_ttf_parser_face(|face| face.weight().to_number() as f32));
    weight >= 600.0
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub shaper: shaper::Settings,
    pub rasterizer: rasterizer::Settings,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FontFamilyDefinition {
    pub font_ids: Vec<FontId>,
    pub expected_member_count: usize,
    pub diagnostics: FontDiagnostics,
    /// How many of the last `font_ids` follow the OS fallback faces: the lazy bundled CJK
    /// and emoji faces under a `System` font set. The OS faces end the family otherwise (0).
    pub after_system_fallbacks: usize,
}

impl FontFamilyDefinition {
    fn is_loading(&self) -> bool {
        self.font_ids.len() < self.expected_member_count
    }
}

#[derive(Clone, Debug)]
pub struct FontDefinition {
    pub data: FontData,
    pub index: u32,
    pub ascender_fudge_in_ems: f32,
    pub descender_fudge_in_ems: f32,
    /// Convenience mapping for the OpenType `wght` axis. `None` keeps the font default.
    pub weight: Option<f32>,
    /// Font variation axis settings as (tag_u32, value) pairs.
    pub variations: Vec<(u32, f32)>,
}

#[cfg(test)]
mod tests {
    use super::{FontDefinition, FontFamilyDefinition, Loader};
    use crate::{
        makepad_platform::{Cx, HostBuf},
        text::{font::FontId, font_family::FontDiagnostics, layouter},
    };
    use std::path::PathBuf;

    fn bundled_font_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/IBMPlexSans-Text.ttf")
    }

    #[test]
    fn font_instances_are_shared_and_released_after_shaping() {
        let mut loader = Loader::new(layouter::Settings::default().loader);
        let font_id: FontId = 0xCAFE_BABE_u64.into();
        let font_data = HostBuf::from_file_mmap_or_read(bundled_font_path())
            .expect("font bytes should load");

        loader.define_font(
            font_id,
            FontDefinition {
                data: font_data,
                index: 0,
                ascender_fudge_in_ems: -0.1,
                descender_fudge_in_ems: 0.0,
                weight: None,
                variations: Vec::new(),
            },
        );

        let first = loader.get_or_load_font(font_id).clone();
        let second = loader.get_or_load_font(font_id).clone();
        assert!(std::rc::Rc::ptr_eq(&first, &second));
        let weak = std::rc::Rc::downgrade(&first);
        let family_id = 1u64.into();
        loader.define_font_family(family_id, FontFamilyDefinition {
            font_ids: vec![font_id], expected_member_count: 1, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        let shaped = loader.get_or_load_font_family_rc(family_id).get_or_shape("a".into());
        assert_eq!(shaped.glyphs[0].font.id(), font_id);
        drop((first, second, shaped));
        assert!(loader.undefine_font(font_id));
        assert!(weak.upgrade().is_none(), "shape cache retained the undefined font");
    }

    #[test]
    fn glyph_miss_does_not_start_or_discover_a_font_load() {
        let cx = Cx::new(Box::new(|_, _| {}));
        let mut loader = Loader::new(layouter::Settings::default().loader);
        let font_id: FontId = 0xCAFE_C001_u64.into();
        let family_id = 0xCAFE_C002_u64.into();
        let font_data = HostBuf::from_file_mmap_or_read(bundled_font_path())
            .expect("font bytes should load");
        loader.define_font(
            font_id,
            FontDefinition {
                data: font_data,
                index: 0,
                ascender_fudge_in_ems: -0.1,
                descender_fudge_in_ems: 0.0,
                weight: None,
                variations: Vec::new(),
            },
        );
        loader.define_font_family(
            family_id,
            FontFamilyDefinition {
                font_ids: vec![font_id],
                expected_member_count: 1,
                diagnostics: FontDiagnostics {
                    role: "regular".to_string(),
                    set: "Latin".to_string(),
                    tried: vec!["ibm_plex_text".to_string()],
                },
                after_system_fallbacks: 0,
            },
        );

        let family = loader.get_or_load_font_family_rc(family_id);
        let before = (
            loader.font_definitions.len(),
            loader.font_cache.len(),
            loader.font_family_definitions.len(),
            loader.font_family_cache.len(),
        );
        let queued_http_before = cx.script_data.resources.http_resources.len();
        let shaped = family.get_or_shape("\u{10FFFF}".into());

        assert!(shaped.glyphs.iter().any(|glyph| glyph.id == 0));
        assert_eq!(
            cx.script_data.resources.http_resources.len(),
            queued_http_before,
            "a glyph miss must not enqueue an HTTP resource request"
        );
        assert_eq!(
            before,
            (
                loader.font_definitions.len(),
                loader.font_cache.len(),
                loader.font_family_definitions.len(),
                loader.font_family_cache.len(),
            ),
            "shaping a miss must only exhaust the declared in-memory chain"
        );
    }

    #[test]
    fn fallback_font_handles_a_primary_glyph_miss() {
        let mut loader = Loader::new(layouter::Settings::default().loader);
        let primary_id: FontId = 0xCAFE_D001_u64.into();
        let fallback_id: FontId = 0xCAFE_D002_u64.into();
        let family_id = 0xCAFE_D003_u64.into();
        for (id, name) in [
            (primary_id, "IBMPlexSans-Text.ttf"),
            (fallback_id, "jetbrains_mono_variable.ttf"),
        ] {
            let data = HostBuf::from_file_mmap_or_read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../widgets/resources")
                    .join(name),
            )
            .expect("font bytes should load");
            loader.define_font(
                id,
                FontDefinition {
                    data,
                    index: 0,
                    ascender_fudge_in_ems: 0.0,
                    descender_fudge_in_ems: 0.0,
                    weight: None,
                    variations: Vec::new(),
                },
            );
        }
        loader.define_font_family(
            family_id,
            FontFamilyDefinition {
                font_ids: vec![primary_id, fallback_id],
                expected_member_count: 2,
                diagnostics: Default::default(),
                after_system_fallbacks: 0,
            },
        );

        let shaped = loader
            .get_or_load_font_family_rc(family_id)
            .get_or_shape("⌘".into());
        assert!(shaped.glyphs.iter().all(|glyph| glyph.id != 0));
        assert!(shaped
            .glyphs
            .iter()
            .all(|glyph| glyph.font.id() == fallback_id));
    }

    fn bundled_variable_font_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../widgets/resources/jetbrains_mono_variable.ttf")
    }

    fn outline_signature(
        font: &crate::text::font::Font,
        glyph_id: crate::text::font::GlyphId,
    ) -> u64 {
        use crate::text::glyph_outline::Command;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let outline = font
            .glyph_outline(glyph_id)
            .expect("glyph outline should exist");
        let mut hasher = DefaultHasher::new();
        for command in outline.commands() {
            match command {
                Command::MoveTo(p) => {
                    0u8.hash(&mut hasher);
                    p.x.to_bits().hash(&mut hasher);
                    p.y.to_bits().hash(&mut hasher);
                }
                Command::LineTo(p) => {
                    1u8.hash(&mut hasher);
                    p.x.to_bits().hash(&mut hasher);
                    p.y.to_bits().hash(&mut hasher);
                }
                Command::QuadTo(c, p) => {
                    2u8.hash(&mut hasher);
                    c.x.to_bits().hash(&mut hasher);
                    c.y.to_bits().hash(&mut hasher);
                    p.x.to_bits().hash(&mut hasher);
                    p.y.to_bits().hash(&mut hasher);
                }
                Command::CurveTo(c1, c2, p) => {
                    3u8.hash(&mut hasher);
                    c1.x.to_bits().hash(&mut hasher);
                    c1.y.to_bits().hash(&mut hasher);
                    c2.x.to_bits().hash(&mut hasher);
                    c2.y.to_bits().hash(&mut hasher);
                    p.x.to_bits().hash(&mut hasher);
                    p.y.to_bits().hash(&mut hasher);
                }
                Command::Close => {
                    4u8.hash(&mut hasher);
                }
            }
        }
        hasher.finish()
    }

    #[test]
    fn variable_font_weight_changes_outline_shape() {
        let mut loader = Loader::new(layouter::Settings::default().loader);
        let font_data = HostBuf::from_file_mmap_or_read(bundled_variable_font_path())
            .expect("variable font bytes should load");
        let regular_id: FontId = 0xD00D_0001_u64.into();
        let bold_id: FontId = 0xD00D_0002_u64.into();

        loader.define_font(
            regular_id,
            FontDefinition {
                data: font_data.clone(),
                index: 0,
                ascender_fudge_in_ems: 0.0,
                descender_fudge_in_ems: 0.0,
                weight: Some(200.0),
                variations: Vec::new(),
            },
        );
        loader.define_font(
            bold_id,
            FontDefinition {
                data: font_data,
                index: 0,
                ascender_fudge_in_ems: 0.0,
                descender_fudge_in_ems: 0.0,
                weight: Some(800.0),
                variations: Vec::new(),
            },
        );

        let regular = loader.get_or_load_font(regular_id).clone();
        let bold = loader.get_or_load_font(bold_id).clone();
        let glyph_id = regular.with_ttf_parser_face(|face| {
            face.glyph_index('B')
                .expect("test glyph should exist in variable font")
                .0
        });

        assert_ne!(
            outline_signature(regular.as_ref(), glyph_id),
            outline_signature(bold.as_ref(), glyph_id),
            "different weight masters should produce different outlines"
        );
    }

    /// An empty loading family whose only pending face resolves missing transitions cleanly to
    /// non-loading (`expected_member_count: 0`), evicting its cached empty family so OS fallbacks attach.
    #[test]
    fn loading_empty_family_resolved_missing_evicts_and_clears_loading() {
        let mut loader = Loader::new(layouter::Settings::default().loader);
        let fallback_id: FontId = 0xD00D_0010_u64.into();
        loader.define_font(fallback_id, FontDefinition {
            data: HostBuf::from_file_mmap_or_read(bundled_font_path()).unwrap(),
            index: 0, variations: Vec::new(), weight: None, ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0,
        });
        loader.add_system_fallback(fallback_id, false);
        let family_id: super::FontFamilyId = 0xD00D_0011_u64.into();
        loader.define_font_family(family_id, FontFamilyDefinition {
            font_ids: Vec::new(), expected_member_count: 1, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        assert!(loader.is_font_family_loading(family_id));
        assert!(loader.get_or_load_font_family(family_id).fonts().is_empty());
        assert!(loader.set_font_family_definition(family_id, FontFamilyDefinition {
            font_ids: Vec::new(), expected_member_count: 0, diagnostics: Default::default(), after_system_fallbacks: 0,
        }));
        assert!(!loader.is_font_family_loading(family_id));
        assert_eq!(loader.get_or_load_font_family(family_id).fonts().iter().map(|f| f.id()).collect::<Vec<_>>(), [fallback_id]);
    }
}
