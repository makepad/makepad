use super::{
    font::GlyphId,
    glyph_outline::{self, GlyphOutline},
};
use harfrust::{
    FontRef, GlyphBuffer, ShapeOptions, ShapePlan, ShapePlanKey, Shaper, ShaperData, ShaperInstance,
    UnicodeBuffer,
};
use makepad_shared_bytes::HostBuf;
use std::{
    cell::{OnceCell, RefCell},
    fmt,
    rc::Rc,
};

/// The bytes of a font file: file-mapped where it came from a file, so that its pages are the
/// OS page cache's and every holder of the file shares them.
pub type FontData = HostBuf;

pub struct FontFace {
    parsed: Rc<ParsedFontFace>,
    /// The variation axis values this face is read at (`(tag, value)`).
    variations: Vec<(u32, f32)>,
    /// Cached `ttf_parser::Face` with the current variations applied.
    /// Invalidated when `set_variations` is called.
    cached_ttf_face: RefCell<Option<ttf_parser::Face<'static>>>,
    /// The variable-font instance the shaper reads the face at: `None` at its default
    /// variations. Rebuilt by `set_variations`.
    shaper_instance: Option<ShaperInstance>,
    /// Plans compiled for this face at its variations. A plan bakes in the feature variations
    /// the instance selects, so `set_variations` drops them.
    cached_shape_plans: RefCell<Vec<ShapePlan>>,
    /// Lazily-built CoreText fallback for glyph outlines ttf_parser cannot
    /// read (`hvgl`-only Apple system fonts). Outer `None` = not attempted
    /// yet; inner `None` = attempted and unavailable (never retried).
    /// Invalidated when `set_variations` is called, since the CTFont carries
    /// the variation coordinates.
    #[cfg(target_vendor = "apple")]
    cached_coretext_face: RefCell<Option<Option<super::coretext::CoreTextFace>>>,
}

#[cfg(all(test, target_vendor = "apple"))]
mod coretext_gate_tests {
    use super::*;

    /// An ordinary face must never resolve a CoreText font: its space glyph
    /// has no outline either, and the resolution is a cascade-list scan plus a
    /// temp-file font load on the UI thread.
    #[test]
    fn an_ordinary_face_never_resolves_a_coretext_font() {
        let bytes = include_bytes!("../../../widgets/resources/RobotoFlex.ttf");
        let face = FontFace::from_data_and_index(FontData::from_vec(bytes.to_vec()), 0).unwrap();
        assert!(!face.outlines_live_only_in_hvgl());
        let space = face.with_ttf_parser_face(|f| f.glyph_index(' ').unwrap().0);
        assert!(face.coretext_glyph_outline(space, 2048.0).is_none());
        assert!(
            matches!(*face.cached_coretext_face.borrow(), Some(None)),
            "the gate must settle the cache without building a CoreTextFace"
        );
    }
}

#[cfg(test)]
mod mobile_font_tests {
    use super::*;

    #[test]
    fn android_font_has_shaped_advances_and_outlines() {
        let bytes = include_bytes!("../../../widgets/resources/RobotoFlex.ttf");
        for weight in [400.0, 600.0] {
            let mut face = FontFace::from_data_and_index(FontData::from_vec(bytes.to_vec()), 0).unwrap();
            face.set_variations(&[(u32::from_be_bytes(*b"wght"), weight)]);
            face.with_ttf_parser_face(|f| {
                let id = f.glyph_index('B').unwrap();
                println!("Roboto weight={weight} axes={} coordinates={} glyph={} advance={:?} bounds={:?}", f.variation_axes().len(), f.variation_coordinates().len(), id.0, f.glyph_hor_advance(id), f.glyph_bounding_box(id));
                assert!(f.glyph_hor_advance(id).unwrap() > 0);
                assert!(f.glyph_bounding_box(id).is_some(), "Roboto outline at weight {weight}");
            });
            let mut buffer = UnicodeBuffer::new();
            buffer.push_str("Browser 12:34");
            let shaped = face.shape(&[], buffer);
            assert!(shaped.glyph_positions().iter().map(|p| p.x_advance).sum::<i32>() > 0);
        }
    }
}

