#![forbid(unsafe_code)]
//! Font faces, family lookup, shaping and text measuring for web content, with no UI context.
//!
//! A [`ShaperCatalog`] holds the font bytes a host shares with its sites: the five bundled
//! faces, the installed families looked up so far, the script and fallback faces behind them,
//! web font files by content, and the font specs it has given ids. Each site owns a
//! [`SiteTextMeasurer`] with its shaping plans, its document's fonts and its layout caches.
//!
//! A face's id comes from its bytes ([`face_id`]), a style's chain of faces is built in one order, and
//! every change to the catalog's faces moves one generation. A host and a site that read the
//! same catalog therefore name the same faces, fall back in the same order and drop their
//! caches at the same generation.
//!
//! Units: a `FontSpec` is in CSS px and a face is shaped in points, 72 to the inch against
//! CSS's 96. A face's descender is negative (OpenType); `FontMetrics::descent` is positive.
//!
//! Cost: a style is resolved once per distinct (families, weight, italic, optical size) and
//! cached; measuring is one shaping pass per distinct (style, size, text), cached per site.

use harfrust::{
    Direction, Feature, FontRef, GlyphBuffer, ShapeOptions, ShapePlan, ShapePlanKey, ShaperData, ShaperInstance,
    UnicodeBuffer, Variation,
};
use makepad_shared_bytes::HostBuf;
use makepad_web_layout::shaping::{self, Generations, GlyphPaint, ResolvedFace, ShapeBackend, ShapedGlyph, ShapedText};
use makepad_web_types::text::FontFamilies;
use makepad_web_types::{spacing_clusters, FontMetrics, FontSpec, InternedFontId, TextMeasurer};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{atomic::{AtomicU64, Ordering}, Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, Weak};
use std::time::{Duration, Instant};
use ttf_parser::{Face, GlyphId, Tag};
use unicode_properties::{EmojiStatus, UnicodeEmoji};

/// CSS px to typographic points.
pub const PT_PER_CSS_PX: f32 = 0.75;

pub const MAX_STYLE_CACHE: usize = 512;
pub const MAX_METRICS_CACHE: usize = 512;

#[derive(Clone, Copy, Default)]
pub struct FnvBuildHasher;

pub struct FnvHasher(u64);

impl BuildHasher for FnvBuildHasher {
    type Hasher = FnvHasher;
    fn build_hasher(&self) -> FnvHasher {
        FnvHasher(0xcbf29ce484222325)
    }
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
}

/// Includes family boundaries as well as each CSS scalar. Equality disambiguates collisions.
pub fn font_hash(font: &FontSpec) -> u64 {
    let mut h = FnvBuildHasher.build_hasher();
    font.families.hash(&mut h);
    font.size_px.to_bits().hash(&mut h);
    font.weight.hash(&mut h);
    font.italic.hash(&mut h);
    font.letter_spacing.to_bits().hash(&mut h);
    font.word_spacing.to_bits().hash(&mut h);
    h.finish()
}

/// What a resolved style depends on: the family list, weight, slant, optical size and the
/// generation of the document's own fonts. A lookup borrows the family list.
pub trait StyleKey {
    fn families(&self) -> &[std::sync::Arc<str>];
    fn weight(&self) -> u16;
    fn italic(&self) -> bool;
    fn opsz_display(&self) -> bool;
    fn res_fonts_gen(&self) -> u64;
}

impl PartialEq for dyn StyleKey + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.res_fonts_gen() == other.res_fonts_gen()
            && self.weight() == other.weight()
            && self.italic() == other.italic()
            && self.opsz_display() == other.opsz_display()
            && self.families() == other.families()
    }
}
impl Eq for dyn StyleKey + '_ {}
impl Hash for dyn StyleKey + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.res_fonts_gen().hash(state);
        self.weight().hash(state);
        self.italic().hash(state);
        self.opsz_display().hash(state);
        self.families().hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedStyleKey {
    families: FontFamilies,
    weight: u16,
    italic: bool,
    opsz_display: bool,
    res_fonts_gen: u64,
}

impl Hash for OwnedStyleKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self as &dyn StyleKey).hash(state);
    }
}

impl StyleKey for OwnedStyleKey {
    fn families(&self) -> &[std::sync::Arc<str>] { &self.families }
    fn weight(&self) -> u16 { self.weight }
    fn italic(&self) -> bool { self.italic }
    fn opsz_display(&self) -> bool { self.opsz_display }
    fn res_fonts_gen(&self) -> u64 { self.res_fonts_gen }
}

impl<'a> std::borrow::Borrow<dyn StyleKey + 'a> for OwnedStyleKey {
    fn borrow(&self) -> &(dyn StyleKey + 'a) { self }
}

pub struct BorrowedStyleKey<'a> {
    families: &'a FontFamilies,
    weight: u16,
    italic: bool,
    opsz_display: bool,
    res_fonts_gen: u64,
}

impl<'a> BorrowedStyleKey<'a> {
    pub fn new(font: &'a FontSpec, res_fonts_gen: u64) -> Self {
        Self { families: &font.families, weight: font.weight, italic: font.italic,
            opsz_display: font.size_px.is_finite() && font.size_px >= 20.0, res_fonts_gen }
    }

    pub fn owned(&self) -> OwnedStyleKey {
        OwnedStyleKey { families: std::sync::Arc::clone(self.families), weight: self.weight, italic: self.italic,
            opsz_display: self.opsz_display, res_fonts_gen: self.res_fonts_gen }
    }
}

impl StyleKey for BorrowedStyleKey<'_> {
    fn families(&self) -> &[std::sync::Arc<str>] { self.families }
    fn weight(&self) -> u16 { self.weight }
    fn italic(&self) -> bool { self.italic }
    fn opsz_display(&self) -> bool { self.opsz_display }
    fn res_fonts_gen(&self) -> u64 { self.res_fonts_gen }
}

pub type ShapeCache<K> = shaping::ShapeCache<K, FnvBuildHasher>;

/// Splits `text` into word-spacing units: contiguous non-space runs `(seg, false)` and individual
/// space separators `(seg, true)` (`' '` or U+00A0). Preserves intra-word kerning and ligatures
/// when only `word-spacing` is active (CSS Text 3 §8.1).
pub fn word_spacing_segments(text: &str) -> impl Iterator<Item = (&str, bool)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, first) = chars.next()?;
        if matches!(first, ' ' | '\u{A0}') {
            let len = first.len_utf8();
            let (seg, tail) = rest.split_at(len);
            rest = tail;
            return Some((seg, true));
        }
        let end = chars.find(|&(_, c)| matches!(c, ' ' | '\u{A0}')).map_or(rest.len(), |(i, _)| i);
        let (seg, tail) = rest.split_at(end);
        rest = tail;
        Some((seg, false))
    })
}

/// Applies CSS spacing to each unit using its intrinsic (unwrapped) width.
pub fn width_with_spacing(font: &FontSpec, text: &str, mut width: impl FnMut(&str) -> f32) -> f32 {
    if font.letter_spacing.is_finite() && font.letter_spacing != 0.0 {
        // CSS Text 3 §8.2: non-zero letter-spacing disables cross-cluster ligatures/kerning;
        // measure cluster-by-cluster so layout and GPU rendering match exactly.
        spacing_clusters(text)
            .map(|c| width(c) + font.cluster_spacing(c))
            .sum()
    } else if font.word_spacing.is_finite() && font.word_spacing != 0.0 {
        // CSS Text 3 §8.1: word-spacing keeps intra-word kerning/ligatures intact.
        word_spacing_segments(text)
            .map(|(seg, is_space)| {
                width(seg) + if is_space { font.word_spacing } else { 0.0 }
            })
            .sum()
    } else {
        width(text)
    }
}

/// What a family list asks for: the named families to try, in order, and the bundled face
/// behind them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FamilyChoice {
    pub names: Vec<String>,
    pub mono: bool,
}

pub fn family_name(family: &str) -> &str {
    family.trim().trim_matches(|c| c == '"' || c == '\'').trim()
}

/// Legacy Apple ascent boost for Helvetica, Times and Courier, whose hhea line height is 1 em.
pub const APPLE_LEGACY_ASCENT_FUDGE_IN_EMS: f32 = 0.15;

