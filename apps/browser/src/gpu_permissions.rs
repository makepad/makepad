//! WebGL and WebGPU are enabled by default for sites with a non-opaque origin (and secure
//! contexts for WebGPU). Revoking a grant ends the site's live contexts. Testing flags and
//! per-site overrides appear on the native browser's chrome://gpu page.
#![forbid(unsafe_code)]

use makepad_web_renderer::wt::{GpuBackend, GpuLimits, GpuServiceStats, Web3dApi, Web3dPermissionStore, WebGpuPolicy};
#[cfg(feature = "web-3d")]
use makepad_web_renderer::wt::{GpuDevice, GpuError, SanitizedAdapterInfo};
use std::sync::Arc;

/// What the testing flags ask for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Web3dFlags {
    pub policy: WebGpuPolicy,
    /// Sites allowed from the start (canonical origins).
    pub origins: Vec<String>,
}

/// Reads the flags: `MAKEPAD_BROWSER_ENABLE_3D=1` or `--enable-web-3d` allow every site
/// (including opaque origins), `MAKEPAD_BROWSER_DISABLE_3D=1` or `--disable-web-3d` turn 3D off
/// (and win over enabling), `MAKEPAD_BROWSER_3D_ORIGINS=a,b` or `--allow-3d-origin=<origin>` allow
/// the listed sites. Without flags, WebGL and WebGPU are on by default for non-opaque sites
/// (and live-toggleable via `Web3dPermissionStore`).
pub fn parse_flags(env: &dyn Fn(&str) -> Option<String>, args: &[String]) -> Web3dFlags {
    let on = |name: &str| env(name).is_some_and(|v| !v.is_empty() && v != "0");
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let policy = if on("MAKEPAD_BROWSER_DISABLE_3D") || has("--disable-web-3d") {
        WebGpuPolicy::Disabled
    } else if on("MAKEPAD_BROWSER_ENABLE_3D") || has("--enable-web-3d") {
        WebGpuPolicy::AllowAll
    } else {
        WebGpuPolicy::PromptPerOrigin
    };
    let listed = env("MAKEPAD_BROWSER_3D_ORIGINS").unwrap_or_default();
    let mut origins: Vec<String> = listed.split(',')
        .chain(args.iter().filter_map(|a| a.strip_prefix("--allow-3d-origin=")))
        .filter_map(canonical_origin)
        .collect();
    origins.dedup();
    Web3dFlags { policy, origins }
}

/// `scheme://host[:port]` in lower case, as a document's origin is written; `None` for anything
/// that names no host (an opaque origin is never allowed).
pub fn canonical_origin(text: &str) -> Option<String> {
    let text = text.trim();
    let (scheme, rest) = text.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let scheme_ok = !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if !scheme_ok || host.is_empty() || host.contains('@') {
        return None;
    }
    Some(format!("{}://{}", scheme.to_ascii_lowercase(), host.to_ascii_lowercase()))
}

/// The browser's 3D settings, shared by every native tab.
pub struct Web3dSettings {
    pub policy: WebGpuPolicy,
    pub store: Arc<Web3dPermissionStore>,
    pub backend: Option<Arc<dyn GpuBackend>>,
}