#[cfg(test)]
mod worker_source_tests {
    use super::*;

    /// A worker defines a face from the UI's bytes, shared: a file-mapped face is never copied.
    #[test]
    fn a_worker_source_shares_the_face_bytes() {
        let data = FontData::from_vec(include_bytes!("../../../widgets/resources/RobotoFlex.ttf").to_vec());
        let face = FontFace::from_data_and_index(data.clone(), 0).unwrap();
        assert_eq!(face.worker_source().0.as_slice().as_ptr(), data.as_slice().as_ptr());
    }
}

#[cfg(test)]
mod shape_plan_tests {
    use super::*;
    use harfrust::{Direction, Feature, Tag};

    fn roboto_flex() -> FontFace {
        let bytes = include_bytes!("../../../widgets/resources/RobotoFlex.ttf");
        FontFace::from_data_and_index(FontData::from_vec(bytes.to_vec()), 0).unwrap()
    }

    fn buffer(text: &str, direction: Option<Direction>) -> UnicodeBuffer {
        let mut buffer = UnicodeBuffer::new();
        if let Some(direction) = direction {
            buffer.set_direction(direction);
        }
        buffer.push_str(text);
        buffer
    }

    // The glyph types don't implement `PartialEq`, so we compare their Debug output.
    fn format_glyphs(glyphs: &GlyphBuffer) -> String {
        format!("{:?} {:?}", glyphs.glyph_infos(), glyphs.glyph_positions())
    }

    fn glyph_ids(glyphs: &GlyphBuffer) -> Vec<u32> {
        glyphs.glyph_infos().iter().map(|info| info.glyph_id).collect()
    }

    /// The face's cached plans give what a plan compiled for the call alone gives, at the
    /// face's variations, through a shaper built apart from the face's own caches.
    fn assert_shape_matches_unplanned(face: &FontFace, text: &str, direction: Direction, features: &[Feature]) {
        let cached = face.shape(features, buffer(text, Some(direction)));
        let font = &face.parsed.font_ref;
        let instance = ShaperInstance::from_variations(
            font,
            face.variations.iter().map(|&(tag, value)| harfrust::Variation { tag: Tag::from_u32(tag), value }),
        );
        let data = ShaperData::new(font);
        let shaper = data.shaper(font).instance(Some(&instance)).build();
        let mut unplanned = buffer(text, Some(direction));
        unplanned.guess_segment_properties();
        let expected = shaper.shape(unplanned, ShapeOptions::new().features(features));
        assert_eq!(format_glyphs(&cached), format_glyphs(&expected), "{text}");
    }

    #[test]
    fn shape_plan_cache_matches_unplanned_shaping_and_follows_variations() {
        let mut face = roboto_flex();
        let no_ligatures = [Feature::new(Tag::new(b"liga"), 0, ..)];
        // Every case has its own plan key. The digits and punctuation leave the script unset.
        let cases: [(&str, Direction, &[Feature]); 5] = [
            ("office AVATAR To", Direction::LeftToRight, &[]),
            ("office AVATAR To", Direction::LeftToRight, &no_ligatures),
            ("12:34 $5.60 (7%)", Direction::LeftToRight, &[]),
            ("12:34 $5.60 (7%)", Direction::RightToLeft, &[]),
            ("Привет, мир", Direction::LeftToRight, &[]),
        ];
        for _ in 0..2 {
            for (text, direction, features) in cases {
                assert_shape_matches_unplanned(&face, text, direction, features);
            }
        }
        assert_eq!(face.cached_shape_plans.borrow().len(), cases.len());
        let regular_dollar = glyph_ids(&face.shape(&[], buffer("$", None)));

        // A heavy weight swaps in a different `$` glyph (a feature variation), so a stale plan
        // would show up here.
        face.set_variations(&[(u32::from_be_bytes(*b"wght"), 1000.0)]);
        assert!(face.cached_shape_plans.borrow().is_empty());
        for (text, direction, features) in cases {
            assert_shape_matches_unplanned(&face, text, direction, features);
        }
        assert_ne!(glyph_ids(&face.shape(&[], buffer("$", None))), regular_dollar, "wght=1000 swaps the `$` glyph");
    }