/// Whether the CSS family names one of Apple's three legacy system families.
pub fn is_apple_legacy_ascent_family(family: &str) -> bool {
    let name = family_name(family);
    name.eq_ignore_ascii_case("helvetica")
        || name.eq_ignore_ascii_case("times")
        || name.eq_ignore_ascii_case("courier")
}

/// Extra ascent in ems for an installed font, matching the browser adjustment on Apple targets.
pub fn system_font_ascent_fudge_in_ems(family: &str) -> f32 {
    if cfg!(target_vendor = "apple") && is_apple_legacy_ascent_family(family) {
        APPLE_LEGACY_ASCENT_FUDGE_IN_EMS
    } else {
        0.0
    }
}

/// Reads a CSS family list up to its first generic keyword.
pub fn choose_families<S: AsRef<str>>(families: &[S]) -> FamilyChoice {
    let mut choice = FamilyChoice::default();
    let mut seen = HashSet::new();
    let mut push = |names: &mut Vec<String>, name: &str| {
        if seen.insert(name.to_ascii_lowercase()) {
            names.push(name.to_string());
        }
    };
    for family in families {
        let name = family_name(family.as_ref());
        if name.is_empty() {
            continue;
        }
        if name.eq_ignore_ascii_case("monospace") || name.eq_ignore_ascii_case("ui-monospace") {
            choice.mono = true;
            break;
        }
        if name.eq_ignore_ascii_case("serif") || name.eq_ignore_ascii_case("ui-serif") {
            for serif in ["Times New Roman", "Liberation Serif", "DejaVu Serif"] {
                push(&mut choice.names, serif);
            }
            break;
        }
        if name.eq_ignore_ascii_case("system-ui")
            || name.eq_ignore_ascii_case("-apple-system")
            || name.eq_ignore_ascii_case("blinkmacsystemfont")
        {
            push(&mut choice.names, "system-ui");
            break;
        }
        if name.eq_ignore_ascii_case("sans-serif")
            || name.eq_ignore_ascii_case("ui-sans-serif")
            || name.eq_ignore_ascii_case("ui-rounded")
            || name.eq_ignore_ascii_case("cursive")
            || name.eq_ignore_ascii_case("fantasy")
            || name.eq_ignore_ascii_case("emoji")
            || name.eq_ignore_ascii_case("math")
            || name.eq_ignore_ascii_case("fangsong")
        {
            break;
        }
        push(&mut choice.names, name);
    }
    choice
}

/// Whether `ch` has Unicode's `Emoji_Presentation` property: it draws as emoji with no
/// variation selector after it.
fn has_emoji_presentation(ch: char) -> bool {
    matches!(ch.emoji_status(), EmojiStatus::EmojiPresentation | EmojiStatus::EmojiPresentationAndModifierBase
        | EmojiStatus::EmojiPresentationAndEmojiComponent | EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent)
}

/// The presentation of one extended grapheme cluster: true when it draws as emoji. A
/// variation selector decides first, then a skin tone modifier or a keycap mark, then the
/// first character's default presentation.
pub fn needs_emoji_presentation(cluster: &str) -> bool {
    let Some(first) = cluster.chars().next() else { return false };
    if cluster.contains('\u{fe0f}') { return true; }
    if cluster.contains('\u{fe0e}') { return false; }
    if cluster.chars().any(|ch| matches!(ch, '\u{1f3fb}'..='\u{1f3ff}' | '\u{20e3}')) {
        return true;
    }
    has_emoji_presentation(first)
}

/// The id of a face from its file's bytes, the same in every process of one build. It reads 17
/// KiB at most, however large the file: the length, the start, where the table directory holds
/// a checksum of every table, and samples spread to the end.
pub fn face_id(data: &[u8]) -> u64 {
    const SAMPLE: usize = 1 << 10;
    const SAMPLES: usize = 16;
    let mut hash = DefaultHasher::new();
    hash.write_usize(data.len());
    if data.len() <= SAMPLE * (SAMPLES + 1) {
        hash.write(data);
    } else {
        let last = data.len() - SAMPLE;
        for i in 0..=SAMPLES {
            let at = last / SAMPLES * i + last % SAMPLES * i / SAMPLES;
            hash.write(&data[at..at + SAMPLE]);
        }
    }
    hash.finish()
}

pub fn glyph_paint(face: &Face<'_>, id: u16) -> GlyphPaint {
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

struct Coverage<'a>(&'a ResolvedFace);
impl harfrust::font::FontFuncs for Coverage<'_> {
    fn nominal_glyph(&mut self, builtin: &harfrust::font::BuiltinFontFuncs, ch: u32) -> Option<harfrust::GlyphId> {
        self.0.covers(char::from_u32(ch)?).then(|| builtin.nominal_glyph(ch))?
    }

    fn variant_glyph(&mut self, builtin: &harfrust::font::BuiltinFontFuncs, ch: u32, vs: u32) -> Option<harfrust::GlyphId> {
        self.0.covers(char::from_u32(ch)?).then(|| builtin.variant_glyph(ch, vs))?
    }
}

#[derive(Clone, Debug)]
pub struct FontFaceBytes {
    pub data: HostBuf,
    pub face_index: u32,
    pub weight: u16,
    pub italic: bool,
    pub family_lower: Arc<str>,
}

