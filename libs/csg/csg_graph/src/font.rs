//! Shared, thread-safe font discovery and resolution for CAD text (2D preview, mesh extrusion,
//! and exact B-rep extrusion). Supports bundled built-in families (`IBM Plex Sans`, `Liberation Mono`)
//! as well as every installed system font family and its cuts via `makepad-font-core`.

use crate::Font;
use makepad_csg_cad::FontFaceRef;
pub use makepad_font_core::system_fonts::SystemCut;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const IBM_PLEX_SANS_REGULAR: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf");
const IBM_PLEX_SANS_SEMIBOLD: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-SemiBold.ttf");
const IBM_PLEX_SANS_ITALIC: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-Italic.ttf");
const IBM_PLEX_SANS_BOLD_ITALIC: &[u8] = include_bytes!("../../../../widgets/resources/IBMPlexSans-BoldItalic.ttf");
const LIBERATION_MONO_REGULAR: &[u8] = include_bytes!("../../../../widgets/resources/LiberationMono-Regular.ttf");

/// Display name for the default built-in sans family.
pub const BUILTIN_SANS: &str = "IBM Plex Sans";
/// Display name for the default built-in monospace family.
pub const BUILTIN_MONO: &str = "Liberation Mono";

/// Resolved font face bytes, collection face index, and variation axis coordinates.
#[derive(Clone, Debug)]
pub struct ResolvedFont {
    pub bytes: Arc<[u8]>,
    pub index: u32,
    pub variations: Vec<(u32, f32)>,
}

impl ResolvedFont {
    pub fn as_ref(&self) -> FontFaceRef<'_> {
        FontFaceRef {
            bytes: &self.bytes,
            index: self.index,
            variations: &self.variations,
        }
    }
}

fn static_arc(bytes: &'static [u8]) -> Arc<[u8]> {
    static CACHE: OnceLock<Mutex<HashMap<usize, Arc<[u8]>>>> = OnceLock::new();
    let mut map = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap();
    map.entry(bytes.as_ptr() as usize)
        .or_insert_with(|| Arc::from(bytes))
        .clone()
}

fn read_file_cached(path: &Path) -> Option<Arc<[u8]>> {
    static FILES: OnceLock<Mutex<HashMap<PathBuf, Arc<[u8]>>>> = OnceLock::new();
    let key = path.to_path_buf();
    if let Some(found) = FILES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().get(&key).cloned() {
        return Some(found);
    }
    let data = std::fs::read(path).ok()?;
    let arc: Arc<[u8]> = Arc::from(data.into_boxed_slice());
    FILES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().insert(key, arc.clone());
    Some(arc)
}

fn builtin_sans_cut(style: &str, weight: u16, italic: bool) -> ResolvedFont {
    let s = style.trim().to_ascii_lowercase();
    let is_italic = italic || s.contains("italic") || s.contains("oblique");
    let is_bold = weight >= 550 || s.contains("bold") || s.contains("semibold") || s.contains("semi bold") || s.contains("medium") || s.contains("heavy") || s.contains("black");
    let bytes = match (is_italic, is_bold) {
        (true, true) => IBM_PLEX_SANS_BOLD_ITALIC,
        (true, false) => IBM_PLEX_SANS_ITALIC,
        (false, true) => IBM_PLEX_SANS_SEMIBOLD,
        (false, false) => IBM_PLEX_SANS_REGULAR,
    };
    ResolvedFont { bytes: static_arc(bytes), index: 0, variations: Vec::new() }
}

fn builtin_mono_cut() -> ResolvedFont {
    ResolvedFont { bytes: static_arc(LIBERATION_MONO_REGULAR), index: 0, variations: Vec::new() }
}