    /// With kerning off, every shaped advance at a weight is the HVAR-varied `hmtx` advance,
    /// which ttf-parser computes independently of harfrust's per-instance region scalars.
    #[test]
    fn variable_font_advances_follow_hvar_at_every_weight() {
        let bytes = include_bytes!("../../../widgets/resources/RobotoFlex.ttf");
        let text = "Makepad office: https://AVATAR 12:34 $5.60 Привет";
        let no_kerning = [Feature::new(Tag::new(b"kern"), 0, ..)];
        let mut face = roboto_flex();
        let default_advances: Vec<i32> =
            face.shape(&no_kerning, buffer(text, None)).glyph_positions().iter().map(|pos| pos.x_advance).collect();
        for wght in [100.0, 600.0, 1000.0] {
            face.set_variations(&[(u32::from_be_bytes(*b"wght"), wght)]);
            let glyphs = face.shape(&no_kerning, buffer(text, None));
            let mut reference = ttf_parser::Face::parse(bytes, 0).unwrap();
            reference.set_variation(ttf_parser::Tag::from_bytes(b"wght"), wght);
            let advances: Vec<i32> = glyphs.glyph_positions().iter().map(|pos| pos.x_advance).collect();
            let expected: Vec<i32> = glyphs
                .glyph_infos()
                .iter()
                .map(|info| i32::from(reference.glyph_hor_advance(ttf_parser::GlyphId(info.glyph_id as u16)).unwrap()))
                .collect();
            assert_eq!(advances, expected, "wght={wght}");
            assert_ne!(advances, default_advances, "wght={wght} varies the advances");
        }
    }

    /// RobotoFlex kerns `/` through PairPos value records with GDEF variation deltas, so the kern
    /// follows the weight. The expected kerns are evaluated from the font's GDEF item variation
    /// store at each weight (default 400: −224, −130, −140).
    #[test]
    fn variable_font_kerning_follows_gdef_deltas() {
        let mut face = roboto_flex();
        let no_kerning = [Feature::new(Tag::new(b"kern"), 0, ..)];
        let cases: [(f32, [(&str, i32); 3]); 4] = [
            (100.0, [("//", -210), ("/d", 0), ("/a", 0)]),
            (400.0, [("//", -224), ("/d", -130), ("/a", -140)]),
            (600.0, [("//", -219), ("/d", -87), ("/a", -93)]),
            (1000.0, [("//", -208), ("/d", 0), ("/a", 0)]),
        ];
        for (wght, pairs) in cases {
            face.set_variations(&[(u32::from_be_bytes(*b"wght"), wght)]);
            for (pair, kern) in pairs {
                let kerned = face.shape(&[], buffer(pair, None)).glyph_positions()[0].x_advance;
                let plain = face.shape(&no_kerning, buffer(pair, None)).glyph_positions()[0].x_advance;
                assert_eq!(kerned - plain, kern, "{pair:?} at wght={wght}");
            }
        }
    }

    #[test]
    fn liga_feature_toggles_ligatures_and_a_ranged_feature_shares_one_plan() {
        let face = roboto_flex();
        let liga = face.shape(&[], buffer("office", None));
        let no_liga = face.shape(&[Feature::new(Tag::new(b"liga"), 0, ..)], buffer("office", None));
        assert!(liga.len() < no_liga.len(), "ffi ligates by default: {:?} vs {:?}", glyph_ids(&liga), glyph_ids(&no_liga));
        assert_eq!(no_liga.len(), "office".len());
        let plans = face.cached_shape_plans.borrow().len();
        // A plan only knows a feature is ranged; the ranges themselves apply per shaping. (An
        // exclusive range end reaches one cluster short, as in rustybuzz: these ranges hold
        // either way.)
        let first = face.shape(&[Feature::new(Tag::new(b"liga"), 0, 0..4)], buffer("office", None));
        let second = face.shape(&[Feature::new(Tag::new(b"liga"), 0, 4..6)], buffer("office", None));
        assert_eq!(face.cached_shape_plans.borrow().len(), plans + 1);
        assert_eq!(glyph_ids(&first), glyph_ids(&no_liga), "`liga=0` over `off` keeps `ffi` apart");
        assert_eq!(glyph_ids(&second), glyph_ids(&liga), "`liga=0` over `ce` leaves `ffi` to ligate");
    }

