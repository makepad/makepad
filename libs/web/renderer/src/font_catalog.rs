#![forbid(unsafe_code)]
//! The UI process' fonts for web content. A [`FontCatalog`] keeps a `makepad_web_paint`
//! shaper catalog in step with the UI's fonts: the bundled faces, draw's script fallbacks and
//! the installed families sites ask for. A site thread measures with a [`SiteTextMeasurer`],
//! paint's measurer over that catalog: the code a site process shapes with, so both name the
//! same faces, fall back in the same order and drop their caches at the same generation.
//! Only catalog construction and the installed-face loader use the UI context.
use crate::image_store::font_dedup::WebFontBytes;
use crate::{wt, WebFonts};
use makepad_web_paint::shaper_catalog::{family_name, LookupHook, OnDemandFace, ScriptFace, ShaperCatalog};
use makepad_widgets::makepad_draw::text::{font::{Font, FontId}, font_family::FontFamilyId, font_files, fonts::Fonts, system_fonts};
use makepad_widgets::makepad_platform::{font_policy::{LazyFontFamily, LAZY_FONT_FALLBACKS}, script::res::crate_resource_abs_path, thread::SignalToUI, HostBuf};
use makepad_widgets::Cx;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock, RwLock};
use std::task::Poll;
use ttf_parser::{Face, GlyphId, Tag};

pub use makepad_web_paint::shaper_catalog::{face_id, FallbackOrder, FontFaceBytes, FontLookupRequest};

// The glyph runs `text_measurer` fills from draw's shaping. Paint shapes into the layout
// crate's build of this module without exporting it, and the renderer has no layout
// dependency of its own.
#[path = "../../layout/src/shaping.rs"]
pub mod shaping;

pub(crate) fn glyph_paint(face: &Face<'_>, id: u16) -> shaping::GlyphPaint {
    use shaping::GlyphPaint;
    let id = GlyphId(id);
    if face.is_color_glyph(id) {
        return match face.raw_face().table(Tag::from_bytes(b"COLR")).and_then(|bytes| bytes.get(..2)) {
            Some([0, 1]) => GlyphPaint::ColrV1,
            _ => GlyphPaint::ColrV0,
        };
    }
    if face.glyph_raster_image(id, u16::MAX).is_some_and(|img| img.format == ttf_parser::RasterImageFormat::PNG) {
        GlyphPaint::Bitmap
    } else {
        GlyphPaint::Outline
    }
}

fn face_from_draw(font: &Font, family: &str) -> FontFaceBytes {
    let (weight, italic) = font.with_ttf_parser_face(|face|
        (face.weight().to_number(), face.is_italic() || face.is_oblique()));
    FontFaceBytes { data: font.data().clone(), face_index: font.face().index(),
        weight, italic, family_lower: family.into() }
}

type FamilyKey = (String, bool, bool);
type ChangeHook = Arc<dyn Fn() + Send + Sync>;

/// One generation of the catalog, read at once: what a host hands its site processes.
#[derive(Clone, Debug)]
pub struct FontCatalogSnapshot {
    pub generation: u64,
    /// CSS order: regular, bold, italic, bold italic, monospace.
    pub bundled: [FontFaceBytes; 5],
    /// Script fallbacks behind the regular and the bold bundled family, with their variation
    /// coordinates.
    pub script: [Vec<(FontFaceBytes, Arc<[(u32, f32)]>)>; 2],
    pub fallbacks: Arc<[FontFaceBytes]>,
    /// Which of `script` and `fallbacks` a style tries first behind its bundled face.
    pub fallback_order: FallbackOrder,
    /// Settled system families by lowercase name, bold and italic, in name order. An empty
    /// list: the family is not installed.
    pub families: Vec<((String, bool, bool), Arc<[FontFaceBytes]>)>,
}

#[derive(Clone)]
struct ScriptFallback {
    id: FontId,
    face: ScriptFace,
}

/// What the catalog gave its shaper: the script faces under draw's ids, to tell which of
/// draw's changes are new, and the settled families, which the shaper does not list.
#[derive(Default)]
struct Given {
    draw_generation: Option<u64>,
    script: [Arc<[ScriptFallback]>; 2],
    settled: HashMap<FamilyKey, Arc<[FontFaceBytes]>>,
}