impl Web3dSettings {
    /// From this process's environment and command line.
    pub fn from_process() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self::new(parse_flags(&|name| std::env::var(name).ok(), &args))
    }

    pub fn new(flags: Web3dFlags) -> Self {
        let store = Arc::new(Web3dPermissionStore::new());
        let default_allow = flags.policy != WebGpuPolicy::Disabled;
        store.set_webgl_default_allow(default_allow);
        store.set_webgpu_default_allow(default_allow);
        for origin in flags.origins {
            store.allow_origin(origin);
        }
        let backend = if flags.policy == WebGpuPolicy::Disabled { None } else { host_backend() };
        Self { policy: flags.policy, store, backend }
    }

    /// Whether `origin` may use 3D now.
    pub fn is_allowed(&self, origin: &str) -> bool {
        self.policy == WebGpuPolicy::AllowAll
            || self.store.is_allowed(self.policy, origin, true, Web3dApi::WebGl2)
            || self.store.is_allowed(self.policy, origin, true, Web3dApi::WebGpu)
    }

    /// Turns 3D on for `origin`, or off when it is on: then its live contexts end and their GPU
    /// memory is freed at once. The caller reloads the page. Returns whether 3D is now on.
    pub fn toggle(&self, origin: &str) -> bool {
        if canonical_origin(origin).is_none() || self.policy != WebGpuPolicy::PromptPerOrigin {
            return self.is_allowed(origin);
        }
        if self.is_allowed(origin) {
            self.store.revoke_origin(origin);
            if let Some(backend) = &self.backend {
                backend.destroy_origin(origin);
            }
            false
        } else {
            self.store.allow_origin(origin.to_string());
            true
        }
    }

    /// The `chrome://gpu` page as a `data:` URL.
    pub fn status_page_url(&self, background: &str, foreground: &str) -> String {
        format!("data:text/html;charset=utf-8,{}", crate::theme::percent_encode(&self.status_page_html(background, foreground)))
    }

    pub fn status_page_html(&self, background: &str, foreground: &str) -> String {
        let policy = match self.policy {
            WebGpuPolicy::Disabled => "Disabled",
            WebGpuPolicy::PromptPerOrigin => match (self.store.webgl_default_allow(), self.store.webgpu_default_allow()) {
                (true, true) => "WebGL and WebGPU on by default",
                (true, false) => "WebGL on by default. WebGPU requires a site grant.",
                (false, true) => "WebGPU on by default. WebGL requires a site grant.",
                (false, false) => "Off until allowed for each site",
            },
            WebGpuPolicy::AllowAll => "On for every site (testing flag)",
        };
        let mut rows = format!("<tr><th>3D graphics</th><td>{policy}</td></tr>");
        let stats = match &self.backend {
            Some(backend) => backend.stats_snapshot(),
            None => GpuServiceStats { backend_name: "none".into(), ..GpuServiceStats::default() },
        };
        let limits = self.backend.as_ref().map_or(GpuLimits::DEFAULT, |b| b.limits());
        rows += &format!(
            "<tr><th>Backend</th><td>{}</td></tr><tr><th>Live contexts</th><td>{}</td></tr>\
             <tr><th>GPU memory</th><td>{} KiB</td></tr><tr><th>Contexts lost</th><td>{}</td></tr>\
             <tr><th>Largest texture</th><td>{}</td></tr><tr><th>Contexts per site</th><td>{}</td></tr>",
            escape(&stats.backend_name), stats.total_contexts, stats.total_vram_bytes / 1024,
            stats.device_lost_count, limits.max_texture_dim_2d, limits.max_contexts_per_origin,
        );
        let mut sites = String::new();
        for origin in self.store.snapshot_allowed() {
            let live = stats.origins.iter().find(|o| o.origin == origin);
            let (contexts, kib) = live.map_or((0, 0), |o| (o.active_contexts, o.vram_bytes / 1024));
            sites += &format!("<tr><td>{}</td><td>{contexts}</td><td>{kib} KiB</td></tr>", escape(&origin));
        }
        if sites.is_empty() {
            sites = "<tr><td colspan=3>None</td></tr>".into();
        }
        format!(
            "<!doctype html><title>GPU</title><body style=\"background:{bg};color:{fg};font:14px -apple-system,Helvetica,sans-serif;padding:32px\">\
             <h2 style=\"font-weight:500\">3D graphics</h2><table cellpadding=4>{rows}</table>\
             <h3 style=\"font-weight:500\">Explicit site grants</h3><table cellpadding=4><tr><th>Site</th><th>Contexts</th><th>Memory</th></tr>{sites}</table></body>",
            bg = escape(background), fg = escape(foreground),
        )
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// What one tab's document did with 3D, for the omnibox pill.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tab3d {
    pub origin: String,
    /// The page asked for 3D while it was off for its site.
    pub blocked: bool,
    /// The page has a live 3D context.
    pub active: bool,
}