    #[test]
    fn a_reused_unicode_buffer_shapes_the_same() {
        let face = roboto_flex();
        let first = face.shape(&[], buffer("Settings 12:34", None));
        let expected = format_glyphs(&first);
        let mut reused = first.clear();
        assert!(reused.is_empty());
        for _ in 0..3 {
            reused.push_str("Settings 12:34");
            let shaped = face.shape(&[], reused);
            assert_eq!(format_glyphs(&shaped), expected);
            reused = shaped.clear();
        }
    }

    /// A TrueType font of Arabic beh (U+0628, glyph 1) and its isolated, final, initial and
    /// medial presentation forms (U+FE8F..U+FE92, glyphs 2..5), without a `GSUB`: the
    /// shaper joins the letters from the presentation forms in its `cmap`.
    fn arabic_presentation_forms_font() -> Vec<u8> {
        fn be16(out: &mut Vec<u8>, value: u16) {
            out.extend_from_slice(&value.to_be_bytes());
        }
        let mapping: [(u16, u16); 5] = [(0x0628, 1), (0xFE8F, 2), (0xFE90, 3), (0xFE91, 4), (0xFE92, 5)];
        let glyph_count = 6;
        let mut head = Vec::new();
        head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // version
        head.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // fontRevision
        head.extend_from_slice(&0u32.to_be_bytes()); // checksumAdjustment
        head.extend_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
        be16(&mut head, 0); // flags
        be16(&mut head, 1000); // unitsPerEm
        head.extend_from_slice(&[0; 16]); // created, modified
        for value in [0u16, (-200i16) as u16, 500, 800, 0, 8, 2, 0, 0] {
            // xMin, yMin, xMax, yMax, macStyle, lowestRecPPEM, fontDirectionHint,
            // indexToLocFormat, glyphDataFormat
            be16(&mut head, value);
        }
        let mut hhea = Vec::new();
        hhea.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        for value in [800u16, (-200i16) as u16, 0, 500, 0, 0, 500, 1, 0, 0, 0, 0, 0, 0, 0, glyph_count] {
            // ascender, descender, lineGap, advanceWidthMax, minLeftSideBearing,
            // minRightSideBearing, xMaxExtent, caretSlopeRise, caretSlopeRun, caretOffset,
            // 4 reserved, metricDataFormat, numberOfHMetrics
            be16(&mut hhea, value);
        }
        let mut maxp = 0x0000_5000u32.to_be_bytes().to_vec();
        be16(&mut maxp, glyph_count);
        let mut hmtx = Vec::new();
        for _ in 0..glyph_count {
            be16(&mut hmtx, 500);
            be16(&mut hmtx, 0);
        }
        // cmap: one Windows Unicode BMP subtable in format 4, a segment per character.
        let segments: Vec<(u16, u16, u16)> = mapping.iter().map(|&(ch, glyph)| (ch, ch, glyph.wrapping_sub(ch))).chain([(0xFFFF, 0xFFFF, 1)]).collect();
        let seg_count = segments.len() as u16;
        let mut cmap = Vec::new();
        for value in [0u16, 1, 3, 1] {
            be16(&mut cmap, value); // version, numTables, platformID, encodingID
        }
        cmap.extend_from_slice(&12u32.to_be_bytes());
        let search_range = 2 * (1u16 << (15 - seg_count.leading_zeros()));
        for value in [4, 16 + 8 * seg_count, 0, 2 * seg_count, search_range, search_range.trailing_zeros() as u16 - 1, 2 * seg_count - search_range] {
            be16(&mut cmap, value); // format, length, language, segCountX2, searchRange, entrySelector, rangeShift
        }
        segments.iter().for_each(|&(_, end, _)| be16(&mut cmap, end));
        be16(&mut cmap, 0); // reservedPad
        segments.iter().for_each(|&(start, _, _)| be16(&mut cmap, start));
        segments.iter().for_each(|&(_, _, delta)| be16(&mut cmap, delta));
        segments.iter().for_each(|_| be16(&mut cmap, 0)); // idRangeOffset
        let tables: [(&[u8; 4], Vec<u8>); 5] = [(b"cmap", cmap), (b"head", head), (b"hhea", hhea), (b"hmtx", hmtx), (b"maxp", maxp)];
        let mut font = 0x0001_0000u32.to_be_bytes().to_vec();
        for value in [5u16, 64, 2, 16] {
            be16(&mut font, value); // numTables, searchRange, entrySelector, rangeShift
        }
        let mut offset = 12 + 16 * tables.len();
        let mut body = Vec::new();
        for (tag, table) in &tables {
            font.extend_from_slice(*tag);
            font.extend_from_slice(&0u32.to_be_bytes()); // checksum: neither parser checks it
            font.extend_from_slice(&(offset as u32).to_be_bytes());
            font.extend_from_slice(&(table.len() as u32).to_be_bytes());
            body.extend_from_slice(table);
            body.resize(body.len().next_multiple_of(4), 0);
            offset = 12 + 16 * tables.len() + body.len();
        }
        font.extend(body);
        font
    }