/// A fallback face's file, unread until a page needs one of its glyphs: MakepadOS inflates and
/// hashes a file whole to open it.
struct FallbackFile {
    path: String,
    len: u64,
    opened: OnceLock<Option<HostBuf>>,
}

impl FallbackFile {
    /// The resource at `path`: its file, or its bytes where they are not a file of their own.
    fn find(cx: &Cx, path: String) -> Option<Self> {
        if let Ok(file) = std::fs::metadata(&path) {
            return file.is_file().then(|| Self { path, len: file.len(), opened: OnceLock::new() });
        }
        let bytes = cx.get_resource_font_bytes_by_path(&path)?;
        Some(Self { path, len: bytes.as_slice().len() as u64, opened: Some(bytes).into() })
    }

    fn bytes(&self) -> Option<&HostBuf> {
        self.opened.get_or_init(|| font_files::open(&self.path).ok()).as_ref()
    }

    /// Whether `data`, which its caller holds, is this file. Reads nothing: the file's open copy
    /// is shared, so a copy of `data` is at hand.
    fn holds(&self, data: &HostBuf) -> bool {
        if self.len != data.as_slice().len() as u64 { return false; }
        let open = self.opened.get().cloned().flatten().or_else(|| font_files::opened(&self.path));
        open.is_some_and(|file| file.ptr_eq(data) || file.as_slice() == data.as_slice())
    }
}

pub struct FontCatalog {
    shaper: Arc<ShaperCatalog>,
    fallback_order: FallbackOrder,
    given: RwLock<Given>,
    web_fonts: WebFontBytes,
    draw_families: Option<[FontFamilyId; 2]>,
    /// The fallback faces' files: draw's own copies of them are no script faces.
    fallback_files: Vec<Arc<FallbackFile>>,
    changed: RwLock<Option<ChangeHook>>,
}

impl FontCatalog {
    /// Bundled faces in CSS order: regular, bold, italic, bold italic, monospace.
    pub fn new(bundled: [FontFaceBytes; 5]) -> Arc<Self> {
        Self::over(bundled, FallbackOrder::BundledFirst, None, Vec::new())
    }

    fn over(bundled: [FontFaceBytes; 5], fallback_order: FallbackOrder, draw_families: Option<[FontFamilyId; 2]>,
        fallback_files: Vec<Arc<FallbackFile>>) -> Arc<Self> {
        Arc::new(Self { shaper: ShaperCatalog::new(bundled, fallback_order), fallback_order, given: RwLock::default(),
            web_fonts: WebFontBytes::default(), draw_families, fallback_files, changed: RwLock::default() })
    }

    /// The catalog sites shape with. Its faces change through this catalog alone, which
    /// announces every change and keeps [`snapshot`](Self::snapshot) in step.
    pub fn shaper(&self) -> &Arc<ShaperCatalog> { &self.shaper }

    /// `bytes` of a web font file as the one copy every site that loaded an equal file holds;
    /// the catalog itself keeps none alive.
    pub fn intern_web_font_bytes(&self, bytes: &[u8]) -> Arc<[u8]> { self.web_fonts.intern(bytes) }

    /// Forgets the web font files no site holds any more.
    pub fn prune_web_fonts(&self) { self.web_fonts.prune() }