impl Tab3d {
    pub fn note_blocked(&mut self, origin: String) {
        self.origin = origin;
        self.blocked = true;
    }

    pub fn note_active(&mut self, origin: String) {
        self.origin = origin;
        self.active = true;
    }

    /// The pill's words, or `None` while the page has not asked for 3D.
    pub fn pill(&self) -> Option<&'static str> {
        if self.active { Some("3D on") } else if self.blocked { Some("3D off") } else { None }
    }

    /// Whether the site can be allowed or turned off: a page with an opaque origin (a local file,
    /// `data:`) has no site to allow; `--enable-web-3d` is the way for those.
    pub fn can_toggle(&self) -> bool {
        canonical_origin(&self.origin).is_some()
    }

    /// The menu entry's words.
    pub fn menu_text(&self) -> String {
        let host = self.origin.split_once("://").map_or(self.origin.as_str(), |(_, host)| host);
        if self.active { format!("Disable 3D Graphics for {host}") } else { format!("Enable 3D Graphics for {host}") }
    }
}

/// The host GPU, made when a site first gets a 3D context: until then 3D costs nothing.
#[cfg(feature = "web-3d")]
fn host_backend() -> Option<Arc<dyn GpuBackend>> {
    Some(Arc::new(LazyHalBackend::default()))
}

#[cfg(not(feature = "web-3d"))]
fn host_backend() -> Option<Arc<dyn GpuBackend>> {
    None
}

#[cfg(feature = "web-3d")]
#[derive(Default)]
struct LazyHalBackend {
    hal: std::sync::OnceLock<makepad_web_gpu_core::HalGpuBackend>,
}

#[cfg(feature = "web-3d")]
impl LazyHalBackend {
    fn hal(&self) -> &makepad_web_gpu_core::HalGpuBackend {
        self.hal.get_or_init(makepad_web_gpu_core::HalGpuBackend::new)
    }
}