    #[test]
    fn arabic_letters_join_right_to_left_and_keep_their_clusters() {
        let face = FontFace::from_data_and_index(FontData::from_vec(arabic_presentation_forms_font()), 0).unwrap();
        let clusters = |glyphs: &GlyphBuffer| glyphs.glyph_infos().iter().map(|info| info.cluster).collect::<Vec<_>>();
        // Each beh is two UTF-8 bytes; the clusters are their byte offsets, in visual order.
        let word = face.shape(&[], buffer("ببب", None));
        assert_eq!(glyph_ids(&word), [3, 5, 4], "final, medial, initial from the right");
        assert_eq!(clusters(&word), [4, 2, 0]);
        assert_eq!(word.glyph_positions().iter().map(|p| p.x_advance).collect::<Vec<_>>(), [500; 3]);
        let isolated = face.shape(&[], buffer("ب", None));
        assert_eq!(glyph_ids(&isolated), [2]);
        // A Latin run forced right to left keeps its characters, its clusters falling.
        let roboto = roboto_flex();
        let rtl = roboto.shape(&[], buffer("Abc", Some(Direction::RightToLeft)));
        assert_eq!(clusters(&rtl), [2, 1, 0]);
    }
}

/// A face's bytes and their parse, without a [`FontFace`]'s caches: it may cross threads, so a
/// worker parses and checks a face and [`FontFace::from_parsed`] takes it without parsing again.
pub struct ParsedFontFace {
    data: FontData,
    index: u32,
    face: ttf_parser::Face<'static>,
    /// The shaper's view of the same bytes.
    font_ref: FontRef<'static>,
    /// The shaper's per-font tables and caches, independent of variations: built on the first
    /// shaping and shared by every [`FontFace`] made from this parse.
    shaper_data: OnceCell<ShaperData>,
}

impl ParsedFontFace {
    pub fn parse(data: FontData, index: u32) -> Option<Self> {
        let parsed_data = data.clone();
        let face = ttf_parser::Face::parse(parsed_data.as_slice(), index).ok()?;
        let font_ref = FontRef::from_index(parsed_data.as_slice(), index).ok()?;
        // SAFETY: `ttf_parser::Face` and `FontRef` only borrow the bytes inside `data`.
        // `ParsedFontFace` owns `data`, which is backed by heap/mmap/leased storage
        // (via `Arc` inside `HostBuf`) whose address remains stable even if
        // `ParsedFontFace` itself moves. The transmuted views never outlive the
        // owned bytes because all are stored in the same `ParsedFontFace`.
        // This owner never mutates data; other HostBuf clones copy before writing.
        let (face, font_ref) = unsafe {
            (
                std::mem::transmute::<ttf_parser::Face<'_>, ttf_parser::Face<'static>>(face),
                std::mem::transmute::<FontRef<'_>, FontRef<'static>>(font_ref),
            )
        };
        Some(Self { data, index, face, font_ref, shaper_data: OnceCell::new() })
    }