/// Resolve `font` into cached bytes, collection index, and variable-axis coordinates.
/// Never fails: falls back to bundled `IBM Plex Sans` if a named system font is unavailable.
pub fn resolve(font: &Font) -> ResolvedFont {
    match font {
        Font::Sans => ResolvedFont { bytes: static_arc(IBM_PLEX_SANS_SEMIBOLD), index: 0, variations: Vec::new() },
        Font::Mono => builtin_mono_cut(),
        Font::System { family, style, weight, italic } => {
            static RESOLVED: OnceLock<Mutex<HashMap<Font, ResolvedFont>>> = OnceLock::new();
            if let Some(hit) = RESOLVED.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().get(font).cloned() {
                return hit;
            }
            let fam = family.trim();
            let resolved = if fam.is_empty() || fam.eq_ignore_ascii_case("sans") {
                builtin_sans_cut(style, *weight, *italic)
            } else if fam.eq_ignore_ascii_case("mono") {
                builtin_mono_cut()
            } else if let Some(sys) = makepad_font_core::system_fonts::find_family_style(
                fam,
                (!style.trim().is_empty()).then_some(style.as_str()),
                *weight,
                *italic,
            )
            .and_then(|sf| {
                let bytes = read_file_cached(&sf.path)?;
                let mut variations = Vec::new();
                if let Ok(face) = makepad_font_core::rustybuzz::ttf_parser::Face::parse(&bytes, sf.index) {
                    if face.is_variable() {
                        let wght = makepad_font_core::rustybuzz::ttf_parser::Tag::from_bytes(b"wght");
                        if let Some(axis) = face.variation_axes().into_iter().find(|a| a.tag == wght) {
                            let v = (*weight as f32).clamp(axis.min_value, axis.max_value);
                            variations.push((wght.0, v));
                        }
                    }
                }
                Some(ResolvedFont { bytes, index: sf.index, variations })
            }) {
                sys
            } else if fam.eq_ignore_ascii_case(BUILTIN_SANS) {
                builtin_sans_cut(style, *weight, *italic)
            } else if fam.eq_ignore_ascii_case(BUILTIN_MONO) {
                builtin_mono_cut()
            } else {
                builtin_sans_cut(style, *weight, *italic)
            };
            RESOLVED
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .insert(font.clone(), resolved.clone());
            resolved
        }
    }
}

/// Available font families for the UI dropdown: bundled built-in families first, followed by all
/// installed system families (deduplicated).
pub fn available_families() -> Vec<String> {
    static ALL: OnceLock<Vec<String>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut out = vec![BUILTIN_SANS.to_string(), BUILTIN_MONO.to_string()];
        for fam in makepad_font_core::system_fonts::list_families() {
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&fam)) {
                out.push(fam);
            }
        }
        out
    })
    .clone()
}

/// Available cuts (styles) for `family` (built-in or system-installed). Always returns at least one cut.
pub fn family_cuts(family: &str) -> Vec<SystemCut> {
    let fam = family.trim();
    if fam.is_empty() || fam.eq_ignore_ascii_case("sans") {
        return vec![
            SystemCut { style: "Regular".into(), weight: 400, italic: false },
            SystemCut { style: "SemiBold".into(), weight: 600, italic: false },
            SystemCut { style: "Italic".into(), weight: 400, italic: true },
            SystemCut { style: "Bold Italic".into(), weight: 700, italic: true },
        ];
    }
    if fam.eq_ignore_ascii_case("mono") {
        return vec![SystemCut { style: "Regular".into(), weight: 400, italic: false }];
    }
    let sys = makepad_font_core::system_fonts::family_cuts(fam);
    if !sys.is_empty() {
        return sys;
    }
    if fam.eq_ignore_ascii_case(BUILTIN_SANS) {
        return vec![
            SystemCut { style: "Regular".into(), weight: 400, italic: false },
            SystemCut { style: "SemiBold".into(), weight: 600, italic: false },
            SystemCut { style: "Italic".into(), weight: 400, italic: true },
            SystemCut { style: "Bold Italic".into(), weight: 700, italic: true },
        ];
    }
    if fam.eq_ignore_ascii_case(BUILTIN_MONO) {
        return vec![SystemCut { style: "Regular".into(), weight: 400, italic: false }];
    }
    vec![SystemCut { style: "Regular".into(), weight: 400, italic: false }]
}

/// Pick the cut in `family` closest to `(preferred_style, weight, italic)`.
pub fn best_cut_for(family: &str, preferred_style: &str, weight: u16, italic: bool) -> SystemCut {
    let cuts = family_cuts(family);
    if !preferred_style.trim().is_empty() {
        if let Some(exact) = cuts.iter().find(|c| c.style.eq_ignore_ascii_case(preferred_style.trim())) {
            return exact.clone();
        }
    }
    cuts.into_iter()
        .min_by_key(|c| {
            let it_pen: u32 = if c.italic == italic { 0 } else { 10_000 };
            it_pen + u32::from(c.weight.abs_diff(weight))
        })
        .unwrap_or(SystemCut { style: "Regular".into(), weight: 400, italic: false })
}
