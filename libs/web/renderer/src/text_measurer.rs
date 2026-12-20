//! Web fonts on Makepad's text stack: `WebFonts` turns a CSS `FontSpec` into a Makepad
//! `TextStyle`, and `MakepadTextMeasurer` answers layout's questions with the same shaper,
//! fallback chain and caches that later draw the text, so a measured run and a drawn run agree.
//!
//! Units: a `FontSpec` is in CSS px and Makepad's `TextStyle::font_size` is in points, 72 to the
//! inch against CSS's 96, so the size handed over is `size_px * 0.75`. The layouter's descender
//! is negative (OpenType); `FontMetrics::descent` is positive.
//!
//! Families: the generic keywords map onto the bundled faces (IBM Plex Sans in four styles,
//! Liberation Mono). A named family is looked up among the installed fonts, the bundled face
//! behind it: a family that is not installed draws with the next one in the list, glyph by glyph,
//! as CSS has it. The installed-font lookup runs in the background, so a named family can measure
//! with its fallback on the first frames; `WebFonts::generation` changes when a family's faces
//! do, and a layout made before that is stale.
//!
//! Cost: a style is built once per distinct (families, weight, italic) and cached; measuring is
//! one shaping pass per distinct (style, size, text), cached by the layouter's LRU.
#![forbid(unsafe_code)]

use crate::{wt, WebResourceStore};
use crate::font_catalog::shaping::{Generations, ShapedText, ShapedGlyph, ResolvedFace};
use crate::font_catalog::{glyph_paint, face_id};
use std::sync::Arc;
use makepad_widgets::makepad_draw::text::{font::{Font, FontId}, font_family::FontFamilyId, fonts::Fonts, layouter::LaidoutText};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hash, Hasher};
use std::rc::Rc;
use std::task::Poll;

/// CSS px to typographic points.
pub const PT_PER_CSS_PX: f32 = 0.75;

pub(crate) const MAX_STYLE_CACHE: usize = 512;
pub(crate) const MAX_METRICS_CACHE: usize = 512;

#[derive(Clone, Copy, Default)]
pub(crate) struct FnvBuildHasher;

pub(crate) struct FnvHasher(u64);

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
pub(crate) fn font_hash(font: &wt::FontSpec) -> u64 {
    let mut h = FnvBuildHasher.build_hasher();
    font.families.hash(&mut h);
    font.size_px.to_bits().hash(&mut h);
    font.weight.hash(&mut h);
    font.italic.hash(&mut h);
    font.letter_spacing.to_bits().hash(&mut h);
    font.word_spacing.to_bits().hash(&mut h);
    h.finish()
}

pub(crate) trait StyleKey {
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
pub(crate) struct OwnedStyleKey {
    families: wt::text::FontFamilies,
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

pub(crate) struct BorrowedStyleKey<'a> {
    families: &'a wt::text::FontFamilies,
    weight: u16,
    italic: bool,
    opsz_display: bool,
    res_fonts_gen: u64,
}

impl<'a> BorrowedStyleKey<'a> {
    pub(crate) fn new(font: &'a wt::FontSpec, res_fonts_gen: u64) -> Self {
        Self { families: &font.families, weight: font.weight, italic: font.italic,
            opsz_display: font.size_px.is_finite() && font.size_px >= 20.0, res_fonts_gen }
    }

