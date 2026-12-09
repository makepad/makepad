#![forbid(unsafe_code)]
//! Font bytes shared between site threads. Only catalog construction and the installed-face
//! loader use the UI context. Each site owns its shaping plans and its layout caches.
use crate::text_measurer::{
    choose_families, family_name, system_font_ascent_fudge_in_ems, width_with_spacing,
    BorrowedStyleKey, FastMap, FnvBuildHasher, OwnedStyleKey, StyleKey, MAX_METRICS_CACHE,
    MAX_STYLE_CACHE, MAX_WIDTH_CACHE, PT_PER_CSS_PX,
};
use crate::{wt, WebFonts};
use makepad_widgets::makepad_draw::text::{font::Font, fonts::Fonts};
use makepad_widgets::makepad_platform::{
    font_policy::{needs_emoji_presentation, LAZY_FONT_FALLBACKS}, script::res::crate_resource_abs_path,
};
use makepad_widgets::Cx;
use rustybuzz::{Direction, Feature, GlyphBuffer, ShapePlan, UnicodeBuffer, Variation};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::{atomic::{AtomicU64, Ordering}, Arc, RwLock};
use std::task::Poll;
use ttf_parser::{Face, GlyphId, Tag};

#[derive(Clone, Debug)]
pub struct FontFaceBytes {
    pub data: Arc<[u8]>,
    pub face_index: u32,
    pub weight: u16,
    pub italic: bool,
    pub family_lower: Arc<str>,
}

