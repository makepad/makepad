//! The crunch knobs of a pack, shared by Stage's web export and
//! `cargo makepad wasm --pack`: a preset ([`PackPreset`]) gives the
//! defaults ([`PackPreset::options`]) and every knob can be set on its own.

use crate::js::PLAYBACK_JS_STRIPPED;
use std::collections::BTreeSet;

/// How hard the pack crunches, as a preset of knobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackPreset {
    /// Playback only: everything the analysis proves unused goes.
    #[default]
    Film,
    /// What interactive apps need: text input, complete fonts, the
    /// shader compiler for shaders made at run time.
    App,
    /// No stripping (debugging).
    Full,
}

/// Fonts: cut by the coverage analysis (open text ships complete), or
/// complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontsKnob {
    Analysed,
    Full,
}

/// Shaders: prebuilt only (no compiler in the wasm), or prebuilt plus
/// the compiler for shaders made at run time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShadersKnob {
    PrebuiltOnly,
    KeepCompiler,
}

/// Kernels: compiled ahead of time only, or plus the run-time kernel
/// compiler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelsKnob {
    AotOnly,
    KeepCompiler,
}

/// Pictures: in the wasm, beside it, or by size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetsKnob {
    BySize,
    Embedded,
    External,
}

/// Every crunch choice; [`PackPreset::options`] gives the defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct PackOptions {
    pub preset: PackPreset,
    pub fonts: FontsKnob,
    pub shaders: ShadersKnob,
    pub kernels: KernelsKnob,
    /// The JS sections stripped (`crate::js::SECTIONS` names).
    pub js_stripped: Vec<String>,
    pub assets: AssetsKnob,
}

/// The JS sections an interactive app keeps whether or not a collect run
/// saw them used (a run cannot prove an app never saves or pastes).
pub const APP_JS_KEPT: [&str; 5] = ["text-input", "clipboard", "history", "storage", "file-dialog"];

impl PackPreset {
    pub fn options(self) -> PackOptions {
        let all: Vec<String> = PLAYBACK_JS_STRIPPED.iter().map(|s| s.to_string()).collect();
        match self {
            PackPreset::Film => PackOptions { preset: self, fonts: FontsKnob::Analysed, shaders: ShadersKnob::PrebuiltOnly, kernels: KernelsKnob::AotOnly, js_stripped: all, assets: AssetsKnob::BySize },
            PackPreset::App => PackOptions {
                preset: self,
                fonts: FontsKnob::Full,
                shaders: ShadersKnob::KeepCompiler,
                kernels: KernelsKnob::KeepCompiler,
                js_stripped: all.into_iter().filter(|s| !APP_JS_KEPT.contains(&s.as_str())).collect(),
                assets: AssetsKnob::BySize,
            },
            PackPreset::Full => PackOptions { preset: self, fonts: FontsKnob::Full, shaders: ShadersKnob::KeepCompiler, kernels: KernelsKnob::KeepCompiler, js_stripped: Vec::new(), assets: AssetsKnob::Embedded },
        }
    }

    pub fn parse(s: &str) -> Option<PackPreset> {
        match s {
            "film" => Some(PackPreset::Film),
            "app" => Some(PackPreset::App),
            "full" => Some(PackPreset::Full),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PackPreset::Film => "film",
            PackPreset::App => "app",
            PackPreset::Full => "full",
        }
    }
}

/// The environment variable that names the GPU API a packed page asks for ([`WebBackend`]).
pub const WEB_BACKEND_ENV: &str = "MAKEPAD_WEB_BACKEND";

/// The GPU API a packed page asks for (`MAKEPAD_WEB_BACKEND`), written into the page as
/// `window.makepadWebBackend` (web.js `makepad_gpu_choice`). The URL's `?backend=` still wins,
/// and a build without the shader compiler draws its GLSL pack with WebGL2 whatever is asked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WebBackend {
    /// WebGPU where it starts, else WebGL2.
    #[default]
    Auto,
    WebGpu,
    WebGl2,
}

