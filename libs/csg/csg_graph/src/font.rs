//! Shared, thread-safe font discovery and resolution for CAD text (2D preview, mesh extrusion,
//! and exact B-rep extrusion). Supports bundled built-in families (`IBM Plex Sans`, `Liberation Mono`)
//! as well as every installed system font family and its cuts via `makepad-font-core`.

use crate::Font;
use makepad_csg_cad::FontFaceRef;
pub use makepad_font_core::system_fonts::SystemCut;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use makepad_font_core::{font_face::FontData, font_files, ttf_parser};

const IBM_PLEX_SANS_REGULAR: &str = "makepad_widgets/resources/IBMPlexSans-Text.ttf";
const IBM_PLEX_SANS_SEMIBOLD: &str = "makepad_widgets/resources/IBMPlexSans-SemiBold.ttf";
const IBM_PLEX_SANS_ITALIC: &str = "makepad_widgets/resources/IBMPlexSans-Italic.ttf";
const IBM_PLEX_SANS_BOLD_ITALIC: &str = "makepad_widgets/resources/IBMPlexSans-BoldItalic.ttf";
const LIBERATION_MONO_REGULAR: &str = "makepad_widgets/resources/LiberationMono-Regular.ttf";

/// Display name for the default built-in sans family.
pub const BUILTIN_SANS: &str = "IBM Plex Sans";
/// Display name for the default built-in monospace family.
pub const BUILTIN_MONO: &str = "Liberation Mono";

/// Resolved font face bytes, collection face index, and variation axis coordinates.
#[derive(Clone, Debug)]
pub struct ResolvedFont {
    pub bytes: FontData,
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

fn builtin(path: &str) -> Result<ResolvedFont, String> {
    Ok(ResolvedFont { bytes: font_files::read(path)?, index: 0, variations: Vec::new() })
}

fn read_file_cached(path: &Path) -> Option<FontData> {
    static FILES: OnceLock<Mutex<HashMap<PathBuf, FontData>>> = OnceLock::new();
    let key = path.to_path_buf();
    if let Some(found) = FILES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().get(&key).cloned() {
        return Some(found);
    }
    let data = FontData::from_file_mmap_or_read(path).ok()?;
    FILES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().insert(key, data.clone());
    Some(data)
}

fn builtin_sans_cut(style: &str, weight: u16, italic: bool) -> Result<ResolvedFont, String> {
    let s = style.trim().to_ascii_lowercase();
    let is_italic = italic || s.contains("italic") || s.contains("oblique");
    let is_bold = weight >= 550 || s.contains("bold") || s.contains("semibold") || s.contains("semi bold") || s.contains("medium") || s.contains("heavy") || s.contains("black");
    let path = match (is_italic, is_bold) {
        (true, true) => IBM_PLEX_SANS_BOLD_ITALIC,
        (true, false) => IBM_PLEX_SANS_ITALIC,
        (false, true) => IBM_PLEX_SANS_SEMIBOLD,
        (false, false) => IBM_PLEX_SANS_REGULAR,
    };
    builtin(path)
}

/// Resolve a face, falling back to a bundled cut if the named system font is unavailable.
/// Bundled faces use the app's runtime resources and may not have been provided yet.
pub fn resolve(font: &Font) -> Result<ResolvedFont, String> {
    match font {
        Font::Sans => builtin(IBM_PLEX_SANS_SEMIBOLD),
        Font::Mono => builtin(LIBERATION_MONO_REGULAR),
        Font::System { family, style, weight, italic } => {
            static RESOLVED: OnceLock<Mutex<HashMap<Font, ResolvedFont>>> = OnceLock::new();
            if let Some(hit) = RESOLVED.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap().get(font).cloned() {
                return Ok(hit);
            }
            let fam = family.trim();
            if fam.is_empty() || fam.eq_ignore_ascii_case("sans") {
                return builtin_sans_cut(style, *weight, *italic);
            }
            if fam.eq_ignore_ascii_case("mono") {
                return builtin(LIBERATION_MONO_REGULAR);
            }
            let Some(resolved) = makepad_font_core::system_fonts::find_family_style(
                fam,
                (!style.trim().is_empty()).then_some(style.as_str()),
                *weight,
                *italic,
            )
            .and_then(|sf| {
                let bytes = read_file_cached(&sf.path)?;
                let mut variations = Vec::new();
                if let Ok(face) = ttf_parser::Face::parse(&bytes, sf.index) {
                    if face.is_variable() {
                        let wght = ttf_parser::Tag::from_bytes(b"wght");
                        if let Some(axis) = face.variation_axes().into_iter().find(|a| a.tag == wght) {
                            let v = (*weight as f32).clamp(axis.min_value, axis.max_value);
                            variations.push((wght.0, v));
                        }
                    }
                }
                Some(ResolvedFont { bytes, index: sf.index, variations })
            }) else {
                return if fam.eq_ignore_ascii_case(BUILTIN_MONO) {
                    builtin(LIBERATION_MONO_REGULAR)
                } else {
                    builtin_sans_cut(style, *weight, *italic)
                };
            };
            RESOLVED
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap()
                .insert(font.clone(), resolved.clone());
            Ok(resolved)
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

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_csg_cad::{layout_text, TextStyle};

    #[test]
    fn bundled_cuts_shape_the_runtime_font_files() {
        for (font, path) in [(Font::Sans, IBM_PLEX_SANS_SEMIBOLD), (Font::Mono, LIBERATION_MONO_REGULAR)] {
            let face = resolve(&font).unwrap();
            assert!(face.bytes.ptr_eq(&font_files::read(path).unwrap()));
            let style = TextStyle { uppercase: true, line_height: 2.0, ..Default::default() };
            let layout = layout_text(face.as_ref(), "av\nAV", &style).unwrap();
            assert_eq!(layout.lines.len(), 2);
            assert_eq!(layout.lines[0].width, layout.lines[1].width);
            assert_eq!(layout.lines[0].baseline_y - layout.lines[1].baseline_y, 2.0 * style.cap_height);
        }
        let italic = Font::System { family: "sans".into(), style: "Italic".into(), weight: 400, italic: true };
        assert!(resolve(&italic).unwrap().bytes.ptr_eq(&font_files::read(IBM_PLEX_SANS_ITALIC).unwrap()));
    }
}