impl FontFaceBytes {
    /// A regular face of `family` without bytes. It parses as no face, so a style's chain
    /// leaves it out: the place of a bundled face that could not be loaded.
    pub fn empty(family: &str) -> Self {
        Self { data: Arc::<[u8]>::default().into(), face_index: 0, weight: 400, italic: false, family_lower: family.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontLookupRequest {
    pub family: String,
    pub weight: u16,
    pub italic: bool,
}

/// A face the operating system draws a script with, at the variation settings it is drawn at.
#[derive(Clone, Debug)]
pub struct ScriptFace {
    pub face: FontFaceBytes,
    pub settings: Arc<[(u32, f32)]>,
}

impl ScriptFace {
    /// Whether `other` shapes the same: equal bytes, face index and settings.
    fn matches(&self, other: &Self) -> bool {
        self.face.face_index == other.face.face_index
            && (self.face.data.ptr_eq(&other.face.data) || self.face.data.as_slice() == other.face.data.as_slice())
            && self.settings.len() == other.settings.len()
            && self.settings.iter().zip(other.settings.iter()).all(|(a, b)| a.0 == b.0 && a.1.to_bits() == b.1.to_bits())
    }
}

/// Reads a fallback face's file. It runs at most once, on a thread of its own where there are any.
pub type FaceLoader = Box<dyn Fn() -> Option<FontFaceBytes> + Send + Sync>;

/// How long text waits for a fallback's file, from when its open began: the block period of a web
/// font (CSS Fonts 4 §11.2). After it the text is laid out without the face and once more with it.
const FACE_PATIENCE: Duration = Duration::from_millis(100);

/// A fallback face whose file stays unread until text needs it that misses in every face before
/// it. Every site shares the one copy read.
pub struct OnDemandFace {
    /// False for a face without color glyphs: emoji never open it.
    color: bool,
    /// Whether the face may draw a character. Text of others passes the face by.
    draws: fn(char) -> bool,
    load: FaceLoader,
    patience: Duration,
    opened: OnceLock<Option<(FontFaceBytes, ChainFace)>>,
    opening: Mutex<Opening>,
    done: Condvar,
    /// The microseconds text waited for the file.
    waited_us: AtomicU64,
}

/// Where the open of an [`OnDemandFace`] stands.
enum Opening {
    NotStarted,
    /// `missed`: text was laid out without the face meanwhile.
    Running { since: Instant, missed: bool },
    Done,
}

impl OnDemandFace {
    pub fn new(color: bool, draws: fn(char) -> bool, load: FaceLoader) -> Self {
        Self { color, draws, load, patience: FACE_PATIENCE, opened: OnceLock::new(), opening: Mutex::new(Opening::NotStarted),
            done: Condvar::new(), waited_us: AtomicU64::new(0) }
    }

    /// Whether the file was read, or found unreadable.
    pub fn is_opened(&self) -> bool { self.opened.get().is_some() }

    /// Claims the open: false when it is under way or done.
    fn claim(&self) -> bool {
        let mut opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        let free = matches!(*opening, Opening::NotStarted);
        if free { *opening = Opening::Running { since: Instant::now(), missed: false }; }
        free
    }

    /// Reads the file, for who claimed the open. True when text was laid out without the face.
    fn read(&self) -> bool {
        let face = catch_unwind(AssertUnwindSafe(|| {
            let bytes = (self.load)()?;
            let (face, _) = ChainFace::open(&bytes, None, &[], Arc::default())?;
            Some((bytes, face))
        }));
        let _ = self.opened.set(face.unwrap_or_default());
        let mut opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        let missed = matches!(std::mem::replace(&mut *opening, Opening::Done), Opening::Running { missed: true, .. });
        drop(opening);
        self.done.notify_all();
        missed
    }

    /// The face, however long its file takes.
    fn wait(&self) -> Option<&(FontFaceBytes, ChainFace)> {
        if self.claim() { self.read(); }
        let opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.done.wait_while(opening, |opening| !matches!(opening, Opening::Done)).unwrap_or_else(PoisonError::into_inner));
        self.opened.get()?.as_ref()
    }

    /// The face for text that needs it now, the wait for its file counted: `None` where it cannot
    /// be read or is not there within the patience.
    fn needed(&self) -> Option<&(FontFaceBytes, ChainFace)> {
        if let Some(opened) = self.opened.get() { return opened.as_ref(); }
        let started = Instant::now();
        let mut opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        while let Opening::Running { since, missed } = &mut *opening {
            let left = self.patience.saturating_sub(since.elapsed());
            if left.is_zero() {
                *missed = true;
                break;
            }
            opening = self.done.wait_timeout(opening, left).unwrap_or_else(PoisonError::into_inner).0;
        }
        drop(opening);
        self.waited_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.opened.get()?.as_ref()
    }
}

#[derive(Clone)]
enum Fallbacks {
    Held(Arc<[FontFaceBytes]>),
    OnDemand(Arc<[OnDemandFace]>),
}

impl Default for Fallbacks {
    fn default() -> Self { Self::Held(Arc::default()) }
}

/// Which faces follow a style's bundled face first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackOrder {
    /// The fallback faces (bundled CJK and emoji), then the operating system's script faces.
    BundledFirst,
    /// The operating system's script faces, then the fallback faces.
    SystemFirst,
}

type FamilyKey = (String, bool, bool);

/// Called after a new generation the catalog made by itself, on the thread that read a face.
pub type ArrivalHook = Arc<dyn Fn() + Send + Sync>;

/// Called with a family (lower case), weight and slant when a lookup of it is first asked for.
pub type LookupHook = Arc<dyn Fn(&str, u16, bool) + Send + Sync>;

#[derive(Default)]
struct SystemFamilies {
    script: [Arc<[ScriptFace]>; 2],
    settled: HashMap<FamilyKey, Arc<[FontFaceBytes]>>,
    pending: HashMap<FamilyKey, u16>,
    hook: Option<LookupHook>,
    /// The operating system has no fonts: only a registered family is installed.
    none_installed: bool,
}

/// A font file's length and a 128-bit hash of its bytes: only files with equal keys are
/// compared byte for byte.
type ContentKey = (usize, u128);

fn content_key(bytes: &[u8]) -> ContentKey {
    let pass = |seed: u64| {
        let mut hasher = DefaultHasher::new();
        hasher.write_u64(seed);
        hasher.write(bytes);
        hasher.finish()
    };
    (bytes.len(), u128::from(pass(0x243f_6a88_85a3_08d3)) << 64 | u128::from(pass(0x1319_8a2e_0370_7344)))
}

/// Web font files by content. Every site that loaded a file holds the same `Arc` of its
/// bytes and the table holds none alive itself; files nobody holds are forgotten as their
/// bucket is next used, or all at once by [`WebFontBytes::prune`].
#[derive(Default)]
struct WebFontBytes {
    files: Mutex<HashMap<ContentKey, Vec<Weak<[u8]>>>>,
}

impl WebFontBytes {
    /// `bytes` as the copy every holder of an equal file shares; files of its key nobody holds
    /// any more are forgotten.
    fn intern(&self, bytes: &[u8]) -> Arc<[u8]> {
        let key = content_key(bytes);
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = files.entry(key).or_default();
        bucket.retain(|file| file.strong_count() > 0);
        if let Some(file) = bucket.iter().filter_map(Weak::upgrade).find(|file| **file == *bytes) {
            return file;
        }
        let file = Arc::<[u8]>::from(bytes);
        bucket.push(Arc::downgrade(&file));
        file
    }

    /// Forgets every file nobody holds any more: one pass over the files known.
    fn prune(&self) {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, bucket| {
            bucket.retain(|file| file.strong_count() > 0);
            !bucket.is_empty()
        });
    }

    /// Distinct files held.
    #[cfg(test)]
    fn len(&self) -> usize {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.values().flatten().filter(|file| file.strong_count() > 0).count()
    }
}

/// The font specs a catalog has given ids, in the order they were first seen. Specs differ
/// when any field differs in its bits, so each NaN and each signed zero keeps one index.
#[derive(Default)]
struct FontInterner {
    specs: Vec<FontSpec>,
    /// Indices into `specs` by [`font_hash`].
    by_hash: HashMap<u64, Vec<u32>>,
}

impl FontInterner {
    fn find(&self, spec: &FontSpec, hash: u64) -> Option<u32> {
        let same = |held: &FontSpec| held.families == spec.families && held.weight == spec.weight && held.italic == spec.italic
            && [held.size_px, held.letter_spacing, held.word_spacing].map(f32::to_bits)
                == [spec.size_px, spec.letter_spacing, spec.word_spacing].map(f32::to_bits);
        self.by_hash.get(&hash)?.iter().copied().find(|&index| same(&self.specs[index as usize]))
    }

    /// Appends `spec`. `None` once the table holds `u32::MAX` specs: that index stays free to
    /// mean a spec that is in no table.
    fn push(&mut self, spec: &FontSpec, hash: u64) -> Option<u32> {
        let index = u32::try_from(self.specs.len()).ok().filter(|&index| index != u32::MAX)?;
        self.specs.push(spec.clone());
        self.by_hash.entry(hash).or_default().push(index);
        Some(index)
    }
}

pub struct ShaperCatalog {
    generation: AtomicU64,
    face_generation: AtomicU64,
    bundled: [FontFaceBytes; 5],
    system: RwLock<SystemFamilies>,
    fallbacks: RwLock<Fallbacks>,
    web_fonts: WebFontBytes,
    fonts: RwLock<FontInterner>,
    /// Called when a fallback's file arrived that text was laid out without.
    arrival: RwLock<Option<ArrivalHook>>,
    fallback_order: FallbackOrder,
}

impl ShaperCatalog {
    /// Bundled faces in CSS order: regular, bold, italic, bold italic, monospace.
    pub fn new(bundled: [FontFaceBytes; 5], fallback_order: FallbackOrder) -> Arc<Self> {
        Arc::new(Self { bundled, generation: AtomicU64::new(0), face_generation: AtomicU64::new(0), fallback_order,
            system: RwLock::default(), fallbacks: RwLock::default(), web_fonts: WebFontBytes::default(),
            fonts: RwLock::default(), arrival: RwLock::default() })
    }

    /// `bytes` of a web font file as the one copy every site that loaded an equal file holds;
    /// the catalog itself keeps none alive.
    pub fn intern_web_font_bytes(&self, bytes: &[u8]) -> Arc<[u8]> { self.web_fonts.intern(bytes) }

    /// Forgets the web font files no site holds any more.
    pub fn prune_web_fonts(&self) { self.web_fonts.prune() }

    pub fn generation(&self) -> u64 { self.generation.load(Ordering::Acquire) }

    /// The last generation that could have changed the faces used by layout and paint. A failed
    /// lookup leaves every result standing: it advances [`generation`](Self::generation) alone.
    pub fn face_generation(&self) -> u64 { self.face_generation.load(Ordering::Acquire) }

    fn changed(&self, faces: bool) {
        let next = self.generation.fetch_add(1, Ordering::Release).wrapping_add(1);
        // Family and fallback lists can be updated under different locks.
        if faces { self.face_generation.fetch_max(next, Ordering::Release); }
    }