    pub(crate) fn owned(&self) -> OwnedStyleKey {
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

pub(crate) type ShapeCache<K> = crate::font_catalog::shaping::ShapeCache<K, FnvBuildHasher>;

/// Splits `text` into word-spacing units: contiguous non-space runs `(seg, false)` and individual
/// space separators `(seg, true)` (`' '` or U+00A0). Preserves intra-word kerning and ligatures
/// when only `word-spacing` is active (CSS Text 3 §8.1).
pub(crate) fn word_spacing_segments(text: &str) -> impl Iterator<Item = (&str, bool)> {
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
pub(crate) fn width_with_spacing(font: &wt::FontSpec, text: &str, mut width: impl FnMut(&str) -> f32) -> f32 {
    if font.letter_spacing.is_finite() && font.letter_spacing != 0.0 {
        // CSS Text 3 §8.2: non-zero letter-spacing disables cross-cluster ligatures/kerning;
        // measure cluster-by-cluster so layout and GPU rendering match exactly.
        wt::spacing_clusters(text)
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

script_mod! {
    use mod.prelude.widgets_internal.*

    // Bundled faces and page-provided webfonts use their own ascender.
    set_type_default() do #(WebFonts::script_api(vm)){
        sans: TextStyle{
            line_spacing: 1.0
            font_family: FontFamily{
                latin := FontMember{res: crate_resource("makepad_widgets:resources/IBMPlexSans-Text.ttf") asc: 0.0 desc: 0.0}
            }
        }
        sans_bold: TextStyle{
            line_spacing: 1.0
            font_family: FontFamily{
                latin := FontMember{res: crate_resource("makepad_widgets:resources/IBMPlexSans-SemiBold.ttf") asc: 0.0 desc: 0.0}
            }
        }
        sans_italic: TextStyle{
            line_spacing: 1.0
            font_family: FontFamily{
                latin := FontMember{res: crate_resource("makepad_widgets:resources/IBMPlexSans-Italic.ttf") asc: 0.0 desc: 0.0}
            }
        }
        sans_bold_italic: TextStyle{
            line_spacing: 1.0
            font_family: FontFamily{
                latin := FontMember{res: crate_resource("makepad_widgets:resources/IBMPlexSans-BoldItalic.ttf") asc: 0.0 desc: 0.0}
            }
        }
        mono: TextStyle{
            line_spacing: 1.0
            font_family: FontFamily{
                latin := FontMember{res: crate_resource("makepad_widgets:resources/LiberationMono-Regular.ttf") asc: 0.0 desc: 0.0}
            }
        }
    }
}

/// The text styles web content draws with. See the module comment.
#[derive(Script, ScriptHook)]
pub struct WebFonts {
    #[live]
    pub sans: TextStyle,
    #[live]
    pub sans_bold: TextStyle,
    #[live]
    pub sans_italic: TextStyle,
    #[live]
    pub sans_bold_italic: TextStyle,
    #[live]
    pub mono: TextStyle,
    /// Lays text out for measuring; never draws.
    #[live]
    measure_text: DrawText,
    #[rust(Generations::new(MAX_STYLE_CACHE))]
    named: Generations<NamedKey, TextStyle>,
    #[rust(Generations::new(MAX_STYLE_CACHE))]
    web_styles: Generations<(Vec<FontId>, NamedKey), TextStyle>,
    /// Fast style cache keyed directly by raw `FontSpec` fields + store font generation.
    #[rust(Generations::new(MAX_STYLE_CACHE))]
    style_cache: Generations<OwnedStyleKey, TextStyle, FnvBuildHasher>,
    /// Cached font metrics for settled families, invalidated on font/resource generation changes.
    #[rust(Generations::new(MAX_METRICS_CACHE))]
    metrics_cache: Generations<(FontFamilyId, u32), wt::FontMetrics, FnvBuildHasher>,
    /// Cached unwrapped text advances for settled families, invalidated on generation changes.
    #[rust]
    width_cache: ShapeCache<(FontFamilyId, u32)>,
    #[rust]
    draw_faces: HashMap<FontId, Arc<ResolvedFace>>,
    #[rust]
    measure_gen: (u64, u64),
    /// Lookups that hit and missed the width, metrics and style caches, since creation.
    #[rust]
    cache_stats: [[u64; 2]; 3],
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NamedKey {
    names: Vec<String>,
    mono: bool,
    weight: u16,
    italic: bool,
    /// The display optical size (20 px and up) rather than the text one.
    opsz_display: bool,
}

/// An installed face before a webfont needs its FontId in the ordered prefix.
/// A family containing just that system member uses the draw layer's usual async lookup.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PrefixFace {
    name: String,
    weight: u16,
    italic: bool,
    opsz_display: bool,
}

#[derive(Default)]
struct PrefixFaces {
    pending: HashMap<PrefixFace, TextStyle>,
    settled: HashMap<PrefixFace, Option<Rc<Font>>>,
}

impl PrefixFace {
    fn resolve(self, cx: &mut Cx) -> Poll<Option<FontId>> {
        self.resolve_font(cx).map(|font| font.map(|f| f.id()))
    }

    fn resolve_font(self, cx: &mut Cx) -> Poll<Option<Rc<Font>>> {
        let faces = PrefixFaces::get(cx);
        if let Some(font) = faces.settled.get(&self) { return Poll::Ready(font.clone()); }
        if faces.pending.contains_key(&self) { return Poll::Pending; }

        let name = self.name.clone();
        let asc = system_font_ascent_fudge_in_ems(&name);
        let weight = self.weight as f32;
        let italic = self.italic;
        let axes = if self.opsz_display { "opsz 28" } else { "opsz 17" };
        let style = cx.with_vm(|vm| {
            let value = script_eval!(vm, {
                use mod.prelude.widgets_internal.*
                TextStyle{font_family: FontFamily{
                    face := FontMember{system: #(name) asc: #(asc) weight: #(weight) italic: #(italic) axes: #(axes)}
                }}
            });
            TextStyle::script_from_value(vm, value)
        });
        PrefixFaces::collect(cx, self, style)
    }
}

impl PrefixFaces {
    fn get(cx: &mut Cx) -> &mut Self {
        if !cx.has_global::<Self>() {
            cx.signal_hooks.push(Self::on_signal);
        }
        cx.global::<Self>()
    }

    fn collect(cx: &mut Cx, key: PrefixFace, style: TextStyle) -> Poll<Option<Rc<Font>>> {
        style.ensure_fonts_loaded(cx);
        let family = style.font_family_id();
        let mut fonts = cx.get_global::<Rc<RefCell<Fonts>>>().borrow_mut();
        if fonts.is_font_family_loading(family) {
            drop(fonts);
            cx.get_global::<Self>().pending.insert(key, style);
            return Poll::Pending;
        }
        // Only the explicit face is eager. An unavailable face leaves the family empty.
        let font = fonts.get_or_load_font_family(family).fonts().first().cloned();
        drop(fonts);
        const MAX_SETTLED_PREFIX_FACES: usize = 256;
        let faces = cx.get_global::<Self>();
        if faces.settled.len() >= MAX_SETTLED_PREFIX_FACES {
            faces.settled.retain(|_, v| v.is_some());
            if faces.settled.len() >= MAX_SETTLED_PREFIX_FACES {
                faces.settled.clear();
            }
        }
        faces.settled.insert(key, font.clone());
        Poll::Ready(font)
    }

    fn on_signal(cx: &mut Cx) {
        // Completing a family advances the same font generation that invalidates painted text.
        let mut face_arrived = false;
        for (key, style) in std::mem::take(&mut cx.get_global::<Self>().pending) {
            face_arrived |= matches!(Self::collect(cx, key, style), Poll::Ready(Some(_)));
        }
        if face_arrived { cx.redraw_all(); }
    }
}

/// What a family list asks for: the named families to try, in order, and the bundled face
/// behind them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FamilyChoice {
    pub names: Vec<String>,
    pub mono: bool,
}

pub(crate) fn family_name(family: &str) -> &str {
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

/// Keep the entire installed-family tail in CSS order. No user-provided
/// family or unbounded slot number is interned as a script identifier.
fn named_text_style(vm: &mut ScriptVm, key: &NamedKey) -> TextStyle {
    let member_proto = script_eval!(vm, { mod.text.FontMember });
    let family_proto = script_eval!(vm, { mod.text.FontFamily });
    let family = vm.new_with_proto(family_proto);
    let axes = vm.new_string(if key.opsz_display { "opsz 28" } else { "opsz 17" });
    for name in &key.names {
        let member = vm.new_with_proto(member_proto);
        let system = vm.new_string(name);
        vm.set_value(member, id!(system), system);
        vm.set_value(member, id!(asc), system_font_ascent_fudge_in_ems(name) as f64);
        vm.set_value(member, id!(weight), key.weight as f64);
        vm.set_value(member, id!(italic), key.italic);
        vm.set_value(member, id!(axes), axes);
        vm.vec_push(family, ScriptValue::NIL, member);
    }
    let path = match (key.mono, key.weight >= 600, key.italic) {
        (true, _, _) => "makepad_widgets/resources/LiberationMono-Regular.ttf",
        (false, false, false) => "makepad_widgets/resources/IBMPlexSans-Text.ttf",
        (false, true, false) => "makepad_widgets/resources/IBMPlexSans-SemiBold.ttf",
        (false, false, true) => "makepad_widgets/resources/IBMPlexSans-Italic.ttf",
        (false, true, true) => "makepad_widgets/resources/IBMPlexSans-BoldItalic.ttf",
    };
    let latin = vm.new_with_proto(member_proto);
    let resource = makepad_widgets::makepad_platform::script::res::register_crate_resource_path(vm, path);
    vm.set_value(latin, id!(res), resource);
    vm.set_value(latin, id!(asc), 0.0);
    vm.set_value(latin, id!(desc), 0.0);
    vm.vec_push(family, id!(latin), latin);
    let value = script_eval!(vm, {
        use mod.prelude.widgets_internal.*
        TextStyle{line_spacing: 1.0 font_family: #(family)}
    });
    TextStyle::script_from_value(vm, value)
}

impl WebFonts {
    /// The stock fonts, for a host that measures without a `WebSurface`.
    pub fn new(cx: &mut Cx) -> Self {
        cx.with_vm(|vm| Self::script_new_with_default(vm))
    }

    pub(crate) fn bundled_styles(&self) -> [&TextStyle; 5] {
        [&self.sans, &self.sans_bold, &self.sans_italic, &self.sans_bold_italic, &self.mono]
    }

    pub(crate) fn resolved_system_face(cx: &mut Cx, name: String, weight: u16, italic: bool) -> Poll<Option<Rc<Font>>> {
        PrefixFace { name, weight, italic, opsz_display: false }.resolve_font(cx)
    }

    fn bundled(&self, mono: bool, bold: bool, italic: bool) -> &TextStyle {
        match (mono, bold, italic) {
            (true, _, _) => &self.mono,
            (false, false, false) => &self.sans,
            (false, true, false) => &self.sans_bold,
            (false, false, true) => &self.sans_italic,
            (false, true, true) => &self.sans_bold_italic,
        }
    }

    fn named_style(&mut self, cx: &mut Cx, key: &NamedKey) -> TextStyle {
        if let Some(style) = self.named.get(key) {
            return style.clone();
        }
        let style = cx.with_vm(|vm| named_text_style(vm, key));
        self.named.insert(key.clone(), style.clone(), 1);
        style
    }

    pub fn style_for(&mut self, cx: &mut Cx, font: &wt::FontSpec) -> TextStyle {
        self.resolve_style(cx, font, None)
    }

    pub fn style_for_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: &WebResourceStore) -> TextStyle {
        self.resolve_style(cx, font, Some(res))
    }

    fn insert_style_cache(
        &mut self,
        cx: &mut Cx,
        font: &wt::FontSpec,
        res: Option<&WebResourceStore>,
        opsz_display: bool,
        res_fonts_gen: u64,
    ) -> TextStyle {
        let choice = choose_families(&font.families[..]);
        let mut settled = true;
        let style = if choice.names.is_empty() {
            self.bundled(choice.mono, font.weight >= 600, font.italic).clone()
        } else {
            let matches = res.map_or_else(Vec::new, |r| r.matching_names_with_cx(cx, &choice.names, font));
            let prefix_len = matches.last().map_or(0, |&(slot, _)| slot + 1);
            let mut matches = matches.into_iter().peekable();
            let mut ids = Vec::new();
            let mut families = choice.names.into_iter();
            for (slot, name) in families.by_ref().take(prefix_len).enumerate() {
                if matches.peek().is_some_and(|&(web_slot, _)| web_slot == slot) {
                    while let Some((_, id)) = matches.next_if(|&(web_slot, _)| web_slot == slot) {
                        ids.push(id);
                    }
                } else {
                    let face = PrefixFace { name, weight: font.weight, italic: font.italic, opsz_display };
                    match face.resolve(cx) {
                        Poll::Ready(Some(id)) => ids.push(id),
                        Poll::Ready(None) => {}
                        Poll::Pending => settled = false,
                    }
                }
            }
            let names = families.collect();
            let key = NamedKey { names, mono: choice.mono, weight: font.weight, italic: font.italic, opsz_display };
            if ids.is_empty() {
                self.named_style(cx, &key)
            } else {
                let key = (ids, key);
                if let Some(style) = self.web_styles.get(&key) {
                    style.clone()
                } else {
                    let mut style = if key.1.names.is_empty() {
                        self.bundled(choice.mono, font.weight >= 600, font.italic).clone()
                    } else {
                        self.named_style(cx, &key.1)
                    };
                    style.font_family = style.font_family.with_prepended_fonts(&key.0);
                    self.web_styles.insert(key, style.clone(), 1);
                    style
                }
            }
        };
        // Rebuild the prefix when an earlier installed face finishes loading.
        if !settled { return style; }
        let owned = BorrowedStyleKey::new(font, res_fonts_gen).owned();
        self.style_cache.insert(owned, style.clone(), 1);
        style
    }

    fn resolve_family_id(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: Option<&WebResourceStore>) -> (FontFamilyId, f32) {
        let size_px = if font.size_px.is_finite() { font.size_px.max(0.0) } else { 0.0 };
        let opsz_display = size_px >= 20.0;
        let res_fonts_gen = res.filter(|r| r.has_fonts()).map_or(0, |r| r.fonts_generation());
        let lookup = BorrowedStyleKey::new(font, res_fonts_gen);
        if let Some(style) = self.style_cache.get(&lookup as &dyn StyleKey) {
            self.cache_stats[2][0] += 1;
            return (style.font_family_id(), size_px);
        }
        self.cache_stats[2][1] += 1;
        let style = self.insert_style_cache(cx, font, res, opsz_display, res_fonts_gen);
        self.sync_measure_cache(cx); // Resolving a new variable face can advance the generation.
        (style.font_family_id(), size_px)
    }

    fn resolve_style(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: Option<&WebResourceStore>) -> TextStyle {
        let size_px = if font.size_px.is_finite() { font.size_px.max(0.0) } else { 0.0 };
        let opsz_display = size_px >= 20.0;
        let res_fonts_gen = res.filter(|r| r.has_fonts()).map_or(0, |r| r.fonts_generation());
        let lookup = BorrowedStyleKey::new(font, res_fonts_gen);
        let mut style = if let Some(cached) = self.style_cache.get(&lookup as &dyn StyleKey) {
            self.cache_stats[2][0] += 1;
            cached.clone()
        } else {
            self.cache_stats[2][1] += 1;
            self.insert_style_cache(cx, font, res, opsz_display, res_fonts_gen)
        };
        style.font_size = size_px * PT_PER_CSS_PX;
        style.line_spacing = 1.0;
        style
    }

    /// Syncs `Fonts` generation once at the start of a paint frame.
    pub(crate) fn sync_for_frame(&mut self, cx: &mut Cx) {
        self.sync_measure_cache(cx);
    }

    /// Measures `text` assuming `sync_for_frame` already ran in this frame and
    /// `family_id` was resolved via `TextStyleCacheEntry`. `None` resolves it here.
    pub(crate) fn width_pre_resolved(
        &mut self,
        cx: &mut Cx,
        family_id: Option<FontFamilyId>,
        font: &wt::FontSpec,
        text: &str,
        res: Option<&WebResourceStore>,
    ) -> f32 {
        if text.is_empty() || !font.size_px.is_finite() || font.size_px <= 0.0 {
            return 0.0;
        }
        let (family_id, size_px) = match family_id {
            Some(id) => (id, font.size_px),
            None => self.resolve_family_id(cx, font, res),
        };
        self.width_resolved(cx, font, text, res, family_id, size_px)
    }

    /// [`Self::metrics_with`] for a family resolved via `TextStyleCacheEntry`, under the same
    /// frame-start sync as [`Self::width_pre_resolved`].
    pub(crate) fn metrics_pre_resolved(
        &mut self,
        cx: &mut Cx,
        family_id: Option<FontFamilyId>,
        font: &wt::FontSpec,
        res: Option<&WebResourceStore>,
    ) -> wt::FontMetrics {
        if !font.size_px.is_finite() || font.size_px <= 0.0 {
            return wt::FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
        }
        let (family_id, size_px) = match family_id {
            Some(id) => (id, font.size_px),
            None => self.resolve_family_id(cx, font, res),
        };
        self.metrics_resolved(cx, font, res, family_id, size_px)
    }

    fn sync_measure_cache(&mut self, cx: &mut Cx) {
        let gen = (Self::generation(cx), cx.script_resource_generation());
        if self.measure_gen != gen {
            self.measure_gen = gen;
            self.metrics_cache.clear();
            self.width_cache.clear();
            self.draw_faces.clear();
        }
    }

    fn is_family_loading(cx: &Cx, family_id: FontFamilyId) -> bool {
        cx.get_global_ref::<Rc<RefCell<Fonts>>>()
            .is_none_or(|fonts| fonts.borrow().is_font_family_loading(family_id))
    }

    /// `text` shaped as one unwrapped line in `font`.
    pub fn layout(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str) -> Rc<LaidoutText> {
        self.measure_text.text_style = self.style_for(cx, font);
        self.measure_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text)
    }

    pub fn layout_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str, res: &WebResourceStore) -> Rc<LaidoutText> {
        self.measure_text.text_style = self.style_for_with(cx, font, res);
        self.measure_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text)
    }

    /// Cached font metrics for `font` against optional page `@font-face` resources.
    pub fn metrics_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: Option<&WebResourceStore>) -> wt::FontMetrics {
        if !font.size_px.is_finite() || font.size_px <= 0.0 {
            return wt::FontMetrics { ascent: 0.0, descent: 0.0, line_height: 0.0 };
        }
        self.sync_measure_cache(cx);
        let (family_id, size_px) = self.resolve_family_id(cx, font, res);
        self.metrics_resolved(cx, font, res, family_id, size_px)
    }

    fn metrics_resolved(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: Option<&WebResourceStore>, family_id: FontFamilyId, size_px: f32) -> wt::FontMetrics {
        let size_bits = size_px.to_bits();
        if let Some(&metrics) = self.metrics_cache.get(&(family_id, size_bits)) {
            self.cache_stats[1][0] += 1;
            return metrics;
        }
        self.cache_stats[1][1] += 1;
        self.measure_text.text_style = self.resolve_style(cx, font, res);
        let laidout = self.measure_text.layout(cx, 0.0, 0.0, None, false, Align::default(), "x");
        let metrics = match laidout.rows.first() {
            Some(row) => {
                let ascent = row.ascender_in_lpxs.max(0.0);
                let descent = (-row.descender_in_lpxs).max(0.0);
                wt::FontMetrics { ascent, descent, line_height: ascent + descent + row.line_gap_in_lpxs.max(0.0) }
            }
            // No face at all: the proportions of a typical Latin face.
            None => wt::FontMetrics { ascent: size_px * 0.8, descent: size_px * 0.2, line_height: size_px * 1.2 },
        };
        self.sync_measure_cache(cx);
        if !Self::is_family_loading(cx, family_id) && !laidout.rows.is_empty() {
            self.metrics_cache.insert((family_id, size_bits), metrics, 1);
        }
        metrics
    }

    /// The advance of `text` as one unwrapped line, before letter and word spacing. A row's
    /// width counts the white space at its end, which inline layout needs.
    pub fn width_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str, res: Option<&WebResourceStore>) -> f32 {
        if text.is_empty() || !font.size_px.is_finite() || font.size_px <= 0.0 {
            return 0.0;
        }
        self.sync_measure_cache(cx);
        let (family_id, size_px) = self.resolve_family_id(cx, font, res);
        self.width_resolved(cx, font, text, res, family_id, size_px)
    }