impl FontFaceBytes {
    fn from_draw(font: &Font, family: &str) -> Self {
        let (weight, italic) = font.with_ttf_parser_face(|face|
            (face.weight().to_number(), face.is_italic() || face.is_oblique()));
        Self { data: font.data().as_slice().into(), face_index: font.face().index(),
            weight, italic, family_lower: family.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontLookupRequest {
    pub family: String,
    pub weight: u16,
    pub italic: bool,
}

type FamilyKey = (String, bool, bool);
type LookupHook = Arc<dyn Fn(&str, u16, bool) + Send + Sync>;

#[derive(Default)]
struct SystemFamilies {
    settled: HashMap<FamilyKey, Arc<[FontFaceBytes]>>,
    pending: HashMap<FamilyKey, u16>,
    hook: Option<LookupHook>,
}

pub struct FontCatalog {
    generation: AtomicU64,
    bundled: [FontFaceBytes; 5],
    system: RwLock<SystemFamilies>,
    fallbacks: RwLock<Arc<[FontFaceBytes]>>,
}

impl FontCatalog {
    /// Bundled faces in CSS order: regular, bold, italic, bold italic, monospace.
    pub fn new(bundled: [FontFaceBytes; 5]) -> Arc<Self> {
        Arc::new(Self { bundled, generation: AtomicU64::new(0),
            system: RwLock::default(), fallbacks: RwLock::default() })
    }

    pub fn from_web_fonts(cx: &mut Cx, fonts: &WebFonts) -> Arc<Self> {
        let styles = fonts.bundled_styles();
        let bundled = std::array::from_fn(|i| {
            let name = if i == 4 { "monospace" } else { "sans-serif" };
            let style = styles[i];
            style.ensure_fonts_loaded(cx);
            let family = cx.get_global::<Rc<RefCell<Fonts>>>().borrow_mut()
                .get_or_load_font_family(style.font_family_id());
            family.fonts().first().map_or_else(
                || FontFaceBytes { data: Arc::default(), face_index: 0, weight: 400,
                    italic: false, family_lower: name.into() },
                |font| FontFaceBytes::from_draw(font, name))
        });
        let catalog = Self::new(bundled);
        let faces = LAZY_FONT_FALLBACKS.iter().filter_map(|fallback| {
            let asset = fallback.asset;
            let path = cx.with_vm(|vm| crate_resource_abs_path(vm, asset.resource_path))?;
            let data = cx.get_resource_font_bytes_by_path(&path).map(|buf| Arc::from(buf.as_slice()))?;
            Some(FontFaceBytes { data, face_index: 0, weight: asset.weight as u16,
                italic: false, family_lower: asset.id.into() })
        }).collect();
        catalog.set_fallback_faces(faces);
        catalog
    }

    pub fn generation(&self) -> u64 { self.generation.load(Ordering::Acquire) }

    pub fn set_fallback_faces(&self, faces: Vec<FontFaceBytes>) {
        let mut current = self.fallbacks.write().unwrap();
        *current = faces.into();
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn fallback_faces(&self) -> Arc<[FontFaceBytes]> { self.fallbacks.read().unwrap().clone() }

    pub fn register_system_family(&self, family: &str, bold: bool, italic: bool, faces: Option<Vec<FontFaceBytes>>) {
        let key = (family_name(family).to_lowercase(), bold, italic);
        let faces = faces.unwrap_or_default().into();
        let mut system = self.system.write().unwrap();
        system.pending.remove(&key);
        system.settled.insert(key, faces);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// The hook queues a request. Call it outside the lock so it may register an immediate answer.
    pub fn set_lookup_hook(&self, hook: LookupHook) {
        let mut system = self.system.write().unwrap();
        system.hook = Some(hook.clone());
        let requests = pending_requests(&system);
        drop(system);
        for req in requests { hook(&req.family, req.weight, req.italic); }
    }

    /// An empty slice means the family is known to be unavailable. None means it is pending.
    pub fn lookup_system_family(&self, family: &str, weight: u16, italic: bool) -> Option<Arc<[FontFaceBytes]>> {
        let key = (family_name(family).to_lowercase(), weight >= 600, italic);
        let system = self.system.read().unwrap();
        if let Some(faces) = system.settled.get(&key) { return Some(faces.clone()); }
        if system.pending.contains_key(&key) { return None; }
        drop(system);
        let mut system = self.system.write().unwrap();
        if let Some(faces) = system.settled.get(&key) { return Some(faces.clone()); }
        if let std::collections::hash_map::Entry::Vacant(slot) = system.pending.entry(key.clone()) {
            slot.insert(weight);
            let hook = system.hook.clone();
            drop(system);
            if let Some(hook) = hook { hook(&key.0, weight, italic); }
        }
        None
    }

    /// Starts or collects the UI's usual asynchronous installed-font lookup for pending requests.
    /// Hosts supplying bytes themselves can call register_system_family directly.
    pub fn sync_from_cx(&self, cx: &mut Cx) {
        let requests = pending_requests(&self.system.read().unwrap());
        for req in requests {
            let Poll::Ready(font) = WebFonts::resolved_system_face(cx, req.family.clone(), req.weight, req.italic)
                else { continue };
            let faces: Arc<[_]> = font.iter().map(|f| FontFaceBytes::from_draw(f, &req.family)).collect();
            let key = (req.family, req.weight >= 600, req.italic);
            let mut system = self.system.write().unwrap();
            if system.pending.remove(&key).is_some() {
                system.settled.insert(key, faces);
                self.generation.fetch_add(1, Ordering::Release);
            }
        }
    }
}

fn pending_requests(system: &SystemFamilies) -> Vec<FontLookupRequest> {
    system.pending.iter().map(|((family, _, italic), weight)| FontLookupRequest {
        family: family.clone(), weight: *weight, italic: *italic,
    }).collect()
}

fn parse(data: &[u8], index: u32) -> Option<Face<'_>> {
    let face = Face::parse(data, index).ok()?;
    ((16..=16384).contains(&face.units_per_em()) && face.number_of_glyphs() > 0).then_some(face)
}

#[derive(Clone)]
struct Instance {
    data: Arc<[u8]>,
    face_index: u32,
    variations: Vec<(u32, f32)>,
    key: (usize, usize, u32, u64),
}

impl Instance {
    fn new(face: &FontFaceBytes, axes: Option<(u16, bool)>) -> Self {
        // Draw's Loader appends wght after the explicit axes. Order matters: ttf-parser
        // applies the font's avar mapping to its coordinates after each set_variation.
        let variations = axes.map_or_else(Vec::new, |(weight, display)| vec![
            (u32::from_be_bytes(*b"opsz"), if display { 28.0 } else { 17.0 }),
            (u32::from_be_bytes(*b"wght"), f32::from(weight)),
        ]);
        let mut hash = FnvBuildHasher.build_hasher();
        for (tag, value) in &variations {
            tag.hash(&mut hash);
            value.to_bits().hash(&mut hash);
        }
        let key = (face.data.as_ptr() as usize, face.data.len(), face.face_index, hash.finish());
        Self { data: face.data.clone(), face_index: face.face_index, variations, key }
    }

    fn matches(&self, other: &Self) -> bool {
        self.key == other.key && Arc::ptr_eq(&self.data, &other.data) && self.variations == other.variations
    }
}

struct CachedShapePlan {
    direction: Direction,
    script: Option<rustybuzz::Script>,
    language: Option<rustybuzz::Language>,
    features: Vec<Feature>,
    plan: ShapePlan,
}

struct CachedFaceEntry {
    instance: Instance,
    units_per_em: f32,
    ascender_in_ems: f32,
    descender_in_ems: f32,
    line_gap_in_ems: f32,
    has_color_bitmaps: bool,
    shape_plans: Vec<CachedShapePlan>,
}

impl CachedFaceEntry {
    fn new(instance: &Instance) -> Option<Self> {
        let mut face = parse(&instance.data, instance.face_index)?;
        for &(tag, value) in &instance.variations { face.set_variation(Tag(tag), value); }
        let em = f32::from(face.units_per_em());
        Some(Self { instance: instance.clone(), units_per_em: em, ascender_in_ems: f32::from(face.ascender()) / em,
            descender_in_ems: f32::from(face.descender()) / em, line_gap_in_ems: f32::from(face.line_gap()) / em,
            has_color_bitmaps: face.tables().cbdt.is_some() || face.tables().sbix.is_some(), shape_plans: Vec::new() })
    }

    fn shape(&mut self, mut buffer: UnicodeBuffer, features: &[Feature], check_bitmap: bool) -> (GlyphBuffer, Direction, bool) {
        // Only a plan and immutable owned bytes survive the call. The parsed face borrows these
        // bytes for exactly as long as HarfBuzz uses it.
        let source = &self.instance;
        let mut face = rustybuzz::Face::from_face(parse(&source.data, source.face_index).expect("validated face"));
        for &(tag, value) in &source.variations { face.set_variations(&[Variation { tag: Tag(tag), value }]); }
        buffer.guess_segment_properties();
        let direction = buffer.direction();
        let script = Some(buffer.script()).filter(|s| *s != rustybuzz::script::UNKNOWN);
        let language = buffer.language();
        let plans = &mut self.shape_plans;
        let i = plans.iter().position(|p| p.script == script && p.direction == direction &&
            p.language == language && p.features == features).unwrap_or_else(|| {
            let plan = ShapePlan::new(&face, direction, script, language.as_ref(), features);
            plans.push(CachedShapePlan { direction, script, language, features: features.into(), plan });
            plans.len() - 1
        });
        let shaped = rustybuzz::shape_with_plan(&face, &plans[i].plan, buffer);
        let bitmap = check_bitmap && shaped.glyph_infos().iter().all(|g| g.glyph_id != 0) &&
            shaped.glyph_infos().iter().any(|g| {
                face.glyph_raster_image(GlyphId(g.glyph_id as u16), u16::MAX)
                    .is_some_and(|img| img.format == ttf_parser::RasterImageFormat::PNG)
            });
        (shaped, direction, bitmap)
    }
}

#[derive(Default)]
struct FaceCache {
    entries: VecDeque<Box<CachedFaceEntry>>,
    buffer: UnicodeBuffer,
}

impl FaceCache {
    fn entry(&mut self, instance: &Instance) -> Option<&mut CachedFaceEntry> {
        match self.entries.iter().position(|entry| entry.instance.matches(instance)) {
            Some(0) => {}
            Some(i) => {
                let entry = self.entries.remove(i).unwrap();
                self.entries.push_front(entry);
            }
            None => {
                let entry = CachedFaceEntry::new(instance)?;
                if self.entries.len() == 128 { self.entries.pop_back(); }
                self.entries.push_front(Box::new(entry));
            }
        }
        self.entries.front_mut().map(Box::as_mut)
    }
}

struct WebFontFace {
    face: FontFaceBytes,
    weight_max: u16,
}

impl WebFontFace {
    // CSS Fonts weight search order, as in WebFontEntry::rank.
    fn rank(&self, spec: &wt::FontSpec) -> (bool, u8, u16) {
        let weight = spec.weight;
        let w = weight.clamp(self.face.weight, self.weight_max);
        let group = if w == weight { 0 }
            else if weight < 400 { if w < weight { 1 } else { 2 } }
            else if weight > 500 { if w > weight { 1 } else { 2 } }
            else if w <= 500 && w > weight { 1 }
            else if w < weight { 2 } else { 3 };
        (self.face.italic != spec.italic, group, w.abs_diff(weight))
    }
}

struct ChainFace { instance: Instance, color: bool, em: f32 }

#[derive(Default)]
struct Style {
    faces: Vec<ChainFace>,
    metrics_in_ems: Option<(f32, f32, f32)>,
    settled: bool,
}

impl Style {
    fn append(&mut self, cache: &mut FaceCache, face: &FontFaceBytes, axes: Option<(u16, bool)>, fudge: f32) {
        let instance = Instance::new(face, axes);
        let Some(entry) = cache.entry(&instance) else { return };
        self.metrics_in_ems.get_or_insert((entry.ascender_in_ems + fudge, entry.descender_in_ems, entry.line_gap_in_ems));
        self.faces.push(ChainFace { instance, color: entry.has_color_bitmaps, em: entry.units_per_em });
    }
}

struct HotFont {
    families: Vec<String>,
    weight: u16,
    italic: bool,
    display: bool,
    style: usize,
}

/// Site-local font resolution and shaping. Style indices are valid until all result caches are
/// cleared together. No catalog locks or face parsing on warm width or metrics lookups.
pub struct SiteTextMeasurer {
    catalog: Arc<FontCatalog>,
    seen_catalog_gen: u64,
    web_faces: Vec<WebFontFace>,
    web_fonts_gen: u64,
    last_font: Option<HotFont>,
    styles: Vec<Style>,
    style_cache: FastMap<OwnedStyleKey, usize>,
    metrics_cache: FastMap<(usize, u32), wt::FontMetrics>,
    width_cache: FastMap<(usize, u32, bool), FastMap<Box<str>, f32>>,
    width_entries: usize,
    faces: FaceCache,
}

impl SiteTextMeasurer {
    pub fn new(catalog: Arc<FontCatalog>) -> Self {
        Self { seen_catalog_gen: catalog.generation(), catalog, web_faces: Vec::new(), web_fonts_gen: 0,
            last_font: None, styles: Vec::new(), style_cache: FastMap::default(), metrics_cache: FastMap::default(),
            width_cache: FastMap::default(), width_entries: 0, faces: FaceCache::default() }
    }

    pub fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>) {
        self.put_web_font_with_range(family, weight, weight, italic, data);
    }

    pub fn put_web_font_with_range(&mut self, family: String, weight_min: u16, weight_max: u16, italic: bool, data: Arc<[u8]>) {
        if weight_min > weight_max || parse(&data, 0).is_none() { return; }
        let face = FontFaceBytes { data, face_index: 0, weight: weight_min, italic,
            family_lower: family_name(&family).to_lowercase().into() };
        self.web_faces.push(WebFontFace { face, weight_max });
        self.web_fonts_gen += 1;
        self.clear_results();
    }

    pub fn clear_web_fonts(&mut self) {
        self.web_faces.clear();
        self.web_fonts_gen += 1;
        self.clear_results();
        self.faces.entries.clear();
    }

    fn clear_results(&mut self) {
        self.last_font = None;
        self.styles.clear();
        self.style_cache.clear();
        self.metrics_cache.clear();
        self.width_cache.clear();
        self.width_entries = 0;
    }

    pub fn catalog_generation_changed(&self) -> bool { self.seen_catalog_gen != self.catalog.generation() }

    pub fn sync_generation(&mut self) -> bool {
        let generation = self.catalog.generation();
        if self.seen_catalog_gen == generation { return false; }
        self.seen_catalog_gen = generation;
        self.clear_results();
        true
    }

    fn resolve(&mut self, spec: &wt::FontSpec) -> Style {
        let choice = choose_families(&spec.families);
        let display = spec.size_px >= 20.0;
        let mut style = Style { settled: true, ..Default::default() };
        for name in choice.names {
            let lower = name.to_lowercase();
            let matches = self.web_faces.iter().rev().filter(|w| w.face.family_lower.as_ref() == lower);
            if let Some(best) = matches.clone().map(|w| w.rank(spec)).min() {
                for web in matches.filter(|w| w.rank(spec) == best) {
                    let axes = (web.face.weight < web.weight_max)
                        .then(|| (spec.weight.clamp(web.face.weight, web.weight_max), display));
                    style.append(&mut self.faces, &web.face, axes, 0.0);
                }
            } else if let Some(faces) = self.catalog.lookup_system_family(&name, spec.weight, spec.italic) {
                for face in faces.iter() {
                    style.append(&mut self.faces, face, Some((spec.weight, display)), system_font_ascent_fudge_in_ems(&name));
                }
            } else { style.settled = false; }
        }
        let i = if choice.mono { 4 } else { usize::from(spec.weight >= 600) + 2 * usize::from(spec.italic) };
        style.append(&mut self.faces, &self.catalog.bundled[i], None, 0.0);
        for face in self.catalog.fallback_faces().iter() {
            style.append(&mut self.faces, face, None, 0.0);
        }
        style
    }

    fn style(&mut self, spec: &wt::FontSpec) -> usize {
        self.sync_generation();
        let display = spec.size_px >= 20.0;
        if let Some(last) = &self.last_font {
            if last.weight == spec.weight && last.italic == spec.italic && last.display == display && last.families == spec.families {
                return last.style;
            }
        }
        let lookup = BorrowedStyleKey::new(spec, self.web_fonts_gen);
        let id = match self.style_cache.get(&lookup as &dyn StyleKey) {
            Some(&id) => id,
            None => {
                if self.styles.len() == MAX_STYLE_CACHE { self.clear_results(); }
                let style = self.resolve(spec);
                let id = self.styles.len();
                self.styles.push(style);
                self.style_cache.insert(lookup.owned(), id);
                id
            }
        };
        self.last_font = Some(HotFont { families: spec.families.clone(), weight: spec.weight,
            italic: spec.italic, display, style: id });
        id
    }

    fn width(&mut self, id: usize, size: f32, text: &str, spaced: bool) -> f32 {
        if text.is_empty() { return 0.0; }
        let key = (id, size.to_bits(), spaced);
        if let Some(&width) = self.width_cache.get(&key).and_then(|widths| widths.get(text)) { return width; }
        let style = &self.styles[id];
        let size = size * PT_PER_CSS_PX * 96.0 / 72.0;
        let features = [*b"liga", *b"clig", *b"dlig", *b"hlig", *b"calt"]
            .map(|tag| Feature::new(Tag::from_bytes(&tag), 0, ..));
        let mut shaper = RunWidth { cache: &mut self.faces, faces: &style.faces, size,
            features: if spaced { &features } else { &[] }, missing: false, width: 0.0 };
        let mut width = 0.0_f32;
        for row in rows(text) {
            shaper.width = 0.0;
            shaper.row(row);
            width = width.max(shaper.width);
        }
        if style.settled && (!shaper.missing || text.is_ascii()) {
            if self.width_entries == MAX_WIDTH_CACHE {
                self.width_cache.clear();
                self.width_entries = 0;
            }
            self.width_cache.entry(key).or_default().insert(text.into(), width);
            self.width_entries += 1;
        }
        width
    }
}

impl wt::TextMeasurer for SiteTextMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics {
        let size = font.size_px;
        if !size.is_finite() || size <= 0.0 {
            return wt::FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
        }
        let id = self.style(font);
        let key = (id, size.to_bits());
        if let Some(&metrics) = self.metrics_cache.get(&key) { return metrics; }
        let style = &self.styles[id];
        let Some((asc, desc, gap)) = style.metrics_in_ems else {
            return wt::FontMetrics { ascent: size * 0.8, descent: size * 0.2, line_height: size * 1.2 };
        };
        let size = size * PT_PER_CSS_PX * 96.0 / 72.0;
        let ascent = (asc * size).max(0.0);
        let descent = (-desc * size).max(0.0);
        let metrics = wt::FontMetrics { ascent, descent, line_height: ascent + descent + (gap * size).max(0.0) };
        if style.settled {
            if self.metrics_cache.len() == MAX_METRICS_CACHE { self.metrics_cache.clear(); }
            self.metrics_cache.insert(key, metrics);
        }
        metrics
    }

    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        if text.is_empty() { return 0.0; }
        let id = (font.size_px.is_finite() && font.size_px > 0.0).then(|| self.style(font));
        let spaced = font.letter_spacing.is_finite() && font.letter_spacing != 0.0;
        width_with_spacing(font, text, |s| id.map_or(0.0, |id| self.width(id, font.size_px, s, spaced)))
    }
}

// For a maximum width an empty row between CR and LF does not change the result.
fn rows(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\r', '\n', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'])
}