    pub fn from_web_fonts(cx: &mut Cx, fonts: &WebFonts) -> Arc<Self> {
        let styles = fonts.bundled_styles();
        let bundled = std::array::from_fn(|i| {
            let name = if i == 4 { "monospace" } else { "sans-serif" };
            let style = styles[i];
            style.ensure_fonts_loaded(cx);
            let family = cx.get_global::<Rc<RefCell<Fonts>>>().borrow_mut()
                .get_or_load_font_family(style.font_family_id());
            family.fonts().first().map_or_else(|| FontFaceBytes::empty(name), |font| face_from_draw(font, name))
        });
        let order = if cx.font_set().prefers_system_fonts() { FallbackOrder::SystemFirst } else { FallbackOrder::BundledFirst };
        let (files, faces): (Vec<_>, Vec<_>) = LAZY_FONT_FALLBACKS.iter().filter_map(|fallback| {
            let asset = fallback.asset;
            let path = cx.with_vm(|vm| crate_resource_abs_path(vm, asset.resource_path))?;
            let file = Arc::new(FallbackFile::find(cx, path)?);
            let unread = file.clone();
            let load = move || Some(FontFaceBytes { data: unread.bytes()?.clone(), face_index: 0,
                weight: asset.weight as u16, italic: false, family_lower: asset.id.into() });
            let (color, draws): (_, fn(char) -> bool) = match fallback.family {
                LazyFontFamily::Cjk => (false, |ch| LazyFontFamily::Cjk.contains(ch)),
                LazyFontFamily::Emoji => (true, |ch| LazyFontFamily::Emoji.contains(ch)),
            };
            Some((file, OnDemandFace::new(color, draws, Box::new(load))))
        }).unzip();
        let catalog = Self::over(bundled, order, Some([styles[0].font_family_id(), styles[1].font_family_id()]), files);
        catalog.shaper.set_on_demand_fallbacks(faces);
        if !system_fonts::has_system_fonts() { catalog.shaper.set_no_system_fonts(); }
        // The wake finds the new generation in `sync_from_cx`'s caller, as for a system font.
        let arrived = Arc::downgrade(&catalog);
        catalog.shaper.set_arrival_hook(Arc::new(move || {
            if let Some(catalog) = arrived.upgrade() { catalog.changed(); }
            SignalToUI::set_ui_signal();
        }));
        catalog.sync_script_faces(cx);
        catalog
    }

    pub fn generation(&self) -> u64 { self.shaper.generation() }

    /// The faces of the current generation. Every change holds the lock taken here while it
    /// reaches the shaper, so the generation and the faces agree.
    pub fn snapshot(&self) -> FontCatalogSnapshot {
        let given = self.given.read().unwrap();
        let mut families: Vec<_> = given.settled.iter().map(|(key, faces)| (key.clone(), faces.clone())).collect();
        families.sort_by(|a, b| a.0.cmp(&b.0));
        FontCatalogSnapshot {
            generation: self.generation(),
            bundled: self.shaper.bundled_faces().clone(),
            script: given.script.each_ref().map(|faces| faces.iter().map(|f| (f.face.face.clone(), f.face.settings.clone())).collect()),
            fallbacks: self.shaper.fallback_faces(),
            fallback_order: self.fallback_order,
            families,
        }
    }

    /// `hook` runs after every generation change, outside the catalog's locks.
    pub fn set_change_hook(&self, hook: ChangeHook) { *self.changed.write().unwrap() = Some(hook); }

    fn changed(&self) {
        let hook = self.changed.read().unwrap().clone();
        if let Some(hook) = hook { hook(); }
    }

    pub fn set_fallback_faces(&self, faces: Vec<FontFaceBytes>) {
        let given = self.given.write().unwrap();
        self.shaper.set_fallback_faces(faces);
        drop(given);
        self.changed();
    }

    /// See [`ShaperCatalog::fallback_faces`]: this reads the faces still unread.
    pub fn fallback_faces(&self) -> Arc<[FontFaceBytes]> { self.shaper.fallback_faces() }

    pub fn register_system_family(&self, family: &str, bold: bool, italic: bool, faces: Option<Vec<FontFaceBytes>>) {
        let key = (family_name(family).to_lowercase(), bold, italic);
        let faces = faces.unwrap_or_default();
        let mut given = self.given.write().unwrap();
        given.settled.insert(key, faces.as_slice().into());
        self.shaper.register_system_family(family, bold, italic, Some(faces));
        drop(given);
        self.changed();
    }

    /// The hook queues a request. It runs outside the locks, so it may register an immediate answer.
    pub fn set_lookup_hook(&self, hook: LookupHook) { self.shaper.set_lookup_hook(hook) }

    /// An empty slice means the family is known to be unavailable. None means it is pending.
    pub fn lookup_system_family(&self, family: &str, weight: u16, italic: bool) -> Option<Arc<[FontFaceBytes]>> {
        self.shaper.lookup_system_family(family, weight, italic)
    }