    /// The bundled faces in CSS order: regular, bold, italic, bold italic, monospace.
    pub fn bundled_faces(&self) -> &[FontFaceBytes; 5] { &self.bundled }

    pub fn set_fallback_faces(&self, faces: Vec<FontFaceBytes>) {
        self.replace_fallbacks(Fallbacks::Held(faces.into()));
    }

    /// Fallback faces read when a style first needs them: text the faces before them cover
    /// reads, parses and hashes none.
    pub fn set_on_demand_fallbacks(&self, faces: Vec<OnDemandFace>) {
        self.replace_fallbacks(Fallbacks::OnDemand(faces.into()));
    }

    /// `hook` runs when a fallback's file arrives that text was laid out without: a new
    /// generation shapes with it.
    pub fn set_arrival_hook(&self, hook: ArrivalHook) { *self.arrival.write().unwrap() = Some(hook); }

    /// Starts to open the first text fallback, for a page seen to hold ideographs: text that comes
    /// to need it finds it, or waits less. Nothing where the system's faces are tried before it.
    pub fn prepare_ideographs(self: &Arc<Self>) {
        if self.fallback_order != FallbackOrder::BundledFirst { return; }
        let Fallbacks::OnDemand(faces) = self.fallbacks.read().unwrap().clone() else { return };
        if let Some(i) = faces.iter().position(|face| !face.color) { self.open_beside(&faces, i); }
    }

    /// Opens fallback `i` on a thread of its own, once.
    fn open_beside(self: &Arc<Self>, faces: &Arc<[OnDemandFace]>, i: usize) {
        if faces[i].is_opened() || !faces[i].claim() { return; }
        let (catalog, held) = (Arc::downgrade(self), faces.clone());
        let read = move || {
            if !held[i].read() { return; }
            let Some(catalog) = catalog.upgrade() else { return };
            catalog.changed(true);
            let hook = catalog.arrival.read().unwrap().clone();
            if let Some(hook) = hook { hook(); }
        };
        // Without a thread it opens here, before any text could miss it.
        if std::thread::Builder::new().name("web-font-open".into()).spawn(read).is_err() { faces[i].read(); }
    }

    /// How long text has waited for the files of on-demand fallbacks so far.
    pub fn fallback_wait(&self) -> Duration {
        let Fallbacks::OnDemand(faces) = &*self.fallbacks.read().unwrap() else { return Duration::ZERO };
        Duration::from_micros(faces.iter().map(|face| face.waited_us.load(Ordering::Relaxed)).sum())
    }

    fn replace_fallbacks(&self, fallbacks: Fallbacks) {
        let mut current = self.fallbacks.write().unwrap();
        *current = fallbacks;
        self.changed(true);
    }

    /// The fallback faces with their bytes, for a host that hands them to another process:
    /// this reads the ones still unread and leaves out an unreadable one.
    pub fn fallback_faces(&self) -> Arc<[FontFaceBytes]> {
        let fallbacks = self.fallbacks.read().unwrap().clone();
        match fallbacks {
            Fallbacks::Held(faces) => faces,
            Fallbacks::OnDemand(faces) => faces.iter().filter_map(|face| Some(face.wait()?.0.clone())).collect(),
        }
    }

    /// The operating system's script faces behind regular and bold text, each in fallback
    /// order. The generation moves only when a list differs from the one held.
    pub fn set_script_faces(&self, script: [Arc<[ScriptFace]>; 2]) {
        let mut system = self.system.write().unwrap();
        let held = script.iter().zip(&system.script)
            .all(|(new, old)| new.len() == old.len() && new.iter().zip(old.iter()).all(|(new, old)| new.matches(old)));
        if held { return; }
        system.script = script;
        self.changed(true);
    }

    pub fn register_system_family(&self, family: &str, bold: bool, italic: bool, faces: Option<Vec<FontFaceBytes>>) {
        let key = (family_name(family).to_lowercase(), bold, italic);
        let faces = faces.unwrap_or_default().into();
        let mut system = self.system.write().unwrap();
        system.pending.remove(&key);
        system.settled.insert(key, faces);
        self.changed(true);
    }

    /// The hook queues a request. Call it outside the lock so it may register an immediate answer.
    pub fn set_lookup_hook(&self, hook: LookupHook) {
        let mut system = self.system.write().unwrap();
        system.hook = Some(hook.clone());
        let requests = pending_requests(&system);
        drop(system);
        for req in requests { hook(&req.family, req.weight, req.italic); }
    }

    /// Says that the operating system has no fonts: a family nobody registered is not installed,
    /// and no lookup of it is asked for.
    pub fn set_no_system_fonts(&self) { self.system.write().unwrap().none_installed = true; }