struct RunWidth<'a> {
    cache: &'a mut FaceCache,
    faces: &'a [ChainFace],
    features: &'a [Feature],
    size: f32,
    missing: bool,
    width: f32,
}

// Approximates UAX #29 clusters using CSS spacing_clusters plus regional-indicator flag pairs
// without needing an extra unicode-segmentation dependency in makepad-web-renderer.
fn shaping_clusters(text: &str) -> impl Iterator<Item = &str> {
    let mut clusters = wt::spacing_clusters(text).peekable();
    let mut start = 0;
    std::iter::from_fn(move || {
        let cluster = clusters.next()?;
        let regional = |s: &str| matches!(s.chars().next(), Some('\u{1f1e6}'..='\u{1f1ff}'));
        let mut len = cluster.len();
        if regional(cluster) && clusters.peek().is_some_and(|s| regional(s)) {
            len += clusters.next().unwrap().len();
        }
        let end = start + len;
        Some(&text[std::mem::replace(&mut start, end)..end])
    })
}

// Strong RTL Unicode blocks matching draw/src/text/shaper.rs:is_definitely_ltr.
fn is_rtl_block_char(c: char) -> bool {
    matches!(
        c as u32,
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF
    )
}

fn is_neutral_bidi_char(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{200C}'..='\u{200F}') || (!c.is_alphabetic() && !is_rtl_block_char(c))
}