    fn width_resolved(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str, res: Option<&WebResourceStore>, family_id: FontFamilyId, size_px: f32) -> f32 {
        let key = (family_id, size_px.to_bits());
        if let Some(shaped) = self.width_cache.get(key, text) {
            self.cache_stats[0][0] += 1;
            return shaped.width;
        }
        self.shape_resolved(cx, font, text, res, key).width
    }

    /// The actual unwrapped DrawText glyph stream, in the same CSS-pixel coordinates
    /// and UTF-8 byte offsets as site layout. Spacing is applied by the caller.
    pub fn shape_text(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str,
        res: Option<&WebResourceStore>) -> Arc<ShapedText> {
        self.sync_measure_cache(cx);
        let (family, size) = self.resolve_family_id(cx, font, res);
        let key = (family, size.to_bits());
        if let Some(shaped) = self.width_cache.get(key, text) {
            self.cache_stats[0][0] += 1;
            return shaped.clone();
        }
        self.shape_resolved(cx, font, text, res, key)
    }

    fn shape_resolved(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str,
        res: Option<&WebResourceStore>, key: (FontFamilyId, u32)) -> Arc<ShapedText> {
        use makepad_widgets::makepad_draw::text::shaper::Direction;
        self.cache_stats[0][1] += 1;
        self.measure_text.text_style = self.resolve_style(cx, font, res);
        let laidout = self.measure_text.layout(cx, 0.0, 0.0, None, false, Align::default(), text);
        self.sync_measure_cache(cx);
        let mut shaped = ShapedText::new(self.measure_gen.0);
        let mut start = 0;
        for (i, row) in laidout.rows.iter().enumerate() {
            shaped.width = shaped.width.max(row.width_in_lpxs);
            for g in &row.glyphs {
                let font = &g.font;
                let face = self.draw_faces.entry(font.id()).or_insert_with(|| Arc::new(ResolvedFace {
                    id: face_id(font.data().as_slice()), index: font.face().index(),
                    variations: font.variation_coords().into(), unicode_ranges: Arc::default(),
                }));
                shaped.push(face, g.direction == Direction::Rtl, i, ShapedGlyph {
                    id: g.id, cluster: start + g.cluster, x: g.origin_in_lpxs.x + g.offset_in_lpxs(),
                    y: g.origin_in_lpxs.y, advance: g.advance_in_lpxs(),
                    paint: font.with_ttf_parser_face(|face| glyph_paint(face, g.id)),
                });
            }
            start += row.text.len();
            if row.newline && start < text.len() {
                let rest = &text[start..];
                start += if rest.starts_with("\r\n") { 2 } else { rest.chars().next().map_or(0, char::len_utf8) };
            }
        }
        shaped.missing = laidout.has_missing_glyph;
        let shaped = Arc::new(shaped);
        if !Self::is_family_loading(cx, key.0) && (!shaped.missing || text.is_ascii()) {
            self.width_cache.insert(key, text, shaped.clone());
        }
        shaped
    }