    /// An empty slice means the family is known to be unavailable. None means it is pending.
    pub fn lookup_system_family(&self, family: &str, weight: u16, italic: bool) -> Option<Arc<[FontFaceBytes]>> {
        let key = (family_name(family).to_lowercase(), weight >= 600, italic);
        let system = self.system.read().unwrap();
        if let Some(faces) = system.settled.get(&key) { return Some(faces.clone()); }
        if system.none_installed { return Some(Arc::default()); }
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

    /// The family lookups asked for and not answered yet.
    pub fn pending_lookups(&self) -> Vec<FontLookupRequest> { pending_requests(&self.system.read().unwrap()) }

    /// Answers a lookup from [`pending_lookups`](Self::pending_lookups) with the family's
    /// faces, none when it is not installed. Returns false, changing nothing, when the lookup
    /// is no longer pending.
    pub fn settle_system_family(&self, request: &FontLookupRequest, faces: Vec<FontFaceBytes>) -> bool {
        let key = (family_name(&request.family).to_lowercase(), request.weight >= 600, request.italic);
        let mut system = self.system.write().unwrap();
        if system.pending.remove(&key).is_none() { return false; }
        let supplied = !faces.is_empty();
        system.settled.insert(key, faces.into());
        self.changed(supplied);
        true
    }

    /// The id of `spec` in this catalog: one index per distinct spec for the catalog's life,
    /// stamped with the current generation.
    pub fn intern_font(&self, spec: &FontSpec) -> InternedFontId {
        let hash = font_hash(spec);
        let found = self.fonts.read().unwrap_or_else(|e| e.into_inner()).find(spec, hash);
        let index = found.or_else(|| {
            let mut fonts = self.fonts.write().unwrap_or_else(|e| e.into_inner());
            fonts.find(spec, hash).or_else(|| fonts.push(spec, hash))
        });
        InternedFontId { catalog_gen: self.generation(), index: index.unwrap_or(u32::MAX) }
    }

    /// The spec behind `id`, whatever generation it was stamped with; `None` past the table.
    pub fn interned_font(&self, id: InternedFontId) -> Option<FontSpec> {
        self.fonts.read().unwrap_or_else(|e| e.into_inner()).specs.get(id.index as usize).cloned()
    }

    /// The specs interned from index `start` on, for a broker that mirrors the table into
    /// another process.
    pub fn interned_fonts_from(&self, start: u32) -> Vec<FontSpec> {
        self.fonts.read().unwrap_or_else(|e| e.into_inner()).specs.get(start as usize..).map_or_else(Vec::new, <[FontSpec]>::to_vec)
    }

    /// Appends specs a peer interned at `start..`; false (and no change) when `start` is not
    /// this table's length.
    pub fn adopt_interned_fonts(&self, start: u32, specs: &[FontSpec]) -> bool {
        let mut fonts = self.fonts.write().unwrap_or_else(|e| e.into_inner());
        let fits = start as usize == fonts.specs.len()
            && u32::try_from(specs.len()).ok().and_then(|count| start.checked_add(count)).is_some();
        if fits {
            // An index stays the peer's: a spec held twice keeps both.
            for spec in specs { fonts.push(spec, font_hash(spec)); }
        }
        fits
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
    data: HostBuf,
    face_index: u32,
    variations: Vec<(u32, f32)>,
    key: (usize, usize, u32, u64),
}

impl Instance {
    fn new(face: &FontFaceBytes, axes: Option<(u16, bool)>, settings: &[(u32, f32)]) -> Self {
        // Draw's Loader appends wght after the explicit axes. Order matters: ttf-parser
        // applies the font's avar mapping to its coordinates after each set_variation.
        let mut variations = axes.map_or_else(Vec::new, |(weight, display)| vec![
            (u32::from_be_bytes(*b"opsz"), if display { 28.0 } else { 17.0 }),
            (u32::from_be_bytes(*b"wght"), f32::from(weight)),
        ]);
        for &(tag, value) in settings.iter().filter(|(_, v)| v.is_finite()) {
            match variations.iter_mut().find(|(t, _)| *t == tag) {
                Some(slot) => slot.1 = value,
                None => variations.push((tag, value)),
            }
        }
        let mut hash = FnvBuildHasher.build_hasher();
        for (tag, value) in &variations {
            tag.hash(&mut hash);
            value.to_bits().hash(&mut hash);
        }
        let key = (face.data.as_ptr() as usize, face.data.len(), face.face_index, hash.finish());
        Self { data: face.data.clone(), face_index: face.face_index, variations, key }
    }

    fn matches(&self, other: &Self) -> bool {
        self.key == other.key && self.data.ptr_eq(&other.data) && self.variations == other.variations
    }
}

/// The shaping tables of one face, made when text is first shaped with it.
struct CachedFaceEntry {
    instance: Instance,
    /// The shaper's per-font tables and caches, and the variable-font instance it reads the
    /// face at (`None` at the default variations).
    shaper_data: ShaperData,
    shaper_instance: Option<ShaperInstance>,
    shape_plans: Vec<ShapePlan>,
}

impl CachedFaceEntry {
    fn new(instance: &Instance) -> Self {
        let font = FontRef::from_index(&instance.data, instance.face_index).expect("validated face");
        let shaper_instance = (!instance.variations.is_empty()).then(|| ShaperInstance::from_variations(&font,
            instance.variations.iter().map(|&(tag, value)| Variation { tag: harfrust::Tag::from_u32(tag), value })));
        Self { instance: instance.clone(), shaper_data: ShaperData::new(&font), shaper_instance, shape_plans: Vec::new() }
    }

    fn shape(&mut self, mut buffer: UnicodeBuffer, features: &[Feature], check_color: bool, resolved: &ResolvedFace) -> (GlyphBuffer, Direction, bool) {
        // Only owned shaper tables, plans and immutable owned bytes survive the call. The font
        // views borrow these bytes for exactly as long as HarfBuzz uses them.
        let source = &self.instance;
        let font = FontRef::from_index(&source.data, source.face_index).expect("validated face");
        let shaper = self.shaper_data.shaper(&font).instance(self.shaper_instance.as_ref()).build();
        buffer.guess_segment_properties();
        let direction = buffer.direction();
        let script = Some(buffer.script()).filter(|s| *s != harfrust::script::UNKNOWN);
        let language = buffer.language();
        // A plan only knows whether a feature is ranged; the ranges apply per shaping.
        let key = ShapePlanKey::new(script, direction).language(language.as_ref())
            .instance(self.shaper_instance.as_ref()).features(features);
        let plans = &mut self.shape_plans;
        let i = plans.iter().position(|p| key.matches(p)).unwrap_or_else(|| {
            plans.push(ShapePlan::new(&shaper, direction, script, language.as_ref(), features));
            plans.len() - 1
        });
        let mut coverage = Coverage(resolved);
        let options = ShapeOptions::new().plan(Some(&plans[i])).features(features);
        let options = if resolved.unicode_ranges.is_empty() { options } else { options.font_funcs(Some(&mut coverage)) };
        let shaped = shaper.shape(buffer, options);
        let color = check_color && shaped.glyph_infos().iter().all(|g| g.glyph_id != 0) &&
            parse(&source.data, source.face_index).is_some_and(|face| shaped.glyph_infos().iter().any(|g|
                glyph_paint(&face, g.glyph_id as u16) != GlyphPaint::Outline));
        (shaped, direction, color)
    }
}

#[derive(Default)]
struct FaceCache {
    entries: VecDeque<Box<CachedFaceEntry>>,
    buffer: UnicodeBuffer,
}

impl FaceCache {
    /// `instance` is a face of a style's chain, so its file parses.
    fn entry(&mut self, instance: &Instance) -> &mut CachedFaceEntry {
        match self.entries.iter().position(|entry| entry.instance.matches(instance)) {
            Some(0) => {}
            Some(i) => {
                let entry = self.entries.remove(i).unwrap();
                self.entries.push_front(entry);
            }
            None => {
                let entry = CachedFaceEntry::new(instance);
                if self.entries.len() == 128 { self.entries.pop_back(); }
                self.entries.push_front(Box::new(entry));
            }
        }
        self.entries.front_mut().expect("the entry just moved to the front")
    }
}

struct WebFontFace {
    face: FontFaceBytes,
    ranges: Arc<[(u32, u32)]>,
    settings: Arc<[(u32, f32)]>,
    weight_max: u16,
}

impl WebFontFace {
    // CSS Fonts weight search order, as in the renderer's WebFontEntry::rank.
    fn rank(&self, spec: &FontSpec) -> (bool, u8, u16) {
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

struct ChainFace { instance: Instance, resolved: Arc<ResolvedFace>, color: bool, em: f32 }

impl ChainFace {
    /// `face` as text is shaped with it, and its ascender, descender and line gap in ems.
    /// `None` when its bytes are no usable font.
    fn open(face: &FontFaceBytes, axes: Option<(u16, bool)>, settings: &[(u32, f32)], ranges: Arc<[(u32, u32)]>)
        -> Option<(Self, (f32, f32, f32))> {
        let instance = Instance::new(face, axes, settings);
        let mut parsed = parse(&instance.data, instance.face_index)?;
        FontRef::from_index(&instance.data, instance.face_index).ok()?;
        for &(tag, value) in &instance.variations { parsed.set_variation(Tag(tag), value); }
        let em = f32::from(parsed.units_per_em());
        let metrics = (f32::from(parsed.ascender()) / em, f32::from(parsed.descender()) / em, f32::from(parsed.line_gap()) / em);
        let color = parsed.tables().cbdt.is_some() || parsed.tables().sbix.is_some() || parsed.tables().colr.is_some();
        let resolved = Arc::new(ResolvedFace { id: face_id(&instance.data), index: instance.face_index,
            variations: instance.variations.as_slice().into(), unicode_ranges: ranges });
        Some((Self { instance, resolved, color, em }, metrics))
    }
}

/// A style's chain of faces in fallback order: `faces`, with `on_demand` between the first
/// `on_demand_at` of them and the rest. `on_demand` never leads the chain.
#[derive(Default)]
struct Style {
    faces: Vec<ChainFace>,
    on_demand: Arc<[OnDemandFace]>,
    on_demand_at: usize,
    metrics_in_ems: Option<(f32, f32, f32)>,
}

impl Style {
    fn append(&mut self, face: &FontFaceBytes, axes: Option<(u16, bool)>, fudge: f32,
        settings: &[(u32, f32)], ranges: Arc<[(u32, u32)]>) {
        let Some((face, (ascender, descender, gap))) = ChainFace::open(face, axes, settings, ranges) else { return };
        self.metrics_in_ems.get_or_insert((ascender + fudge, descender, gap));
        self.faces.push(face);
    }

    fn len(&self) -> usize { self.faces.len() + self.on_demand.len() }

    /// The chain's `i`th face for `text`, or the nearest usable one before it when the face draws
    /// none of the text or its file is not there. An on-demand face's file is asked for here:
    /// emoji, shaped for a color face alone (`emoji`), need no character of its own.
    fn face(&self, catalog: &Arc<ShaperCatalog>, i: usize, text: &str, emoji: bool) -> &ChainFace {
        let Some(after) = i.checked_sub(self.on_demand_at) else { return &self.faces[i] };
        if after >= self.on_demand.len() { return &self.faces[i - self.on_demand.len()]; }
        let face = |at: usize| {
            let face = &self.on_demand[at];
            if !emoji && !text.chars().any(face.draws) { return None; }
            catalog.open_beside(&self.on_demand, at);
            face.needed()
        };
        (0..=after).rev().find_map(face).map_or_else(|| &self.faces[self.on_demand_at - 1], |(_, face)| face)
    }

    /// Whether the chain's `i`th face may hold color glyphs, without reading its file.
    fn may_color(&self, i: usize) -> bool {
        let Some(after) = i.checked_sub(self.on_demand_at) else { return self.faces[i].color };
        self.on_demand.get(after).map_or_else(|| self.faces[i - self.on_demand.len()].color, |face| face.color)
    }
}

struct HotFont {
    families: FontFamilies,
    weight: u16,
    italic: bool,
    display: bool,
    id: usize,
    style: Arc<Style>,
}

/// A result stands until the catalog's faces change ([`ShaperCatalog::face_generation`]). That
/// covers what a pending family, a missing glyph or an unread fallback leaves open: the face that
/// would draw it comes with a new generation, and a family that is not installed changes nothing.
/// Style IDs outlive eviction so a cached width can never name a replacement style.
/// No catalog locks or face parsing on warm width or metrics lookups.
pub struct SiteTextMeasurer {
    catalog: Arc<ShaperCatalog>,
    seen_face_gen: u64,
    web_faces: Vec<WebFontFace>,
    web_fonts_gen: u64,
    last_font: Option<HotFont>,
    next_style: usize,
    style_cache: Generations<OwnedStyleKey, (usize, Arc<Style>), FnvBuildHasher>,
    metrics_cache: Generations<(usize, u32), FontMetrics, FnvBuildHasher>,
    width_cache: ShapeCache<(usize, u32, bool)>,
    generation: u64,
    faces: FaceCache,
}

impl SiteTextMeasurer {
    pub fn new(catalog: Arc<ShaperCatalog>) -> Self {
        Self { seen_face_gen: catalog.face_generation(), catalog, web_faces: Vec::new(), web_fonts_gen: 0,
            last_font: None, next_style: 0, style_cache: Generations::new(MAX_STYLE_CACHE),
            metrics_cache: Generations::new(MAX_METRICS_CACHE),
            width_cache: ShapeCache::default(), generation: 0, faces: FaceCache::default() }
    }

    pub fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>) {
        self.put_web_font_with_range(family, weight, weight, italic, data);
    }

    pub fn put_web_font_with_range(&mut self, family: String, weight_min: u16, weight_max: u16, italic: bool, data: Arc<[u8]>) {
        self.put_web_font_face(family, weight_min, weight_max, italic, data, Arc::default(), Arc::default());
    }

    /// Register the face's CSS coverage and variation settings alongside the bytes.
    pub fn put_web_font_face(&mut self, family: String, weight_min: u16, weight_max: u16, italic: bool,
        data: Arc<[u8]>, ranges: Arc<[(u32, u32)]>, settings: Arc<[(u32, f32)]>) {
        if weight_min > weight_max || parse(&data, 0).is_none() { return; }
        let face = FontFaceBytes { data: data.into(), face_index: 0, weight: weight_min, italic,
            family_lower: family_name(&family).to_lowercase().into() };
        self.web_faces.push(WebFontFace { face, weight_max, ranges, settings });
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
        self.next_style = 0;
        self.style_cache.clear();
        self.metrics_cache.clear();
        self.width_cache.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn catalog_generation_changed(&self) -> bool { self.seen_face_gen != self.catalog.face_generation() }

    /// See [`ShaperCatalog::intern_web_font_bytes`].
    pub fn intern_web_font_bytes(&self, bytes: &[u8]) -> Arc<[u8]> { self.catalog.intern_web_font_bytes(bytes) }

    /// See [`ShaperCatalog::prune_web_fonts`].
    pub fn prune_web_fonts(&self) { self.catalog.prune_web_fonts() }

    pub fn sync_generation(&mut self) -> bool {
        let generation = self.catalog.face_generation();
        if self.seen_face_gen == generation { return false; }
        self.seen_face_gen = generation;
        self.clear_results();
        true
    }

    fn resolve(&mut self, spec: &FontSpec) -> Style {
        let choice = choose_families(&spec.families[..]);
        let display = spec.size_px >= 20.0;
        let mut style = Style::default();
        for name in choice.names {
            let lower = name.to_lowercase();
            let matches = self.web_faces.iter().rev().filter(|w| w.face.family_lower.as_ref() == lower);
            if let Some(best) = matches.clone().map(|w| w.rank(spec)).min() {
                for web in matches.filter(|w| w.rank(spec) == best) {
                    let axes = (web.face.weight < web.weight_max)
                        .then(|| (spec.weight.clamp(web.face.weight, web.weight_max), display));
                    style.append(&web.face, axes, 0.0, &web.settings, web.ranges.clone());
                }
            } else if let Some(faces) = self.catalog.lookup_system_family(&name, spec.weight, spec.italic) {
                for face in faces.iter() {
                    style.append(face, Some((spec.weight, display)), system_font_ascent_fudge_in_ems(&name), &[], Arc::default());
                }
            }
        }
        let i = if choice.mono { 4 } else { usize::from(spec.weight >= 600) + 2 * usize::from(spec.italic) };
        style.append(&self.catalog.bundled[i], None, 0.0, &[], Arc::default());
        let script = self.catalog.system.read().unwrap().script[usize::from(spec.weight >= 600)].clone();
        let system_first = self.catalog.fallback_order == FallbackOrder::SystemFirst;
        for system in [system_first, !system_first] {
            if system {
                for f in script.iter() {
                    style.append(&f.face, None, 0.0, &f.settings, Arc::default());
                }
            } else {
                let fallbacks = self.catalog.fallbacks.read().unwrap().clone();
                match fallbacks {
                    Fallbacks::OnDemand(faces) if !style.faces.is_empty() => {
                        style.on_demand_at = style.faces.len();
                        style.on_demand = faces;
                    }
                    // With no usable face before them the fallbacks give the metrics too.
                    _ => for face in self.catalog.fallback_faces().iter() {
                        style.append(face, None, 0.0, &[], Arc::default());
                    },
                }
            }
        }
        style
    }

    fn select_style(&mut self, spec: &FontSpec) {
        self.sync_generation();
        let display = spec.size_px >= 20.0;
        if let Some(last) = &self.last_font {
            if last.weight == spec.weight && last.italic == spec.italic && last.display == display && last.families == spec.families {
                return;
            }
        }
        let lookup = BorrowedStyleKey::new(spec, self.web_fonts_gen);
        let (id, style) = match self.style_cache.get(&lookup as &dyn StyleKey) {
            Some(entry) => entry.clone(),
            None => {
                let style = Arc::new(self.resolve(spec));
                let id = self.next_style;
                self.next_style += 1;
                self.style_cache.insert(lookup.owned(), (id, style.clone()), 1);
                (id, style)
            }
        };
        self.last_font = Some(HotFont { families: spec.families.clone(), weight: spec.weight,
            italic: spec.italic, display, id, style });
    }

    /// One unwrapped shaping unit, before the CSS spacing between units.
    pub fn shape_text(&mut self, font: &FontSpec, text: &str) -> Arc<ShapedText> {
        self.with_shape(font, text, Arc::clone)
    }

    /// Measuring hot text reads the cached advance without acquiring another Arc.
    fn with_shape<T>(&mut self, font: &FontSpec, text: &str, read: impl FnOnce(&Arc<ShapedText>) -> T) -> T {
        if text.is_empty() || !font.size_px.is_finite() || font.size_px <= 0.0 {
            return read(&Arc::new(ShapedText::new(self.generation)));
        }
        self.select_style(font);
        let selected = self.last_font.as_ref().unwrap();
        let spaced = font.letter_spacing.is_finite() && font.letter_spacing != 0.0;
        let key = (selected.id, font.size_px.to_bits(), spaced);
        if let Some(shaped) = self.width_cache.get(key, text) { return read(shaped); }
        let style = &selected.style;
        let size = font.size_px * PT_PER_CSS_PX * 96.0 / 72.0;
        let features = [*b"liga", *b"clig", *b"dlig", *b"hlig", *b"calt"]
            .map(|tag| Feature::new(harfrust::Tag::new(&tag), 0, ..));
        let mut shaper = RunShaper { catalog: &self.catalog, cache: &mut self.faces, style, size,
            features: if spaced { &features } else { &[] }, row: 0, input: text,
            result: ShapedText::new(self.generation), width: 0.0 };
        for (i, row) in rows(text).enumerate() {
            shaper.row = i;
            shaper.width = 0.0;
            shaper.row(row);
            shaper.result.width = shaper.result.width.max(shaper.width);
        }
        let shaped = Arc::new(shaper.result);
        let result = read(&shaped);
        self.width_cache.insert(key, text, shaped);
        result
    }

}

impl TextMeasurer for SiteTextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let size = font.size_px;
        if !size.is_finite() || size <= 0.0 {
            return FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
        }
        self.select_style(font);
        let selected = self.last_font.as_ref().unwrap();
        let key = (selected.id, size.to_bits());
        if let Some(&metrics) = self.metrics_cache.get(&key) { return metrics; }
        let style = &selected.style;
        let Some((asc, desc, gap)) = style.metrics_in_ems else {
            return FontMetrics { ascent: size * 0.8, descent: size * 0.2, line_height: size * 1.2 };
        };
        let size = size * PT_PER_CSS_PX * 96.0 / 72.0;
        let ascent = (asc * size).max(0.0);
        let descent = (-desc * size).max(0.0);
        let metrics = FontMetrics { ascent, descent, line_height: ascent + descent + (gap * size).max(0.0) };
        self.metrics_cache.insert(key, metrics, 1);
        metrics
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        if text.is_empty() { return 0.0; }
        width_with_spacing(font, text, |s| self.with_shape(font, s, |shape| shape.width))
    }
}

// For a maximum width an empty row between CR and LF does not change the result.
fn rows(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\r', '\n', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}'])
}