/// Splits the leading same-direction run from a non-empty UTF-8 slice using the lightweight
/// LTR-base RTL/LTR heuristic (full UAX #9 runs in `makepad-web-layout` before measuring).
fn next_bidi_run(rest: &str) -> (&str, Direction) {
    let first = rest.chars().next().expect("non-empty run");
    if is_rtl_block_char(first) {
        let start = first.len_utf8();
        let mut rtl_end = start;
        for (i, ch) in rest[start..].char_indices() {
            let end = start + i + ch.len_utf8();
            if is_rtl_block_char(ch) {
                rtl_end = end;
            } else if !is_neutral_bidi_char(ch) {
                break;
            }
        }
        (&rest[..rtl_end], Direction::RightToLeft)
    } else {
        let ltr_end = rest.char_indices().find(|&(_, ch)| is_rtl_block_char(ch)).map_or(rest.len(), |(i, _)| i);
        (&rest[..ltr_end], Direction::LeftToRight)
    }
}

impl RunWidth<'_> {
    fn shape(&mut self, text: &str, i: usize, direction: Direction, color: bool) -> (GlyphBuffer, Direction, bool) {
        let mut buffer = std::mem::take(&mut self.cache.buffer);
        buffer.set_direction(direction);
        if text.is_ascii() {
            buffer.push_str(text);
        } else {
            let mut start = 0;
            for cluster in shaping_clusters(text) {
                for ch in cluster.chars() { buffer.add(ch, start); }
                start += cluster.len() as u32;
            }
        }
        self.cache.entry(&self.faces[i].instance).expect("validated style face").shape(buffer, self.features, color)
    }

    fn row(&mut self, text: &str) {
        if text.is_ascii() || !text.chars().any(is_rtl_block_char) {
            self.shape_run(text, Direction::LeftToRight);
            return;
        }
        let mut pos = 0;
        while pos < text.len() {
            let (run, direction) = next_bidi_run(&text[pos..]);
            self.shape_run(run, direction);
            pos += run.len();
        }
    }

    fn shape_run(&mut self, text: &str, direction: Direction) {
        let mut start = 0;
        if !text.is_ascii() && self.faces.len() > 1 && self.faces.iter().any(|f| f.color) {
            let mut pos = 0;
            for cluster in shaping_clusters(text) {
                if needs_emoji_presentation(cluster) {
                    for i in 0..self.faces.len() {
                        if !self.faces[i].color { continue; }
                        let (glyphs, _, color) = self.shape(cluster, i, direction, true);
                        if color {
                            self.span(&text[start..pos], direction);
                            for p in glyphs.glyph_positions() { self.width += p.x_advance as f32 / self.faces[i].em * self.size; }
                            start = pos + cluster.len();
                        }
                        self.cache.buffer = glyphs.clear();
                        if color { break; }
                    }
                }
                pos += cluster.len();
            }
        }
        self.span(&text[start..], direction);
    }

    fn span(&mut self, text: &str, direction: Direction) {
        if text.is_empty() { return; }
        if self.faces.is_empty() { self.missing = true; return; }
        // A heap stack keeps even long chains of tied web subsets off the call stack.
        // Resume each parent at the next glyph so the pixel sum has DrawText's rounding order.
        let mut frames = Vec::new();
        let mut next = Some((text, 0, direction));
        loop {
            if let Some((span, i, direction)) = next.take() {
                let (glyphs, direction, _) = self.shape(span, i, direction, false);
                let missing = glyphs.glyph_infos().iter().any(|g| g.glyph_id == 0);
                if missing && i + 1 < self.faces.len() {
                    frames.push(FallbackFrame { text: span, face: i, glyphs, direction, cursor: 0 });
                } else {
                    self.missing |= missing;
                    for p in glyphs.glyph_positions() { self.width += p.x_advance as f32 / self.faces[i].em * self.size; }
                    self.cache.buffer = glyphs.clear();
                }
            }
            let Some(frame) = frames.last_mut() else { break };
            if let Some(span) = frame.take_missing(&mut self.width, self.faces[frame.face].em, self.size, &mut self.missing) {
                next = Some((span, frame.face + 1, frame.direction));
            } else {
                self.cache.buffer = frames.pop().unwrap().glyphs.clear();
            }
        }
    }
}