    /// The face at its default variations.
    pub fn face(&self) -> &ttf_parser::Face<'_> {
        &self.face
    }

    /// A shaper over this face at `instance` (the default variations when `None`).
    fn shaper<'a>(&'a self, instance: Option<&'a ShaperInstance>) -> Shaper<'a> {
        self.shaper_data
            .get_or_init(|| ShaperData::new(&self.font_ref))
            .shaper(&self.font_ref)
            .instance(instance)
            .build()
    }

    /// Shapes `buffer` at the face's default variations with a plan compiled for this call
    /// alone: for one-off probes of a face. [`FontFace::shape`] keeps its plans.
    pub fn shape(&self, features: &[harfrust::Feature], mut buffer: UnicodeBuffer) -> GlyphBuffer {
        buffer.guess_segment_properties();
        self.shaper(None).shape(buffer, ShapeOptions::new().features(features))
    }
}

impl Clone for FontFace {
    fn clone(&self) -> Self {
        Self {
            parsed: self.parsed.clone(),
            variations: self.variations.clone(),
            cached_ttf_face: RefCell::new(None),
            shaper_instance: self.shaper_instance.clone(),
            cached_shape_plans: RefCell::new(Vec::new()),
            #[cfg(target_vendor = "apple")]
            cached_coretext_face: RefCell::new(None),
        }
    }
}

impl fmt::Debug for ParsedFontFace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedFontFace")
            .field("index", &self.index)
            .field("len", &self.data.len())
            .finish()
    }
}

impl fmt::Debug for FontFace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FontFace")
            .field("parsed", &self.parsed)
            .field("variation_count", &self.variations.len())
            .finish()
    }
}

impl FontFace {
    /// What a worker defines this face from: its bytes (shared, not copied), index and variations.
    pub fn worker_source(&self) -> (FontData, u32, Vec<(u32, f32)>) {
        (
            self.parsed.data.clone(),
            self.parsed.index,
            self.variations.clone(),
        )
    }

    pub fn from_data_and_index(data: FontData, index: u32) -> Option<Self> {
        ParsedFontFace::parse(data, index).map(Self::from_parsed)
    }

    pub fn from_parsed(parsed: ParsedFontFace) -> Self {
        Self {
            parsed: Rc::new(parsed),
            variations: Vec::new(),
            cached_ttf_face: RefCell::new(None),
            shaper_instance: None,
            cached_shape_plans: RefCell::new(Vec::new()),
            #[cfg(target_vendor = "apple")]
            cached_coretext_face: RefCell::new(None),
        }
    }

    pub fn with_ttf_parser_face<R>(&self, f: impl FnOnce(&ttf_parser::Face<'_>) -> R) -> R {
        if self.variations.is_empty() {
            return f(&self.parsed.face);
        }

        {
            let mut ttf_cache = self.cached_ttf_face.borrow_mut();
            if ttf_cache.is_none() {
                let mut face = self.parsed.face.clone();
                for &(tag, value) in &self.variations {
                    let _ = face.set_variation(ttf_parser::Tag(tag), value);
                }
                *ttf_cache = Some(face);
            }
        }

        let ttf_cache = self.cached_ttf_face.borrow();
        f(ttf_cache.as_ref().unwrap())
    }

    /// The glyph's outline at this face's variations, in font units, with the same
    /// CoreText fallback as screen text when the parser cannot read its outlines.
    pub fn glyph_outline(&self, glyph_id: GlyphId, units_per_em: f32) -> Option<GlyphOutline> {
        let outline = self.with_ttf_parser_face(|face| {
            let mut builder = glyph_outline::Builder::new();
            face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder)?;
            builder.finish(units_per_em)
        });
        #[cfg(target_vendor = "apple")]
        let outline = outline.or_else(|| self.coretext_glyph_outline(glyph_id, units_per_em));
        outline
    }

    /// The face's bytes and their parse, shared by every variation of the face.
    pub fn parsed(&self) -> &ParsedFontFace {
        &self.parsed
    }