    /// Draw's asynchronous script lookup installs faces on every family, ordered
    /// by the primary face's weight. Mirror the two orders after the lookup lands.
    fn sync_script_faces(&self, cx: &mut Cx) {
        let Some(ids) = self.draw_families else { return };
        let generation = WebFonts::generation(cx);
        let old = {
            let given = self.given.read().unwrap();
            if given.draw_generation == Some(generation) { return; }
            given.script.clone()
        };
        let fonts = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
        let mut known: HashMap<_, _> = old.iter().flat_map(|faces| faces.iter().map(|f| (f.id, f.clone()))).collect();
        let script = ids.map(|id| {
            let mut fonts = fonts.borrow_mut();
            if !fonts.is_font_family_known(id) { return Arc::<[ScriptFallback]>::default() }
            let family = fonts.get_or_load_font_family(id);
            drop(fonts);
            family.fonts().iter().skip(1).filter_map(|font| {
                if let Some(face) = known.get(&font.id()) { return Some(face.clone()) }
                let data = font.data();
                if self.fallback_files.iter().any(|file| file.holds(data)) { return None }
                let entry = ScriptFallback { id: font.id(), face: ScriptFace { face: face_from_draw(font, ""),
                    settings: font.variation_coords().into() } };
                known.insert(entry.id, entry.clone());
                Some(entry)
            }).collect()
        });
        let mut given = self.given.write().unwrap();
        given.draw_generation = Some(generation);
        if script.iter().zip(&old).any(|(a, b)| a.iter().map(|f| f.id).ne(b.iter().map(|f| f.id))) {
            // Faces draw renamed without changing their bytes shape as before: the shaper
            // keeps its generation then.
            let before = self.shaper.generation();
            self.shaper.set_script_faces(script.each_ref().map(|faces| faces.iter().map(|f| f.face.clone()).collect()));
            given.script = script;
            let moved = self.shaper.generation() != before;
            drop(given);
            if moved { self.changed(); }
        }
    }

    /// Starts or collects the UI's usual asynchronous installed-font lookup for pending requests.
    /// Hosts supplying bytes themselves can call register_system_family directly.
    pub fn sync_from_cx(&self, cx: &mut Cx) {
        self.sync_script_faces(cx);
        for req in self.shaper.pending_lookups() {
            let Poll::Ready(font) = WebFonts::resolved_system_face(cx, req.family.clone(), req.weight, req.italic)
                else { continue };
            let faces: Vec<_> = font.iter().map(|f| face_from_draw(f, &req.family)).collect();
            let mut given = self.given.write().unwrap();
            if self.shaper.settle_system_family(&req, faces.clone()) {
                given.settled.insert((req.family, req.weight >= 600, req.italic), faces.into());
                drop(given);
                self.changed();
            }
        }
    }
}

/// A site's text measurer over the UI's catalog: paint's shaper with this site's own shaping
/// plans, document fonts and layout caches.
pub struct SiteTextMeasurer {
    site: makepad_web_paint::SiteTextMeasurer,
    catalog: Arc<FontCatalog>,
}

impl SiteTextMeasurer {
    pub fn new(catalog: Arc<FontCatalog>) -> Self {
        Self { site: makepad_web_paint::SiteTextMeasurer::new(catalog.shaper.clone()), catalog }
    }

    pub fn catalog(&self) -> &Arc<FontCatalog> { &self.catalog }

    /// See [`FontCatalog::intern_web_font_bytes`].
    pub fn intern_web_font_bytes(&self, bytes: &[u8]) -> Arc<[u8]> { self.catalog.intern_web_font_bytes(bytes) }

    /// See [`FontCatalog::prune_web_fonts`].
    pub fn prune_web_fonts(&self) { self.catalog.prune_web_fonts() }
}

impl std::ops::Deref for SiteTextMeasurer {
    type Target = makepad_web_paint::SiteTextMeasurer;
    fn deref(&self) -> &Self::Target { &self.site }
}

impl std::ops::DerefMut for SiteTextMeasurer {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.site }
}

