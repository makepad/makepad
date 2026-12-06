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

use crate::{wt, WebResourceStore};
use makepad_widgets::makepad_draw::text::{font::FontId, fonts::Fonts, layouter::LaidoutText};
use makepad_widgets::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// CSS px to typographic points.
pub const PT_PER_CSS_PX: f32 = 0.75;

/// Named families tried before the bundled face. A longer list keeps its first ones.
const MAX_NAMED_FAMILIES: usize = 6;

script_mod! {
    use mod.prelude.widgets_internal.*

    // The bundled faces with their own ascender (no `asc` fudge), as every installed and
    // `@font-face` face has it, so mixed faces share one baseline.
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
    #[rust]
    named: HashMap<NamedKey, TextStyle>,
    #[rust]
    web_styles: HashMap<(Vec<FontId>, NamedKey), TextStyle>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct NamedKey {
    names: [String; MAX_NAMED_FAMILIES],
    mono: bool,
    weight: u16,
    italic: bool,
    /// The display optical size (20 px and up) rather than the text one.
    opsz_display: bool,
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

/// Reads a CSS family list up to its first generic keyword.
pub fn choose_families(families: &[String]) -> FamilyChoice {
    let mut choice = FamilyChoice::default();
    let push = |names: &mut Vec<String>, name: &str| {
        if names.len() < MAX_NAMED_FAMILIES && !names.iter().any(|known| known.eq_ignore_ascii_case(name)) {
            names.push(name.to_string());
        }
    };
    for family in families {
        let name = family_name(family);
        if name.is_empty() {
            continue;
        }
        match name.to_ascii_lowercase().as_str() {
            "monospace" | "ui-monospace" => {
                choice.mono = true;
                break;
            }
            "serif" | "ui-serif" => {
                for serif in ["Times New Roman", "Liberation Serif", "DejaVu Serif"] {
                    push(&mut choice.names, serif);
                }
                break;
            }
            "system-ui" | "-apple-system" | "blinkmacsystemfont" => {
                push(&mut choice.names, "system-ui");
                break;
            }
            "sans-serif" | "ui-sans-serif" | "ui-rounded" | "cursive" | "fantasy" | "emoji" | "math" | "fangsong" => break,
            _ => push(&mut choice.names, name),
        }
    }
    choice
}

/// The named families as installed faces, the bundled face behind them. A variable face with an
/// optical size axis (`opsz`) gets its text master below 20 px and its display master above;
/// a face without one ignores the axis.
macro_rules! named_text_style {
    ($vm:expr, $key:expr, $resource:literal) => {{
        let [n0, n1, n2, n3, n4, n5] = $key.names.clone();
        let weight = $key.weight as f32;
        let italic = $key.italic;
        let axes = if $key.opsz_display { "opsz 28" } else { "opsz 17" };
        let value = script_eval!($vm, {
            use mod.prelude.widgets_internal.*
            TextStyle{
                line_spacing: 1.0
                font_family: FontFamily{
                    n0 := FontMember{system: #(n0) weight: #(weight) italic: #(italic) axes: #(axes)}
                    n1 := FontMember{system: #(n1) weight: #(weight) italic: #(italic) axes: #(axes)}
                    n2 := FontMember{system: #(n2) weight: #(weight) italic: #(italic) axes: #(axes)}
                    n3 := FontMember{system: #(n3) weight: #(weight) italic: #(italic) axes: #(axes)}
                    n4 := FontMember{system: #(n4) weight: #(weight) italic: #(italic) axes: #(axes)}
                    n5 := FontMember{system: #(n5) weight: #(weight) italic: #(italic) axes: #(axes)}
                    latin := FontMember{res: crate_resource($resource) asc: 0.0 desc: 0.0}
                }
            }
        });
        TextStyle::script_from_value($vm, value)
    }};
}

impl WebFonts {
    /// The stock fonts, for a host that measures without a `WebSurface`.
    pub fn new(cx: &mut Cx) -> Self {
        cx.with_vm(|vm| Self::script_new_with_default(vm))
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
        let style = cx.with_vm(|vm| match (key.mono, key.weight >= 600, key.italic) {
            (true, _, _) => named_text_style!(vm, key, "makepad_widgets:resources/LiberationMono-Regular.ttf"),
            (false, false, false) => named_text_style!(vm, key, "makepad_widgets:resources/IBMPlexSans-Text.ttf"),
            (false, true, false) => named_text_style!(vm, key, "makepad_widgets:resources/IBMPlexSans-SemiBold.ttf"),
            (false, false, true) => named_text_style!(vm, key, "makepad_widgets:resources/IBMPlexSans-Italic.ttf"),
            (false, true, true) => named_text_style!(vm, key, "makepad_widgets:resources/IBMPlexSans-BoldItalic.ttf"),
        });
        self.named.insert(key.clone(), style.clone());
        style
    }

    pub fn style_for(&mut self, cx: &mut Cx, font: &wt::FontSpec) -> TextStyle {
        self.resolve_style(cx, font, None)
    }

    pub fn style_for_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: &WebResourceStore) -> TextStyle {
        self.resolve_style(cx, font, Some(res))
    }

    fn resolve_style(&mut self, cx: &mut Cx, font: &wt::FontSpec, res: Option<&WebResourceStore>) -> TextStyle {
        let size_px = if font.size_px.is_finite() { font.size_px.max(0.0) } else { 0.0 };
        let opsz_display = size_px >= 20.0;
        let choice = choose_families(&font.families);
        let mut style = if choice.names.is_empty() {
            self.bundled(choice.mono, font.weight >= 600, font.italic).clone()
        } else {
            let ids = res.map_or_else(Vec::new, |r| r.matching_names_with_cx(cx, &choice.names, font));
            let mut names: [String; MAX_NAMED_FAMILIES] = Default::default();
            for (slot, name) in names.iter_mut().zip(choice.names) {
                *slot = name;
            }
            let key = NamedKey { names, mono: choice.mono, weight: font.weight, italic: font.italic, opsz_display };
            if ids.is_empty() {
                self.named_style(cx, &key)
            } else {
                let key = (ids, key);
                if let Some(style) = self.web_styles.get(&key) {
                    style.clone()
                } else {
                    let mut style = self.named_style(cx, &key.1);
                    style.font_family = style.font_family.with_prepended_fonts(&key.0);
                    const MAX_WEB_STYLES: usize = 256;
                    if self.web_styles.len() >= MAX_WEB_STYLES {
                        self.web_styles.clear();
                    }
                    self.web_styles.insert(key, style.clone());
                    style
                }
            }
        };
        style.font_size = size_px * PT_PER_CSS_PX;
        style.line_spacing = 1.0;
        style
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

    /// The advance of `text` as one unwrapped line, before letter and word spacing. A row's
    /// width counts the white space at its end, which inline layout needs.
    pub fn width_with(&mut self, cx: &mut Cx, font: &wt::FontSpec, text: &str, res: Option<&WebResourceStore>) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let laidout = match res {
            Some(res) => self.layout_with(cx, font, text, res),
            None => self.layout(cx, font, text),
        };
        laidout.rows.iter().map(|row| row.width_in_lpxs).fold(0.0, f32::max)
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
}

impl<'a> MakepadTextMeasurer<'a> {
    pub fn new(cx: &'a mut Cx, fonts: &'a mut WebFonts) -> Self {
        Self { cx, fonts, resources: None }
    }

    pub fn with_resources(cx: &'a mut Cx, fonts: &'a mut WebFonts, res: &'a WebResourceStore) -> Self {
        Self { cx, fonts, resources: Some(res) }
    }

    fn layout(&mut self, font: &wt::FontSpec, text: &str) -> Rc<LaidoutText> {
        match self.resources {
            Some(res) => self.fonts.layout_with(self.cx, font, text, res),
            None => self.fonts.layout(self.cx, font, text),
        }
    }
}

impl wt::TextMeasurer for MakepadTextMeasurer<'_> {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics {
        let laidout = self.layout(font, "x");
        match laidout.rows.first() {
            Some(row) => {
                let ascent = row.ascender_in_lpxs.max(0.0);
                let descent = (-row.descender_in_lpxs).max(0.0);
                wt::FontMetrics { ascent, descent, line_height: ascent + descent + row.line_gap_in_lpxs.max(0.0) }
            }
            // No face at all: the proportions of a typical Latin face.
            None => {
                let size = font.size_px.max(0.0);
                wt::FontMetrics { ascent: size * 0.8, descent: size * 0.2, line_height: size * 1.2 }
            }
        }
    }

    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        self.fonts.width_with(self.cx, font, text, self.resources) + font.spacing(text)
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
    fn webfont_put_measure_width_delta_and_remove_rollback() {
        on_test_cx(|| {
            let mut cx = checkout_test_cx(register);
            let mut fonts = WebFonts::new(&mut cx);
            let mut store = WebResourceStore::new();
            let wide = wt::FontSpec { families: vec!["CustomDisplay".into()], ..Default::default() };
            let narrow = wt::FontSpec { families: vec!["CustomCondensed".into()], ..wide.clone() };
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
            let spec = wt::FontSpec { families: vec![" \"Brand\" ".into()], ..Default::default() };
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
            let spec = |weight| wt::FontSpec { families: vec!["Variable".into()], weight, ..Default::default() };
            let base = store.matching_fonts(&spec(400))[0];
            let mut ids = Vec::new();
            let mut widths = Vec::new();
            for weight in [200, 400, 800] {
                let names = choose_families(&spec(weight).families).names;
                let id = store.matching_names_with_cx(&mut cx, &names, &spec(weight));
                assert_eq!(id.len(), 1, "weight {weight}: {id:?}");
                assert!(!ids.contains(&id[0]) && id[0] != base, "weight {weight} did not get its own instance");
                ids.push(id[0]);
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
            let named = wt::FontSpec { families: vec!["No Such Family 99a1".into()], size_px: 16.0, ..Default::default() };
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