    /// Hits, misses and entries of the text-width, font-metrics and font-style caches, in that
    /// order. The counts are two integer increments per lookup, always on.
    pub fn cache_counters(&self) -> [crate::perf_stats::CacheHitCounter; 3] {
        let entries = [self.width_cache.len(), self.metrics_cache.len(), self.style_cache.len()];
        std::array::from_fn(|i| crate::perf_stats::CacheHitCounter {
            hits: self.cache_stats[i][0],
            misses: self.cache_stats[i][1],
            entries: entries[i] as u32,
        })
    }

    /// Changes whenever a font family gains or loses a face (an installed font found, a lazy
    /// face loaded). Text measured under another generation may measure differently now.
    pub fn generation(cx: &mut Cx) -> u64 {
        match cx.get_global_ref::<Rc<RefCell<Fonts>>>() {
            Some(fonts) => fonts.borrow().font_family_generation(),
            None => 0,
        }
    }
}

/// `makepad_web_types::TextMeasurer` on the real fonts. It borrows the `Cx` the fonts live in,
/// so it measures on the UI thread; a page session elsewhere reaches it through its channel.
pub struct MakepadTextMeasurer<'a> {
    cx: &'a mut Cx,
    fonts: &'a mut WebFonts,
    resources: Option<&'a WebResourceStore>,
    last_font: Option<HotFont>,
}