    /// Shapes `buffer` at this face's variations, guessing its unset direction, script and
    /// language from its text first. Each distinct plan (direction, script, language and
    /// features; a ranged feature matches any range) is compiled once per face.
    pub fn shape(&self, features: &[harfrust::Feature], mut buffer: UnicodeBuffer) -> GlyphBuffer {
        buffer.guess_segment_properties();
        let direction = buffer.direction();
        // A guess never stores `UNKNOWN`, so reading that back means the script is unset.
        let script = Some(buffer.script()).filter(|&script| script != harfrust::script::UNKNOWN);
        let language = buffer.language();
        let instance = self.shaper_instance.as_ref();
        let shaper = self.parsed.shaper(instance);
        let key = ShapePlanKey::new(script, direction)
            .language(language.as_ref())
            .instance(instance)
            .features(features);
        let mut plans = self.cached_shape_plans.borrow_mut();
        let index = match plans.iter().position(|plan| key.matches(plan)) {
            Some(index) => index,
            None => {
                plans.push(ShapePlan::new(&shaper, direction, script, language.as_ref(), features));
                plans.len() - 1
            }
        };
        shaper.shape(buffer, ShapeOptions::new().plan(Some(&plans[index])).features(features))
    }

    pub fn data(&self) -> &FontData {
        &self.parsed.data
    }

    /// The face's index in its font collection (0 for a single font).
    pub fn index(&self) -> u32 {
        self.parsed.index
    }

    /// The variation axis values this face is read at (`(tag, value)`).
    pub fn variation_coords(&self) -> Vec<(u32, f32)> {
        self.variations.clone()
    }

    pub fn set_variations(&mut self, variations: &[(u32, f32)]) {
        self.variations.clear();
        self.variations.extend_from_slice(variations);
        *self.cached_ttf_face.borrow_mut() = None;
        self.shaper_instance = (!variations.is_empty()).then(|| {
            ShaperInstance::from_variations(
                &self.parsed.font_ref,
                variations.iter().map(|&(tag, value)| harfrust::Variation {
                    tag: harfrust::Tag::from_u32(tag),
                    value,
                }),
            )
        });
        // Plans bake in the feature variations the old instance selected.
        self.cached_shape_plans.borrow_mut().clear();
        // The CoreText fallback carries variation coordinates on its CTFont.
        #[cfg(target_vendor = "apple")]
        {
            *self.cached_coretext_face.borrow_mut() = None;
        }
    }

    /// Whether ttf_parser can never outline this face while CoreText can: no
    /// `glyf`, `CFF` or `CFF2` table, and an `hvgl` table present. A bitmap
    /// face (`sbix` emoji) has none of the four and stays out.
    #[cfg(target_vendor = "apple")]
    fn outlines_live_only_in_hvgl(&self) -> bool {
        self.with_ttf_parser_face(|face| {
            let tables = face.tables();
            tables.glyf.is_none()
                && tables.cff.is_none()
                && tables.cff2.is_none()
                && face
                    .raw_face()
                    .table(ttf_parser::Tag::from_bytes(b"hvgl"))
                    .is_some()
        })
    }

    /// Outline a glyph via the CoreText fallback. Used only when ttf_parser
    /// finds no outline (fonts whose outlines live in Apple's proprietary
    /// `hvgl` table, e.g. PingFang on macOS 26+). The CTFont is built lazily
    /// from the same face bytes, so glyph IDs are consistent with the
    /// ttf_parser/harfrust view of this face; a failed attempt is remembered
    /// and never retried.
    #[cfg(target_vendor = "apple")]
    pub(super) fn coretext_glyph_outline(
        &self,
        glyph_id: u16,
        units_per_em: f32,
    ) -> Option<super::glyph_outline::GlyphOutline> {
        {
            let mut cache = self.cached_coretext_face.borrow_mut();
            if cache.is_none() {
                // Every face gets here, not just an hvgl one: a space has no
                // outline in any font. Resolving a CTFont for an ordinary face
                // would cost a cascade-list scan and a temp-file font load on
                // the UI thread to outline nothing, so only a face whose
                // outlines live solely in `hvgl` is ever resolved.
                *cache = Some(if self.outlines_live_only_in_hvgl() {
                    super::coretext::CoreTextFace::new(
                        self.parsed.data.as_slice(),
                        self.parsed.index,
                        units_per_em,
                        &self.variations,
                    )
                } else {
                    None
                });
            }
        }
        let cache = self.cached_coretext_face.borrow();
        cache
            .as_ref()
            .unwrap()
            .as_ref()?
            .glyph_outline(glyph_id, units_per_em)
    }
}