struct FallbackFrame<'a> {
    text: &'a str,
    face: usize,
    glyphs: GlyphBuffer,
    direction: Direction,
    cursor: usize,
}

impl<'a> FallbackFrame<'a> {
    // Append covered clusters, then return the logical substring of the next contiguous
    // missing group. Guard against non-monotonic or out-of-bounds clusters from untrusted fonts.
    fn take_missing(&mut self, width: &mut f32, em: f32, size: f32, missing_flag: &mut bool) -> Option<&'a str> {
        let infos = self.glyphs.glyph_infos();
        loop {
            let mut missing = None;
            while self.cursor < infos.len() {
                let start = self.cursor;
                let cluster = infos[start].cluster;
                let mut end = start + 1;
                while end < infos.len() && infos[end].cluster == cluster { end += 1; }
                if infos[start..end].iter().any(|g| g.glyph_id == 0) {
                    missing.get_or_insert(start);
                } else if missing.is_some() {
                    break;
                } else {
                    for p in &self.glyphs.glyph_positions()[start..end] { *width += p.x_advance as f32 / em * size; }
                }
                self.cursor = end;
            }
            let start = missing?;
            let (lo, hi) = if infos[0].cluster > infos.last().unwrap().cluster {
                (infos[self.cursor - 1].cluster as usize, start.checked_sub(1).map(|i| infos[i].cluster as usize))
            } else {
                (infos[start].cluster as usize, infos.get(self.cursor).map(|g| g.cluster as usize))
            };
            let hi = hi.unwrap_or(self.text.len());
            if lo < hi {
                if let Some(sub) = self.text.get(lo..hi) {
                    return Some(sub);
                }
            }
            // Invalid or non-monotonic cluster range from an untrusted font: keep .notdef advance without panicking.
            *missing_flag = true;
            for p in &self.glyphs.glyph_positions()[start..self.cursor] { *width += p.x_advance as f32 / em * size; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MakepadTextMeasurer, WebResourceStore};
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use wt::{FontSpec, TextMeasurer};

    fn fixture(path: &str) -> Arc<[u8]> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(path))
            .expect("workspace font fixture").into()
    }

    fn face(data: Arc<[u8]>) -> FontFaceBytes {
        FontFaceBytes { data, face_index: 0, weight: 400, italic: false, family_lower: "fixture".into() }
    }

    fn test_catalog() -> Arc<FontCatalog> {
        let face = face(fixture("resources/IBMPlexSans-Text.ttf"));
        FontCatalog::new(std::array::from_fn(|_| face.clone()))
    }

    #[test]
    fn font_catalog_and_site_measurer_are_send_sync() {
        fn _assert_send<T: Send>() {}
        fn _assert_sync<T: Send + Sync>() {}
        _assert_send::<SiteTextMeasurer>();
        _assert_sync::<FontCatalog>();
        let catalog = test_catalog();
        let calls = Arc::new(AtomicU64::new(0));
        let barrier = std::sync::Barrier::new(4);
        catalog.set_lookup_hook(Arc::new({
            let calls = calls.clone();
            move |_, _, _| { calls.fetch_add(1, Ordering::Relaxed); }
        }));
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..4).map(|i| {
                let (catalog, barrier) = (&catalog, &barrier);
                s.spawn(move || {
                let mut site = SiteTextMeasurer::new(catalog.clone());
                let font = FontSpec { families: vec!["Shared".into()], ..Default::default() };
                barrier.wait();
                let width = site.measure_width(&font, "AVATAR");
                barrier.wait();
                if i == 0 { catalog.register_system_family("Shared", false, false, None); }
                barrier.wait();
                assert!(width > 0.0);
                for i in 0..64 {
                    let spec = FontSpec { size_px: (12 + i % 4) as f32, ..font.clone() };
                    assert!((site.measure_width(&spec, "AVATAR") - width * spec.size_px / font.size_px).abs() < 0.01);
                    assert!(site.font_metrics(&spec).ascent > 0.0);
                }
                width
                })
            }).collect();
            let widths: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            assert!(widths.windows(2).all(|pair| pair[0] == pair[1]));
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    fn parity(site: &mut SiteTextMeasurer, reference: &mut MakepadTextMeasurer<'_>, spec: &FontSpec, text: &str) {
        let a = site.measure_width(spec, text);
        let b = reference.measure_width(spec, text);
        assert!(b > 0.0 && (a-b).abs() <= 0.05, "{spec:?} {text:?} width: site {a}, draw {b}");
        let a = site.font_metrics(spec);
        let b = reference.font_metrics(spec);
        assert!((a.ascent-b.ascent).abs() <= 0.01 && (a.descent-b.descent).abs() <= 0.01 &&
            (a.line_height-b.line_height).abs() <= 0.01, "{spec:?} metrics: site {a:?}, draw {b:?}");
    }

    #[test]
    fn site_measurer_matches_makepad_text_measurer_parity() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
            let mut fonts = WebFonts::new(&mut cx);
            let catalog = FontCatalog::from_web_fonts(&mut cx, &fonts);
            assert!(catalog.bundled.iter().all(|f| parse(&f.data, f.face_index).is_some()));
            assert_eq!(catalog.fallback_faces().len(), LAZY_FONT_FALLBACKS.len());
            let mut site = SiteTextMeasurer::new(catalog);
            let mut store = WebResourceStore::new();
            for (id, (name, path, min, max)) in [
                ("Anton", "sheets/resources/Anton-Regular.ttf", 400, 400),
                ("Lexend", "sheets/resources/LexendZetta-Variable.ttf", 100, 900),
                ("RobotoFlex", "resources/RobotoFlex.ttf", 100, 1000),
                ("Math", "resources/NewCMMath-Regular.otf", 400, 400),
                ("Hebrew fallback", "resources/LiberationMono-Regular.ttf", 400, 400),
            ].into_iter().enumerate() {
                let bytes = fixture(path);
                store.put_font(&mut cx, id as u64 + 1, name, min, max, false, vec![], &bytes).unwrap();
                site.put_web_font_with_range(name.into(), min, max, false, bytes);
            }
            let mut reference = MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store);
            for size_px in [12.0, 16.0, 24.0] {
                for (family, weight, italic) in [
                    ("sans-serif", 400, false), ("sans-serif", 700, false), ("sans-serif", 400, true),
                    ("sans-serif", 700, true), ("monospace", 400, false), ("Anton", 400, false),
                    ("Lexend", 200, false), ("Lexend", 400, false), ("Lexend", 800, false),
                    ("RobotoFlex", 200, false), ("RobotoFlex", 800, false), ("Math", 400, false),
                ] {
                    let spec = FontSpec { families: vec![family.into()], size_px, weight, italic, ..Default::default() };
                    for text in ["Hello world", "AVATAR", "WAVE", "office To", "short\na longer row"] {
                        parity(&mut site, &mut reference, &spec, text);
                    }
                }
            }
            let mixed = FontSpec { families: vec!["Anton".into(), "Hebrew fallback".into()], ..Default::default() };
            parity(&mut site, &mut reference, &mixed, "א office AVATAR");
            for text in ["日本語テスト", "中文", "🚀🔥😀", "A中🚀V", "🇳🇱", "❄️"] {
                parity(&mut site, &mut reference, &FontSpec::default(), text);
            }
            for (letter_spacing, word_spacing) in [(2.5, 0.0), (0.0, 6.0), (2.5, 6.0)] {
                let spec = FontSpec { letter_spacing, word_spacing, ..Default::default() };
                for text in ["office To\u{a0}WAVE", "A\nAV"] { parity(&mut site, &mut reference, &spec, text); }
            }
        });
    }

    #[test]
    fn site_measurer_web_font_and_generation_invalidation() {
        let catalog = test_catalog();
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let spec = FontSpec { families: vec![" 'Brand' ".into()], ..Default::default() };
        let calls = Arc::new(AtomicU64::new(0));
        let baseline = site.measure_width(&spec, "Office");
        catalog.set_lookup_hook(Arc::new({
            let calls = calls.clone();
            move |family, weight, italic| {
                assert_eq!((family, weight, italic), ("brand", 400, false));
                calls.fetch_add(1, Ordering::Relaxed);
            }
        }));
        assert!(catalog.lookup_system_family("BrAnD", 450, false).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 1, "one request per pending bucket");
        site.font_metrics(&spec);
        assert_eq!((site.width_entries, site.metrics_cache.len()), (0, 0));
        catalog.register_system_family("brand", false, false, None);
        assert!(catalog.lookup_system_family("Brand", 400, false).unwrap().is_empty());
        assert!(site.catalog_generation_changed() && site.sync_generation() && !site.sync_generation());
        assert_eq!(site.measure_width(&spec, "Office"), baseline);
        assert_eq!(site.width_entries, 1);
        site.measure_width(&spec, "\u{10ffff}");
        assert_eq!(site.width_entries, 1, "a missing non-ASCII glyph is retried");
        let anton = fixture("sheets/resources/Anton-Regular.ttf");
        catalog.register_system_family("BRAND", false, false, Some(vec![face(anton)]));
        assert!(site.catalog_generation_changed());
        let installed = site.measure_width(&spec, "Office");
        assert!((installed - baseline).abs() > 1.0, "registered face invalidates warm width");
        let other_site = &mut SiteTextMeasurer::new(catalog);
        site.put_web_font("brand".into(), 400, false, fixture("sheets/resources/LexendZetta-Variable.ttf"));
        assert!((site.measure_width(&spec, "Office") - installed).abs() > 1.0);
        assert_eq!(other_site.measure_width(&spec, "Office"), installed, "document fonts are isolated");
        site.clear_web_fonts();
        assert_eq!(site.measure_width(&spec, "Office"), installed);
    }

    #[test]
    fn site_measurer_handles_corrupt_font_bytes_without_panic() {
        let catalog = test_catalog();
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let valid = &catalog.bundled[0].data;
        let short = Arc::<[u8]>::from(&valid[..32]);
        let spec = FontSpec { families: vec!["broken".into()], ..Default::default() };
        let baseline = site.measure_width(&FontSpec::default(), "A");
        catalog.register_system_family("broken", false, false, Some(vec![face(short.clone())]));
        site.put_web_font("broken".into(), 400, false, Arc::from(&b"bad"[..]));
        assert_eq!(site.measure_width(&spec, "A"), baseline);
        assert_eq!(site.font_metrics(&spec), site.font_metrics(&FontSpec::default()));
        let mut site = SiteTextMeasurer::new(FontCatalog::new(std::array::from_fn(|_| face(short.clone()))));
        assert_eq!(site.measure_width(&spec, "A"), 0.0);
        assert_eq!(site.font_metrics(&spec).line_height, spec.size_px * 1.2);
        for size_px in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let metrics = site.font_metrics(&FontSpec { size_px, ..spec.clone() });
            assert_eq!((metrics.ascent, metrics.descent, metrics.line_height), (0.0, 0.0, 0.0));
        }
    }

    #[test]
    fn rtl_run_splitting_handles_multibyte_arabic_and_mixed_bidi() {
        fn split_runs(text: &str) -> Vec<(&str, Direction)> {
            let mut runs = Vec::new();
            let mut pos = 0;
            while pos < text.len() {
                let (run, dir) = next_bidi_run(&text[pos..]);
                runs.push((run, dir));
                pos += run.len();
            }
            runs
        }

        assert_eq!(split_runs("العربية"), vec![("العربية", Direction::RightToLeft)]);
        assert_eq!(
            split_runs("العربية (Arabic) 123 עברית"),
            vec![
                ("العربية", Direction::RightToLeft),
                (" (Arabic) 123 ", Direction::LeftToRight),
                ("עברית", Direction::RightToLeft),
            ]
        );
        assert_eq!(
            split_runs("العربية 123 עברית!"),
            vec![
                ("العربية 123 עברית", Direction::RightToLeft),
                ("!", Direction::LeftToRight),
            ]
        );
        assert_eq!(
            split_runs("abc العربية def"),
            vec![
                ("abc ", Direction::LeftToRight),
                ("العربية", Direction::RightToLeft),
                (" def", Direction::LeftToRight),
            ]
        );

        let mut site = SiteTextMeasurer::new(test_catalog());
        let spec = FontSpec::default();
        for text in ["العربية", "العربية (Arabic) 123 עברית", "العربية 123 עברית!", "abc العربية def"] {
            let width = site.measure_width(&spec, text);
            assert!(width.is_finite() && width >= 0.0, "unexpected width {width} for {text:?}");
        }
    }
}