struct HotFont {
    last_font_hash: u64,
    last_spec: wt::FontSpec,
    last_resolved_family: FontFamilyId,
}

impl<'a> MakepadTextMeasurer<'a> {
    pub fn new(cx: &'a mut Cx, fonts: &'a mut WebFonts) -> Self {
        fonts.sync_measure_cache(cx);
        Self { cx, fonts, resources: None, last_font: None }
    }

    pub fn with_resources(cx: &'a mut Cx, fonts: &'a mut WebFonts, res: &'a WebResourceStore) -> Self {
        fonts.sync_measure_cache(cx);
        Self { cx, fonts, resources: Some(res), last_font: None }
    }
    fn family(&mut self, font: &wt::FontSpec) -> FontFamilyId {
        // The family selection depends on weight, slant, optical size and the family
        // list. Numeric fields fit in one word. Repeated words never hash family strings.
        let hash = u64::from(font.size_px.to_bits()) | (u64::from(font.weight) << 32)
            | (u64::from(font.italic) << 48);
        if let Some(last) = &self.last_font {
            if last.last_font_hash == hash && last.last_spec.families == font.families {
                return last.last_resolved_family;
            }
        }
        let (family, _) = self.fonts.resolve_family_id(self.cx, font, self.resources);
        self.last_font = Some(HotFont { last_font_hash: hash, last_spec: font.clone(), last_resolved_family: family });
        family
    }

}