#[cfg(feature = "web-3d")]
impl GpuBackend for LazyHalBackend {
    fn adapter_info(&self) -> SanitizedAdapterInfo { self.hal().adapter_info() }
    fn limits(&self) -> GpuLimits { self.hal.get().map_or(GpuLimits::DEFAULT, |hal| hal.limits()) }
    fn supports_shader_f16(&self) -> bool { self.hal().supports_shader_f16() }
    fn blends_float32(&self) -> bool { self.hal().blends_float32() }
    fn create_device(&self, origin: &str, api: Web3dApi) -> Result<Box<dyn GpuDevice>, GpuError> {
        self.hal().create_device(origin, api)
    }
    fn destroy_origin(&self, origin: &str) {
        if let Some(hal) = self.hal.get() {
            hal.destroy_origin(origin);
        }
    }
    fn stats_snapshot(&self) -> GpuServiceStats {
        match self.hal.get() {
            Some(hal) => hal.stats_snapshot(),
            None => GpuServiceStats { backend_name: "not started".into(), ..GpuServiceStats::default() },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(env: &[(&str, &str)], args: &[&str]) -> Web3dFlags {
        let env: Vec<(String, String)> = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse_flags(&|name| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()), &args)
    }

    #[test]
    fn flags_origins_toggle_and_pill() {
        assert_eq!(flags(&[], &[]).policy, WebGpuPolicy::PromptPerOrigin, "default uses per-origin policy with defaults on");
        assert_eq!(flags(&[("MAKEPAD_BROWSER_ENABLE_3D", "1")], &[]).policy, WebGpuPolicy::AllowAll);
        assert_eq!(flags(&[("MAKEPAD_BROWSER_ENABLE_3D", "0")], &[]).policy, WebGpuPolicy::PromptPerOrigin);
        assert_eq!(flags(&[], &["--enable-web-3d"]).policy, WebGpuPolicy::AllowAll);
        assert_eq!(flags(&[("MAKEPAD_BROWSER_ENABLE_3D", "1")], &["--disable-web-3d"]).policy, WebGpuPolicy::Disabled, "disable wins");
        let listed = flags(&[("MAKEPAD_BROWSER_3D_ORIGINS", "HTTPS://Example.test/path, http://localhost:8080,null,about:blank")],
            &["--allow-3d-origin=https://other.test"]);
        assert_eq!(listed.origins, ["https://example.test", "http://localhost:8080", "https://other.test"], "canonical origins");
        assert_eq!(canonical_origin("https://user@evil.test"), None, "credentials are not an origin");

        let defaults = Web3dSettings::new(flags(&[], &[]));
        assert!(defaults.is_allowed("https://a.test"));
        assert!(defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGpu));
        assert!(!defaults.store.is_allowed(defaults.policy, "https://a.test", false, Web3dApi::WebGpu), "WebGPU requires secure context");
        assert!(!defaults.store.is_allowed(defaults.policy, "null", true, Web3dApi::WebGl2), "opaque origin denied");
        assert!(!defaults.store.is_allowed(defaults.policy, "null", true, Web3dApi::WebGpu), "opaque origin denied");
        assert!(defaults.status_page_html("#000", "#fff").contains("WebGL and WebGPU on by default"));

        // Toggling WebGL and WebGPU defaults independently updates policy checks live.
        defaults.store.set_webgl_default_allow(false);
        assert!(!defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGl2));
        assert!(defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGpu));
        assert!(defaults.status_page_html("#000", "#fff").contains("WebGPU on by default"));
        defaults.store.set_webgpu_default_allow(false);
        assert!(!defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGpu));
        assert!(defaults.status_page_html("#000", "#fff").contains("Off until allowed for each site"));
        defaults.store.set_webgl_default_allow(true);
        assert!(defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGl2));
        assert!(!defaults.store.is_allowed(defaults.policy, "https://a.test", true, Web3dApi::WebGpu));
        assert!(defaults.status_page_html("#000", "#fff").contains("WebGL on by default"));

        let disabled = Web3dSettings::new(flags(&[], &["--disable-web-3d"]));
        assert!(!disabled.store.webgl_default_allow() && !disabled.store.webgpu_default_allow());
        assert!(!disabled.is_allowed("https://a.test"));
        let settings = Web3dSettings { policy: WebGpuPolicy::PromptPerOrigin, store: Arc::new(Web3dPermissionStore::new()), backend: None };
        assert!(!settings.is_allowed("https://a.test"), "off until allowed");
        assert!(settings.toggle("https://a.test") && settings.is_allowed("https://a.test"), "toggle allows");
        assert!(!settings.toggle("https://a.test") && !settings.is_allowed("https://a.test"), "toggle revokes");
        assert!(!settings.toggle("null") && !settings.is_allowed("null"), "an opaque origin is never allowed");
        settings.toggle("https://b.test");
        let page = settings.status_page_html("#000", "#fff");
        assert!(page.contains("https://b.test") && !page.contains("https://a.test"), "status lists allowed sites");

        let mut tab = Tab3d::default();
        assert_eq!(tab.pill(), None, "no pill until the page asks");
        tab.note_blocked("null".into());
        assert!(tab.pill() == Some("3D off") && !tab.can_toggle(), "an opaque origin shows the pill but offers no toggle");
        tab.note_blocked("https://a.test".into());
        assert_eq!((tab.pill(), tab.menu_text().as_str()), (Some("3D off"), "Enable 3D Graphics for a.test"));
        tab.note_active("https://a.test".into());
        assert_eq!((tab.pill(), tab.menu_text().as_str()), (Some("3D on"), "Disable 3D Graphics for a.test"));
    }
}