impl wt::TextMeasurer for SiteTextMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { self.site.font_metrics(font) }
    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 { self.site.measure_width(font, text) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MakepadTextMeasurer, WebResourceStore};
    use makepad_widgets::makepad_platform::font_policy;
    use makepad_widgets::CxOsApi;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use std::sync::atomic::{AtomicU64, Ordering};
    use wt::{FontSpec, TextMeasurer};

    fn fixture(path: &str) -> Arc<[u8]> {
        std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets").join(path))
            .expect("workspace font fixture").into()
    }

    fn face(data: Arc<[u8]>) -> FontFaceBytes {
        FontFaceBytes { data: data.into(), face_index: 0, weight: 400, italic: false, family_lower: "fixture".into() }
    }

    fn test_catalog() -> Arc<FontCatalog> {
        let face = face(fixture("resources/IBMPlexSans-Text.ttf"));
        FontCatalog::new(std::array::from_fn(|_| face.clone()))
    }

    /// A face the shaper takes: one with a usable em and at least one glyph.
    fn parse(data: &[u8], index: u32) -> Option<Face<'_>> {
        let face = Face::parse(data, index).ok()?;
        ((16..=16384).contains(&face.units_per_em()) && face.number_of_glyphs() > 0).then_some(face)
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
                let font = FontSpec { families: FontSpec::families_from_strs(&["Shared"]), ..Default::default() };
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
            assert!(catalog.snapshot().bundled.iter().all(|f| parse(&f.data, f.face_index).is_some()));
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
                    let spec = FontSpec { families: FontSpec::families_from_strs(&[family]), size_px, weight, italic, ..Default::default() };
                    for text in ["Hello world", "AVATAR", "WAVE", "office To", "short\na longer row"] {
                        parity(&mut site, &mut reference, &spec, text);
                    }
                }
            }
            let mixed = FontSpec { families: FontSpec::families_from_strs(&["Anton", "Hebrew fallback"]), ..Default::default() };
            parity(&mut site, &mut reference, &mixed, "א office AVATAR");
            for text in ["日本語テスト", "中文", "🚀🔥😀", "A中🚀V", "🇳🇱", "❄️"] {
                parity(&mut site, &mut reference, &FontSpec::default(), text);
            }
            for (letter_spacing, word_spacing) in [(2.5, 0.0), (0.0, 6.0), (2.5, 6.0)] {
                let spec = FontSpec { letter_spacing, word_spacing, ..Default::default() };
                for text in ["office To\u{a0}WAVE", "A\nAV"] { parity(&mut site, &mut reference, &spec, text); }
            }
            // The test `Cx` is shared: its faces must not stay leased for the tests that follow.
            store.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn a_fallback_file_stays_closed_until_a_glyph_needs_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.init_cx_os();
        cx.with_vm(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
        let fonts = WebFonts::new(&mut cx);
        let catalog = FontCatalog::from_web_fonts(&mut cx, &fonts);
        let opened = || catalog.fallback_files.iter().map(|file| file.opened.get().is_some()).collect::<Vec<_>>();
        assert!(LAZY_FONT_FALLBACKS.iter().map(|f| f.family).eq([LazyFontFamily::Cjk, LazyFontFamily::Emoji]));
        assert!(catalog.fallback_files.iter().all(|file| file.len > 1 << 20));
        catalog.sync_from_cx(&mut cx);
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let spec = FontSpec::default();
        assert!(site.measure_width(&spec, "Hello caf\u{e9}, 0123") > 0.0);
        assert_eq!(opened(), [false, false], "covered text opens no file");
        assert!(site.shape_text(&spec, "\u{0641}\u{0627}").missing);
        assert_eq!(opened(), [false, false], "nor does text neither face draws");
        // A file slower than the text waits for brings a new generation, which draws it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        for (text, expected) in [("中文", [true, false]), ("🚀", [true, true])] {
            while site.shape_text(&spec, text).missing { assert!(std::time::Instant::now() < deadline, "{text}"); std::thread::yield_now(); }
            assert_eq!(opened(), expected, "{text}");
        }
        assert!(catalog.fallback_files.iter().all(|file| file.holds(file.bytes().unwrap())
            && file.holds(&HostBuf::from_vec(file.bytes().unwrap().as_slice().to_vec())) && !file.holds(&HostBuf::from_vec(b"other".to_vec()))));
    }

    #[test]
    fn subset_face_filters_the_cmap_before_shaping_and_isolates_instances() {
        let catalog = test_catalog();
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let mut other = SiteTextMeasurer::new(catalog);
        let spec = FontSpec::with_families(&["Subset"]);
        let text = "ABBA";
        let bytes = fixture("resources/RobotoFlex.ttf");
        let axes = [(u32::from_be_bytes(*b"wdth"), 50.0), (u32::from_be_bytes(*b"wght"), 650.0)];
        site.put_web_font_face("Subset".into(), 100, 900, false, bytes.clone(),
            Arc::from([(65, 65)]), Arc::from(axes));
        let shaped = site.shape_text(&spec, text);
        assert!(Arc::ptr_eq(&shaped, &site.shape_text(&spec, text)));
        assert_eq!(site.measure_width(&spec, text), shaped.width);
        assert_eq!(shaped.runs.len(), 3);
        assert!(shaped.runs[0].face.variations.contains(&axes[0]));
        assert!(shaped.runs[0].face.variations.contains(&axes[1]));
        assert_eq!(shaped.runs[0].face.id, face_id(&bytes));
        assert_eq!(shaped.runs[0].face, shaped.runs[2].face);
        assert_ne!(shaped.runs[0].face.id, shaped.runs[1].face.id);
        assert_eq!(other.shape_text(&spec, text).runs[0].face.id, shaped.runs[1].face.id);
        site.clear_web_fonts();
        let cleared = site.shape_text(&spec, text);
        assert_ne!(shaped.font_generation_id, cleared.font_generation_id);
        assert_eq!(cleared.runs.len(), 1);
        assert_eq!(shaped.runs.len(), 3, "the old result remains immutable");
    }

    /// The workspace contains no Arabic or Devanagari face. Map a small set of
    /// codepoints onto distinct fixture outlines, including the Arabic joining
    /// forms, so parity cannot pass by comparing two missing-glyph runs.
    fn script_fixture() -> Arc<[u8]> {
        let mut bytes = fixture("resources/IBMPlexSans-Text.ttf").to_vec();
        let maps = [(0x628u32, 0x628u32, 40u32), (0x915, 0x917, 50), (0xfe8f, 0xfe92, 60)];
        let offset = bytes.len().next_multiple_of(4);
        bytes.resize(offset, 0);
        let mut cmap: Vec<_> = [0u16, 1, 3, 10, 0, 12, 12, 0].into_iter().flat_map(u16::to_be_bytes).collect();
        for word in [16 + maps.len() as u32 * 12, 0, maps.len() as u32] {
            cmap.extend(word.to_be_bytes());
        }
        for (start, end, id) in maps {
            for word in [start, end, id] { cmap.extend(word.to_be_bytes()); }
        }
        let count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
        let record = bytes[12..12 + count * 16].chunks_exact_mut(16).find(|r| &r[..4] == b"cmap").unwrap();
        record[8..12].copy_from_slice(&(offset as u32).to_be_bytes());
        record[12..].copy_from_slice(&(cmap.len() as u32).to_be_bytes());
        bytes.extend(cmap);
        bytes.into()
    }

    #[test]
    fn site_and_draw_text_agree_on_positioned_glyphs_and_bounds() {
        // The ink of glyph `id` with its origin at (`x`, `y`).
        fn bounds(face: &Face<'_>, (id, x, y): (u16, f32, f32), size: f32) -> [f32; 4] {
            let id = GlyphId(id);
            if let Some(b) = face.glyph_bounding_box(id) {
                let s = size / f32::from(face.units_per_em());
                return [x + s * f32::from(b.x_min), y - s * f32::from(b.y_max),
                    x + s * f32::from(b.x_max), y - s * f32::from(b.y_min)];
            }
            let image = face.glyph_raster_image(id, u16::MAX).expect("glyph with visible ink");
            let s = size / f32::from(image.pixels_per_em);
            let x = x + f32::from(image.x) * s;
            let y = y - f32::from(image.y) * s;
            [x, y, x + f32::from(image.width) * s, y + f32::from(image.height) * s]
        }
        on_test_cx(|| {
            let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
            let mut fonts = WebFonts::new(&mut cx);
            let catalog = FontCatalog::from_web_fonts(&mut cx, &fonts);
            // Read before the text: no width depends on how fast the files open.
            assert_eq!(catalog.fallback_faces().len(), LAZY_FONT_FALLBACKS.len());
            let mut site = SiteTextMeasurer::new(catalog);
            let mut store = WebResourceStore::new();
            for (id, (name, data, min, max)) in [
                ("ScriptFixture", script_fixture(), 400, 400),
                ("HebrewFixture", fixture("resources/LiberationMono-Regular.ttf"), 400, 400),
                ("VariableFixture", fixture("resources/RobotoFlex.ttf"), 100, 1000),
            ].into_iter().enumerate() {
                store.put_font(&mut cx, id as u64, name, min, max, false, vec![], &data).unwrap();
                site.put_web_font_with_range(name.into(), min, max, false, data);
            }
            let mut runs_shaped = 0;
            let mut max_delta_px = 0.0_f32;
            for (name, text, weight) in [
                ("ScriptFixture", "ببب", 400), ("HebrewFixture", "שלום", 400),
                ("ScriptFixture", "कखग", 400), ("sans-serif", "中文", 400),
                ("sans-serif", "😀", 400), ("VariableFixture", "Wave", 750),
            ] {
                let spec = FontSpec { weight, size_px: 24.0, ..FontSpec::with_families(&[name]) };
                let layout = site.shape_text(&spec, text);
                let renderer = fonts.shape_text(&mut cx, &spec, text, Some(&store));
                let draw = fonts.layout_with(&mut cx, &spec, text, &store);
                let row = &draw.rows[0];
                assert!(!layout.missing && !renderer.missing && !layout.glyphs.is_empty(), "{text}: {layout:?} vs {renderer:?}");
                assert_eq!(layout.glyphs.len(), renderer.glyphs.len());
                assert_eq!(layout.runs.len(), renderer.runs.len());
                assert_eq!(layout.width, site.measure_width(&spec, text));
                max_delta_px = max_delta_px.max((layout.width - row.width_in_lpxs).abs());
                for (run, drawn) in layout.runs.iter().zip(&renderer.runs) {
                    assert_eq!((run.face.id, run.rtl, &run.glyphs), (drawn.face.id, drawn.rtl, &drawn.glyphs), "{text}");
                    if name == "VariableFixture" { assert_eq!(run.face.variations, drawn.face.variations); }
                    runs_shaped += 1;
                    // The site names its face by the hash of its file: the bytes draw drew the
                    // run with are that file, read here at the site's index and axes.
                    let data = row.glyphs[run.glyphs.start].font.data().as_slice();
                    assert_eq!(face_id(data), run.face.id, "{text}");
                    let mut parsed = parse(data, run.face.index).unwrap();
                    for &(tag, value) in run.face.variations.iter() { parsed.set_variation(Tag(tag), value); }
                    for i in run.glyphs.clone() {
                        let (a, b) = (&layout.glyphs[i], &renderer.glyphs[i]);
                        // The site's glyphs are the layout crate's build of `shaping` and draw's
                        // this crate's: one enum, compared by its discriminant.
                        assert_eq!((a.id, a.cluster, a.paint as u8), (b.id, b.cluster, b.paint as u8), "{text}");
                        let site_ink = bounds(&parsed, (a.id, a.x, a.y), spec.size_px);
                        let draw_ink = row.glyphs[i].font.with_ttf_parser_face(|face| bounds(face, (b.id, b.x, b.y), spec.size_px));
                        for (l, r) in [(a.advance, b.advance), (a.x, b.x), (a.y, b.y)].into_iter().chain(site_ink.into_iter().zip(draw_ink)) {
                            let delta = (l - r).abs();
                            assert!(delta < 1.0, "{text}: {l} vs {r}");
                            max_delta_px = max_delta_px.max(delta);
                        }
                    }
                }
            }
            assert!(runs_shaped >= 6 && max_delta_px < 1.0);
            eprintln!("runs_shaped={runs_shaped} max_delta_px={max_delta_px}");
            store.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn site_measurer_web_font_and_generation_invalidation() {
        // Whether the site keeps the shape of `text`: a kept shape comes back as one allocation.
        fn kept(site: &mut SiteTextMeasurer, spec: &FontSpec, text: &str) -> bool {
            Arc::ptr_eq(&site.shape_text(spec, text), &site.shape_text(spec, text))
        }
        let catalog = test_catalog();
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let spec = FontSpec { families: FontSpec::families_from_strs(&[" 'Brand' "]), ..Default::default() };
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
        assert!(kept(&mut site, &spec, "Office"), "a pending family leaves the fallback's shape standing");
        catalog.register_system_family("brand", false, false, None);
        assert!(catalog.lookup_system_family("Brand", 400, false).unwrap().is_empty());
        assert!(site.catalog_generation_changed() && site.sync_generation() && !site.sync_generation());
        assert_eq!(site.measure_width(&spec, "Office"), baseline);
        assert!(kept(&mut site, &spec, "Office"));
        assert!(kept(&mut site, &spec, "\u{10ffff}"), "a face that draws it would bring a new generation");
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
    fn snapshots_carry_one_generation_and_changes_are_announced_outside_the_locks() {
        let catalog = test_catalog();
        let changes = Arc::new(AtomicU64::new(0));
        catalog.set_change_hook(Arc::new({
            let (catalog, changes) = (Arc::downgrade(&catalog), changes.clone());
            // The hook may read the catalog at once: no lock is held when it runs.
            move || if let Some(catalog) = catalog.upgrade() {
                assert_eq!(catalog.snapshot().generation, catalog.generation());
                changes.fetch_add(1, Ordering::Relaxed);
            }
        }));
        let anton = face(fixture("sheets/resources/Anton-Regular.ttf"));
        catalog.set_fallback_faces(vec![anton.clone()]);
        catalog.register_system_family("Zeta", true, false, Some(vec![anton.clone()]));
        catalog.register_system_family("alpha", false, false, None);
        assert_eq!(changes.load(Ordering::Relaxed), 3);
        let snapshot = catalog.snapshot();
        assert_eq!((snapshot.generation, snapshot.fallback_order), (3, FallbackOrder::BundledFirst));
        assert_eq!(snapshot.fallbacks.iter().map(|f| face_id(&f.data)).collect::<Vec<_>>(), [face_id(&anton.data)]);
        let keys: Vec<_> = snapshot.families.iter().map(|(key, faces)| (key.clone(), faces.len())).collect();
        assert_eq!(keys, [(("alpha".into(), false, false), 0), (("zeta".into(), true, false), 1)]);
        assert_eq!(face_id(&snapshot.bundled[0].data), face_id(&catalog.snapshot().bundled[0].data), "one id per face file");
        assert_ne!(face_id(&snapshot.bundled[0].data), face_id(&anton.data));
    }

    #[test]
    fn site_measurer_handles_corrupt_font_bytes_without_panic() {
        let catalog = test_catalog();
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let valid = &catalog.snapshot().bundled[0].data;
        let short = Arc::<[u8]>::from(&valid[..32]);
        let spec = FontSpec { families: FontSpec::families_from_strs(&["broken"]), ..Default::default() };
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
    fn site_and_draw_agree_on_emoji_presentation() {
        use makepad_web_paint::shaper_catalog::needs_emoji_presentation as site;
        let draw = font_policy::needs_emoji_presentation;
        let mut emoji = 0;
        let mut utf8 = [0; 4];
        for ch in '\0'..=char::MAX {
            let cluster = &*ch.encode_utf8(&mut utf8);
            assert_eq!(site(cluster), draw(cluster), "U+{:04X}", ch as u32);
            emoji += usize::from(draw(cluster));
        }
        // Unicode 17's Emoji_Presentation, and the two marks that make a cluster emoji alone:
        // the emoji variation selector and the keycap.
        assert_eq!(emoji, 1219 + 2);
        for cluster in ["", "A", "\u{2744}", "\u{2744}\u{fe0f}", "\u{231a}\u{fe0e}", "\u{1f680}\u{fe0e}", "\u{4e2d}\u{fe0f}",
            "\u{261d}\u{1f3fd}", "1\u{20e3}", "\u{1f1f3}\u{1f1f1}", "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", "\u{2764}\u{200d}\u{1f525}"] {
            assert_eq!(site(cluster), draw(cluster), "{cluster:?}");
        }
    }
}