impl wt::TextMeasurer for MakepadTextMeasurer<'_> {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics {
        if !font.size_px.is_finite() || font.size_px <= 0. {
            return wt::FontMetrics { ascent: 0., descent: 0., line_height: 0. };
        }
        let family = self.family(font);
        self.fonts.metrics_resolved(self.cx, font, self.resources, family, font.size_px)
    }

    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let valid = font.size_px.is_finite() && font.size_px > 0.;
        let family = valid.then(|| self.family(font));
        width_with_spacing(font, text, |text| family.map_or(0., |id|
            self.fonts.width_resolved(self.cx, font, text, self.resources, id, font.size_px)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
    use std::{fs, path::Path};
    use wt::TextMeasurer;

    fn register(vm: &mut ScriptVm) {
        makepad_widgets::script_mod(vm);
        crate::script_mod(vm);
    }

    fn fixture(path: &str) -> Vec<u8> {
        fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).expect("workspace font fixture")
    }

    const ANTON: &str = "../../../widgets/sheets/resources/Anton-Regular.ttf";
    const LEXEND: &str = "../../../widgets/sheets/resources/LexendZetta-Variable.ttf";
    const MATH: &str = "../../../widgets/resources/NewCMMath-Regular.otf";

    fn width(cx: &mut Cx, fonts: &mut WebFonts, store: &WebResourceStore, spec: &wt::FontSpec) -> f32 {
        MakepadTextMeasurer::with_resources(cx, fonts, store).measure_width(spec, "HELLO WORLD")
    }

    #[test]
    fn long_family_chains_keep_all_installed_and_web_slots() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let mut store = WebResourceStore::new();
            let families: Vec<_> = (0..15).map(|i| format!("Missing{i}")).collect();
            let spec = wt::FontSpec::from_families(families.iter().map(|name| name.as_str().into()).collect());
            let style = fonts.style_for(&mut cx, &spec);
            let members: Vec<_> = style.font_family.member_ids().take(16).collect();
            assert_eq!(members.len(), 16);
            assert_eq!(&members[14..], ["missing14", "latin"]);
            store.put_font(&mut cx, 1, "Missing14", 400, 400, false, vec![], &fixture(ANTON)).unwrap();
            let expected = store.matching_fonts(&spec)[0];
            let line = fonts.layout_with(&mut cx, &spec, "A", &store);
            assert_eq!(line.rows[0].glyphs[0].font.id(), expected);
            store.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn loaded_webfonts_keep_their_css_slots_and_skip_system_lookup() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let mut store = WebResourceStore::new();
            let anton = fixture(ANTON);
            store.put_font(&mut cx, 1, "google sans", 400, 400, false, vec![], &anton).unwrap();
            let spec = wt::FontSpec {
                families: wt::FontSpec::families_from_strs(&["\"Google Sans\"", "Helvetica Neue", "Arial", "sans-serif"]),
                ..Default::default()
            };
            let web = store.matching_fonts(&spec)[0];
            let style = fonts.style_for_with(&mut cx, &spec, &store);
            let key = fonts.named.keys().next().unwrap();
            assert_eq!(key.names.iter().map(String::as_str).collect::<Vec<_>>(),
                ["Helvetica Neue", "Arial"], "only installed fallbacks get system slots");
            let members: Vec<_> = style.font_family.member_ids().take(3).collect();
            assert_eq!(members, [format!("web:{web:?}"), "helvetica neue".into(), "arial".into()]);

            store.put_font(&mut cx, 2, "WebSecond", 400, 400, false, vec![], &anton).unwrap();
            let mixed = wt::FontSpec {
                families: wt::FontSpec::families_from_strs(&["LocalFirst", "WebSecond", "LocalLast"]), ..spec
            };
            let web = store.matching_fonts(&mixed)[0];
            // Supply a known local face when its lookup completes, independent of OS font inventory.
            let local = PrefixFace { name: "LocalFirst".into(), weight: mixed.weight, italic: mixed.italic,
                opsz_display: mixed.size_px >= 20.0 };
            let local_style = fonts.sans.clone();
            PrefixFaces::get(&mut cx).pending.insert(local.clone(), local_style);
            let loading = fonts.layout_with(&mut cx, &mixed, "A", &store);
            assert_eq!(loading.rows[0].glyphs[0].font.id(), web, "WebSecond covers a pending LocalFirst");
            PrefixFaces::on_signal(&mut cx);
            let local_id = cx.get_global::<PrefixFaces>().settled[&local].as_ref().unwrap().id();
            let style = fonts.style_for_with(&mut cx, &mixed, &store);
            let members: Vec<_> = style.font_family.member_ids().take(3).collect();
            assert_eq!(members, [format!("web:{local_id:?}"), format!("web:{web:?}"), "locallast".into()]);
            assert!(fonts.named.keys().any(|key| key.names == ["LocalLast"]));
            let loaded = fonts.layout_with(&mut cx, &mixed, "A", &store);
            assert_eq!(loaded.rows[0].glyphs[0].font.id(), local_id, "LocalFirst wins overlapping coverage");
            cx.get_global::<PrefixFaces>().settled.remove(&local);
            store.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn webfont_put_measure_width_delta_and_remove_rollback() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let mut store = WebResourceStore::new();
            let wide = wt::FontSpec { families: wt::FontSpec::families_from_strs(&["CustomDisplay"]), ..Default::default() };
            let narrow = wt::FontSpec { families: wt::FontSpec::families_from_strs(&["CustomCondensed"]), ..wide.clone() };
            let baseline = width(&mut cx, &mut fonts, &store, &wide);
            assert!(baseline > 0.0, "missing bundled baseline");
            let generation = WebFonts::generation(&mut cx);
            store.put_font(&mut cx, 1, " 'customDISPLAY' ", 100, 900, false, vec![], &fixture(LEXEND)).unwrap();
            assert!(WebFonts::generation(&mut cx) > generation, "registration must invalidate metrics immediately");
            let wide_width = width(&mut cx, &mut fonts, &store, &wide);
            assert!(wide_width > 1.5 * baseline, "Lexend width {wide_width}, bundled {baseline}");
            let large = wt::FontSpec { size_px: wide.size_px * 2.0, ..wide.clone() };
            assert!((width(&mut cx, &mut fonts, &store, &large) - wide_width * 2.0).abs() < 0.01,
                "cached style must use the current CSS size");

            let id = store.matching_fonts(&wide)[0];
            let generation = store.fonts_generation();
            assert!(store.put_font(&mut cx, 1, "CustomDisplay", 400, 400, false, vec![], b"invalid").is_err());
            assert_eq!(store.fonts_generation(), generation, "failed replacement changed the store");
            assert_eq!(store.matching_fonts(&wide), [id], "failed replacement displaced the face");
            store.put_font(&mut cx, 2, "CustomCondensed", 400, 400, false, vec![], &fixture(ANTON)).unwrap();
            let narrow_width = width(&mut cx, &mut fonts, &store, &narrow);
            assert!(narrow_width < 0.85 * baseline, "Anton width {narrow_width}, bundled {baseline}");
            let generation = WebFonts::generation(&mut cx);
            store.remove_font(&mut cx, 1);
            assert!(WebFonts::generation(&mut cx) > generation);
            assert!(!cx.get_global::<Rc<RefCell<Fonts>>>().borrow().is_font_known(id), "loaded face survived removal");
            assert_eq!(width(&mut cx, &mut fonts, &store, &wide), baseline, "removal must restore bundled metrics");
            store.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn webfont_multi_tab_isolation_and_weight_matching() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let (mut a, mut b) = (WebResourceStore::new(), WebResourceStore::new());
            let spec = wt::FontSpec { families: wt::FontSpec::families_from_strs(&[" \"Brand\" "]), ..Default::default() };
            let (anton, lexend) = (fixture(ANTON), fixture(LEXEND));
            a.put_font(&mut cx, 1, "brand", 400, 400, false, vec![], &anton).unwrap();
            b.put_font(&mut cx, 1, "brand", 400, 400, false, vec![], &lexend).unwrap();
            let regular = a.matching_fonts(&spec)[0];
            assert_ne!(b.matching_fonts(&spec)[0], regular, "same handle in two tabs must name distinct faces");
            let narrow = width(&mut cx, &mut fonts, &a, &spec);
            assert!(width(&mut cx, &mut fonts, &b, &spec) > narrow * 1.5);
            assert_eq!(width(&mut cx, &mut fonts, &a, &spec), narrow, "switching tabs polluted the style cache");
            // Anton lacks Cyrillic Zhe. The bundled fallback covers it.
            let layout = fonts.layout_with(&mut cx, &spec, "Ж", &a);
            let glyph = &layout.rows[0].glyphs[0];
            assert_ne!(glyph.id, 0, "missing fallback glyph");
            assert_ne!(glyph.font.id(), regular, "uncovered character stayed in Anton");

            let weight = |w| wt::FontSpec { weight: w, ..spec.clone() };
            a.put_font(&mut cx, 2, "brand", 500, 700, false, vec![], &lexend).unwrap();
            let bold = a.matching_fonts(&weight(700))[0];
            assert_ne!(bold, regular);
            assert_eq!(a.matching_fonts(&weight(450)), [bold], "search up to 500 before smaller weights");
            assert_eq!(a.matching_fonts(&weight(300)), [regular]);
            assert_eq!(a.matching_fonts(&weight(900)), [bold]);
            a.put_font(&mut cx, 3, "brand", 700, 700, true, vec![], &lexend).unwrap();
            let italic = wt::FontSpec { italic: true, ..spec.clone() };
            assert_ne!(a.matching_fonts(&italic)[0], regular, "style outranks weight");
            a.put_font(&mut cx, 4, "brand", 400, 400, false, vec![(65, 90)], &anton).unwrap();
            let subset = a.matching_fonts(&spec)[0];
            assert_eq!(a.matching_fonts(&spec), [subset, regular], "keep every tied subset, latest first");
            a.put_font(&mut cx, 1, "brand", 400, 400, false, vec![], &fixture(MATH)).unwrap();
            let ids = a.matching_fonts(&spec);
            assert_eq!(ids[0], subset, "replacing a handle changed its priority");
            assert_ne!(ids[1], regular, "replacement reused the old ID");
            a.clear_with_cx(&mut cx);
            assert!(a.matching_fonts(&spec).is_empty());
            assert!(width(&mut cx, &mut fonts, &b, &spec) > narrow * 1.5, "closing A affected B");
            b.clear_with_cx(&mut cx);
        });
    }

    #[test]
    fn variable_webfont_applies_css_weight_and_cleans_up_variants() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let mut store = WebResourceStore::new();
            store.put_font(&mut cx, 1, "Variable", 100, 900, false, vec![], &fixture(LEXEND)).unwrap();
            let spec = |weight| wt::FontSpec { families: wt::FontSpec::families_from_strs(&["Variable"]), weight, ..Default::default() };
            let base = store.matching_fonts(&spec(400))[0];
            let mut ids = Vec::new();
            let mut widths = Vec::new();
            for weight in [200, 400, 800] {
                let names = choose_families(&spec(weight).families).names;
                let id = store.matching_names_with_cx(&mut cx, &names, &spec(weight));
                assert_eq!(id.len(), 1, "weight {weight}: {id:?}");
                let [(0, face)] = id[..] else { panic!("unexpected family slots: {id:?}") };
                assert!(!ids.contains(&face) && face != base, "weight {weight} did not get its own instance");
                ids.push(face);
                widths.push(MakepadTextMeasurer::with_resources(&mut cx, &mut fonts, &store)
                    .measure_width(&spec(weight), "HAMBURGEFONTS"));
            }
            assert!(widths[2] > widths[1] && widths[1] > widths[0], "wght does not change the advances: {widths:?}");
            store.remove_font(&mut cx, 1);
            let known = cx.get_global::<Rc<RefCell<Fonts>>>().clone();
            for id in std::iter::once(base).chain(ids) {
                assert!(!known.borrow().is_font_known(id), "face {id:?} survived removal");
            }
        });
    }

    #[test]
    fn bundled_sans_has_zero_ascender_fudge() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let named = wt::FontSpec { families: wt::FontSpec::families_from_strs(&["No Such Family 99a1"]), size_px: 16.0, ..Default::default() };
            let named_style = fonts.style_for(&mut cx, &named);
            for (name, style) in [("sans", &fonts.sans), ("sans_bold", &fonts.sans_bold), ("sans_italic", &fonts.sans_italic),
                    ("sans_bold_italic", &fonts.sans_bold_italic), ("named", &named_style)] {
                assert_eq!(style.font_family.ascender_fudge_in_ems(), 0.0, "{name} carries an ascender fudge");
            }
            // IBM Plex Sans's own ascender is 1025/1000 em; the old fudge made it 14.8 px.
            let sans = wt::FontSpec { size_px: 16.0, ..Default::default() };
            let mut measurer = MakepadTextMeasurer::new(&mut cx, &mut fonts);
            for (name, spec) in [("sans", &sans), ("named fallback", &named)] {
                let ascent = measurer.font_metrics(spec).ascent;
                assert!((ascent - 16.4).abs() <= 0.1, "{name} ascent {ascent}, not the face's own 16.4");
            }
        });
    }
}