impl WebBackend {
    pub fn parse(s: &str) -> Option<WebBackend> {
        match s {
            "auto" => Some(WebBackend::Auto),
            "webgpu" => Some(WebBackend::WebGpu),
            "webgl2" => Some(WebBackend::WebGl2),
            _ => None,
        }
    }

    /// From [`WEB_BACKEND_ENV`]'s value (`None`: unset, [`WebBackend::Auto`]); a value it does
    /// not name is an error.
    pub fn from_env_value(value: Option<&str>) -> Result<WebBackend, String> {
        match value {
            None => Ok(WebBackend::Auto),
            Some(v) => WebBackend::parse(v).ok_or_else(|| format!("{WEB_BACKEND_ENV}={v:?}: auto, webgpu or webgl2")),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            WebBackend::Auto => "auto",
            WebBackend::WebGpu => "webgpu",
            WebBackend::WebGl2 => "webgl2",
        }
    }

    /// The page's statement before the runtime starts (none for [`WebBackend::Auto`]).
    pub fn page_script(self) -> String {
        match self {
            WebBackend::Auto => String::new(),
            backend => format!("window.makepadWebBackend = '{}';", backend.name()),
        }
    }
}

impl Default for PackOptions {
    fn default() -> Self {
        PackPreset::Film.options()
    }
}

impl PackOptions {
    /// The sections to strip when a collect run says which ones the app
    /// needs (`needed`, the manifest's `js.txt`): every section of
    /// [`crate::js::SECTIONS`] it does not name, minus what the preset keeps
    /// ([`APP_JS_KEPT`] for the app preset unless `strict`; nothing is
    /// stripped for full).
    pub fn js_stripped_for(&self, needed: &BTreeSet<String>, strict: bool) -> Vec<String> {
        if self.preset == PackPreset::Full {
            return Vec::new();
        }
        crate::js::SECTIONS
            .iter()
            .filter(|s| !needed.contains(**s))
            .filter(|s| strict || self.preset != PackPreset::App || !APP_JS_KEPT.contains(*s))
            .map(|s| s.to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needed_sections_are_kept() {
        let needed: BTreeSet<String> = ["text-input".to_string()].into();
        let app = PackPreset::App.options();
        let stripped = app.js_stripped_for(&needed, false);
        assert!(!stripped.iter().any(|s| s == "text-input" || s == "storage"));
        assert!(stripped.iter().any(|s| s == "midi"));
        let strict = app.js_stripped_for(&needed, true);
        assert!(strict.iter().any(|s| s == "storage") && !strict.iter().any(|s| s == "text-input"));
        assert!(PackPreset::Full.options().js_stripped_for(&needed, true).is_empty());
    }

    #[test]
    fn the_web_backend_comes_from_the_environment_and_goes_into_the_page() {
        assert_eq!(WebBackend::from_env_value(None), Ok(WebBackend::Auto));
        for backend in [WebBackend::Auto, WebBackend::WebGpu, WebBackend::WebGl2] {
            assert_eq!(WebBackend::from_env_value(Some(backend.name())), Ok(backend));
        }
        for unknown in ["", "WebGPU", "webgl", "metal"] {
            let error = WebBackend::from_env_value(Some(unknown)).unwrap_err();
            assert!(error.starts_with("MAKEPAD_WEB_BACKEND=") && error.ends_with("auto, webgpu or webgl2"), "{error}");
        }
        // web.js makepad_gpu_choice reads window.makepadWebBackend; auto leaves the page alone.
        assert_eq!(WebBackend::Auto.page_script(), "");
        assert_eq!(WebBackend::WebGl2.page_script(), "window.makepadWebBackend = 'webgl2';");
        assert_eq!(WebBackend::WebGpu.page_script(), "window.makepadWebBackend = 'webgpu';");
    }
}