struct RunShaper<'a> {
    catalog: &'a Arc<ShaperCatalog>,
    cache: &'a mut FaceCache,
    style: &'a Style,
    features: &'a [Feature],
    size: f32,
    row: usize,
    input: &'a str,
    result: ShapedText,
    width: f32,
}

// Approximates UAX #29 clusters using CSS spacing_clusters plus regional-indicator flag pairs
// without needing an extra unicode-segmentation dependency.
fn shaping_clusters(text: &str) -> impl Iterator<Item = &str> {
    let mut clusters = spacing_clusters(text).peekable();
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

/// The shaper's glyph buffer as layout's [`shaping::GlyphStream`], and the face its glyphs are
/// of: a fallback's file can arrive between two runs.
struct Glyphs<'a>(GlyphBuffer, &'a ChainFace);

impl<'a> RunShaper<'a> {
    fn shape(&mut self, text: &str, i: usize, direction: Direction, color: bool) -> (Glyphs<'a>, Direction, bool) {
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
        let style = self.style;
        let face = style.face(self.catalog, i, text, color);
        let (glyphs, direction, color) = self.cache.entry(&face.instance).shape(buffer, self.features, color, &face.resolved);
        (Glyphs(glyphs, face), direction, color)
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
        let count = self.style.len();
        if !text.is_ascii() && count > 1 && (0..count).any(|i| self.style.may_color(i)) {
            let mut pos = 0;
            for cluster in shaping_clusters(text) {
                if needs_emoji_presentation(cluster) {
                    for i in 0..count {
                        if !self.style.may_color(i) { continue; }
                        let (glyphs, _, color) = self.shape(cluster, i, direction, true);
                        if color {
                            self.span(&text[start..pos], direction);
                            self.emit(cluster, i, direction, &glyphs, 0..glyphs.0.glyph_infos().len());
                            start = pos + cluster.len();
                        }
                        self.cache.buffer = glyphs.0.clear();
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
        let count = self.style.len();
        if count == 0 { self.result.missing = true; return; }
        shaping::shape_span(self, text, count, direction);
    }
}

impl shaping::GlyphStream for Glyphs<'_> {
    fn glyph_count(&self) -> usize { self.0.glyph_infos().len() }
    fn cluster(&self, index: usize) -> usize { self.0.glyph_infos()[index].cluster as usize }
    fn missing(&self, index: usize) -> bool { self.0.glyph_infos()[index].glyph_id == 0 }
}

impl<'a> ShapeBackend for RunShaper<'a> {
    type Buffer = Glyphs<'a>;
    type Direction = Direction;

    fn shape_face(&mut self, text: &str, face: usize, direction: Direction) -> (Glyphs<'a>, Direction) {
        let (glyphs, direction, _) = self.shape(text, face, direction, false);
        (glyphs, direction)
    }

    fn recycle(&mut self, buffer: Glyphs<'a>) { self.cache.buffer = buffer.0.clear(); }

    fn emit(&mut self, text: &str, _: usize, direction: Direction, buffer: &Glyphs<'a>, range: std::ops::Range<usize>) {
        let face = buffer.1;
        let color = face.color.then(|| parse(&face.instance.data, face.instance.face_index)).flatten();
        let base = text.as_ptr() as usize - self.input.as_ptr() as usize;
        let infos = &buffer.0.glyph_infos()[range.clone()];
        let rtl = match (infos.first(), infos.last()) {
            (Some(a), Some(b)) if a.cluster != b.cluster => a.cluster > b.cluster,
            _ => direction == Direction::RightToLeft,
        };
        for (glyph, pos) in infos.iter().zip(&buffer.0.glyph_positions()[range]) {
            let advance = pos.x_advance as f32 / face.em * self.size;
            let id = glyph.glyph_id as u16;
            // DrawText inks an unresolved glyph on the primary face but keeps
            // the final fallback's advance.
            let ink = if id == 0 { &self.style.faces[0] } else { face };
            let paint = color.as_ref().map_or(GlyphPaint::Outline, |face| glyph_paint(face, id));
            self.result.push(&ink.resolved, rtl, self.row, ShapedGlyph {
                id, cluster: base + glyph.cluster as usize, advance, paint,
                x: self.width + pos.x_offset as f32 / face.em * self.size,
                y: -(pos.y_offset as f32) / face.em * self.size,
            });
            self.width += advance;
        }
    }
}

#[cfg(test)]
#[path = "shaper_catalog_tests.rs"]
mod tests;

#[cfg(test)]
mod on_demand_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn face(path: &str) -> FontFaceBytes {
        let data = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets/resources").join(path))
            .expect("workspace font fixture");
        FontFaceBytes { data: data.into(), face_index: 0, weight: 400, italic: false, family_lower: "fixture".into() }
    }

    const CJK: &str = "LXGWWenKaiRegular.ttf";
    const EMOJI: &str = "NotoColorEmoji.ttf";

    fn cjk_draws(ch: char) -> bool { matches!(ch as u32, 0x2100..=0x9fff) }
    fn emoji_draws(ch: char) -> bool { matches!(ch as u32, 0x2600..=0x27bf | 0x1f000..=0x1faff) }

    /// A face text waits for however long its file takes: no result depends on the machine.
    fn patient(color: bool, load: FaceLoader) -> OnDemandFace {
        let draws = if color { emoji_draws } else { cjk_draws };
        OnDemandFace { patience: Duration::from_secs(60), ..OnDemandFace::new(color, draws, load) }
    }

    /// A catalog over the CJK and emoji faces on demand, and how often each was read.
    fn on_demand(order: FallbackOrder) -> (Arc<ShaperCatalog>, [Arc<AtomicUsize>; 2]) {
        let bundled = face("IBMPlexSans-Text.ttf");
        let catalog = ShaperCatalog::new(std::array::from_fn(|_| bundled.clone()), order);
        let reads = [Arc::<AtomicUsize>::default(), Arc::default()];
        let faces = [(CJK, false), (EMOJI, true)].into_iter().zip(&reads).map(|((path, color), reads)| {
            let reads = reads.clone();
            patient(color, Box::new(move || { reads.fetch_add(1, Ordering::Relaxed); Some(face(path)) }))
        }).collect();
        catalog.set_on_demand_fallbacks(faces);
        (catalog, reads)
    }

    fn counts(reads: &[Arc<AtomicUsize>; 2]) -> [usize; 2] { reads.each_ref().map(|n| n.load(Ordering::Relaxed)) }

    #[test]
    fn latin_text_reads_no_fallback_and_each_script_reads_only_its_own_once() {
        let (catalog, reads) = on_demand(FallbackOrder::BundledFirst);
        let mut site = SiteTextMeasurer::new(catalog.clone());
        let spec = FontSpec::default();
        for text in ["Hello, world 0123", "office caf\u{e9} na\u{ef}ve", "a\u{a0}b"] {
            assert!(site.measure_width(&spec, text) > 0.0);
            site.font_metrics(&FontSpec { weight: 700, ..spec.clone() });
        }
        assert_eq!(counts(&reads), [0, 0], "covered text opens no fallback");
        assert!(catalog.fallback_wait().is_zero());
        assert_eq!(site.faces.entries.len(), 1, "nor makes shaping tables for one");
        assert!(!site.shape_text(&spec, "\u{1f680}").missing);
        assert_eq!(counts(&reads), [0, 1], "emoji do not read the CJK face");
        assert!(!site.shape_text(&spec, "\u{4e2d}\u{6587}").missing);
        assert_eq!(counts(&reads), [1, 1]);
        let waited = catalog.fallback_wait();
        let mut other = SiteTextMeasurer::new(catalog.clone());
        assert!(!other.shape_text(&spec, "A\u{4e2d}\u{1f680}").missing);
        assert_eq!(catalog.fallback_faces().len(), 2);
        assert_eq!(counts(&reads), [1, 1], "sites share the faces read");
        assert_eq!(catalog.fallback_wait(), waited, "and wait for them once");
    }

    #[test]
    fn a_page_with_ideographs_has_their_face_opened_once_ahead_of_its_text() {
        let (catalog, reads) = on_demand(FallbackOrder::BundledFirst);
        for _ in 0..3 { catalog.prepare_ideographs(); }
        // Text joins the open under way, or finds it done.
        assert!(!SiteTextMeasurer::new(catalog.clone()).shape_text(&FontSpec::default(), "\u{4e2d}").missing);
        assert_eq!(counts(&reads), [1, 0]);
        let (catalog, _) = on_demand(FallbackOrder::SystemFirst);
        catalog.prepare_ideographs();
        assert!(matches!(&*catalog.fallbacks.read().unwrap(), Fallbacks::OnDemand(faces) if matches!(*faces[0].opening.lock().unwrap(), Opening::NotStarted)));
    }

    #[test]
    fn on_demand_faces_shape_as_the_same_faces_held() {
        for order in [FallbackOrder::BundledFirst, FallbackOrder::SystemFirst] {
            let (lazy, reads) = on_demand(order);
            let held = ShaperCatalog::new(lazy.bundled_faces().clone(), order);
            held.set_fallback_faces(vec![face(CJK), face(EMOJI)]);
            for catalog in [&lazy, &held] {
                let script: Arc<[ScriptFace]> = [ScriptFace { face: face("LiberationMono-Regular.ttf"), settings: Arc::default() }].into();
                catalog.set_script_faces([script.clone(), script]);
            }
            let (mut lazy, mut held) = (SiteTextMeasurer::new(lazy), SiteTextMeasurer::new(held));
            // Text neither face draws reads neither. It misses as it does over the held faces, which
            // give their own advance to a missing glyph where they end the chain.
            for text in ["\u{10ffff}", "\u{627}\u{644}", "a\tb"] {
                let (a, b) = (lazy.shape_text(&FontSpec::default(), text), held.shape_text(&FontSpec::default(), text));
                assert!(a.missing && b.missing && a.glyphs.iter().map(|g| g.id).eq(b.glyphs.iter().map(|g| g.id)), "{order:?} {text:?}");
                assert!(order == FallbackOrder::SystemFirst || a.width == b.width, "{order:?} {text:?}");
            }
            assert_eq!(counts(&reads), [0, 0]);
            for text in ["plain", "\u{4e2d}\u{6587}", "A\u{4e2d}\u{1f680}V", "\u{1f1f3}\u{1f1f1}", "\u{2744}\u{fe0f}", "\u{5d0} \u{2192} x"] {
                for spec in [FontSpec::default(), FontSpec { letter_spacing: 2.0, weight: 700, ..Default::default() }] {
                    let (a, b) = (lazy.shape_text(&spec, text), held.shape_text(&spec, text));
                    assert_eq!((a.width, a.missing, &a.glyphs), (b.width, b.missing, &b.glyphs), "{order:?} {text:?}");
                    assert_eq!(a.runs.iter().map(|r| (&r.face, r.rtl)).collect::<Vec<_>>(), b.runs.iter().map(|r| (&r.face, r.rtl)).collect::<Vec<_>>());
                    assert_eq!(lazy.font_metrics(&spec), held.font_metrics(&spec));
                }
            }
        }
    }

    #[test]
    fn a_slow_file_holds_text_up_no_longer_than_the_patience_and_brings_a_generation() {
        let bundled = face("IBMPlexSans-Text.ttf");
        let catalog = ShaperCatalog::new(std::array::from_fn(|_| bundled.clone()), FallbackOrder::BundledFirst);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let slow = OnDemandFace::new(false, cjk_draws, Box::new(move || { held.lock().unwrap().recv().ok()?; Some(face(CJK)) }));
        catalog.set_on_demand_fallbacks(vec![OnDemandFace { patience: Duration::from_millis(5), ..slow }]);
        let (arrived, arrivals) = std::sync::mpsc::channel();
        catalog.set_arrival_hook(Arc::new(move || arrived.send(()).unwrap()));
        let (mut site, spec) = (SiteTextMeasurer::new(catalog.clone()), FontSpec::default());
        let without = site.shape_text(&spec, "\u{4e2d}\u{6587}");
        assert!(without.missing && !site.catalog_generation_changed());
        assert!(Arc::ptr_eq(&without, &site.shape_text(&spec, "\u{4e2d}\u{6587}")), "the page lays out without the face");
        let waited = catalog.fallback_wait();
        assert!(waited >= Duration::from_millis(4), "text waited {waited:?}");
        release.send(()).unwrap();
        arrivals.recv_timeout(Duration::from_secs(60)).expect("the file's arrival is announced");
        assert!(site.catalog_generation_changed() && site.sync_generation());
        assert!(!site.shape_text(&spec, "\u{4e2d}\u{6587}").missing);
        assert!(arrivals.try_recv().is_err() && !site.catalog_generation_changed(), "once");
    }

    #[test]
    fn a_file_that_arrives_before_its_text_changes_no_generation() {
        let (catalog, _) = on_demand(FallbackOrder::BundledFirst);
        catalog.set_arrival_hook(Arc::new(|| panic!("no text missed the face")));
        let generation = catalog.generation();
        catalog.prepare_ideographs();
        assert!(!SiteTextMeasurer::new(catalog.clone()).shape_text(&FontSpec::default(), "\u{4e2d}").missing);
        assert_eq!(catalog.generation(), generation);
    }

    #[test]
    fn an_unreadable_fallback_shapes_as_if_it_were_absent() {
        let bundled = face("IBMPlexSans-Text.ttf");
        let plain = ShaperCatalog::new(std::array::from_fn(|_| bundled.clone()), FallbackOrder::BundledFirst);
        let broken = ShaperCatalog::new(std::array::from_fn(|_| bundled.clone()), FallbackOrder::BundledFirst);
        broken.set_on_demand_fallbacks(vec![patient(false, Box::new(|| None)),
            patient(true, Box::new(|| Some(FontFaceBytes::empty("broken"))))]);
        let (mut plain, mut broken) = (SiteTextMeasurer::new(plain), SiteTextMeasurer::new(broken));
        for text in ["A\u{4e2d}b", "\u{1f680}", "plain"] {
            let (a, b) = (plain.shape_text(&FontSpec::default(), text), broken.shape_text(&FontSpec::default(), text));
            assert_eq!((a.width, a.missing, &a.glyphs), (b.width, b.missing, &b.glyphs), "{text:?}");
        }
        // Without a usable bundled face the readable fallbacks give the metrics.
        let bare = ShaperCatalog::new(std::array::from_fn(|_| FontFaceBytes::empty("")), FallbackOrder::BundledFirst);
        bare.set_on_demand_fallbacks(vec![patient(false, Box::new(|| Some(face("LiberationMono-Regular.ttf"))))]);
        let mut bare = SiteTextMeasurer::new(bare);
        assert!(bare.measure_width(&FontSpec::default(), "abc") > 0.0);
        assert!(bare.font_metrics(&FontSpec::default()).ascent > 0.0);
    }
}
