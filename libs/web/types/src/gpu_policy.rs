#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::RwLock;

/// The 3D graphics API surface requested by web content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Web3dApi {
    WebGl1,
    WebGl2,
    WebGpu,
}

/// Global opt-in policy controlling WebGL 1/2 and WebGPU exposure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WebGpuPolicy {
    /// Default everywhere: WebGL 1/2 and WebGPU are completely disabled.
    /// `getContext("webgl"|"webgl2"|"webgpu")` returns `null`; `navigator.gpu` is `undefined`.
    #[default]
    Disabled,
    /// Disabled by default for every origin until the user explicitly opts in that origin
    /// (via toolbar/omnibox permission chip or allowlist). When a page probes WebGL/WebGPU,
    /// the call returns `null` (never blocks or shows a modal) so chrome displays a passive
    /// "3D blocked" chip.
    PromptPerOrigin,
    /// Enabled for every origin (only when explicitly selected via CLI/env flag or test harness).
    AllowAll,
}

/// Explicit per-origin decision stored in [`Web3dPermissionStore`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Web3dOriginDecision {
    #[default]
    Default,
    Allow,
    Deny,
}

/// Shared, thread-safe per-origin opt-in decision table held by the browser profile.
/// Keys are canonical serialized origins (e.g. `"https://threejs.org"`, `"http://localhost:8080"`,
/// or `"file://"` for explicit local-file opt-in). Opaque origins (`"null"`) are NEVER allowed
/// unless `WebGpuPolicy::AllowAll` is explicitly set.
#[derive(Default, Debug)]
pub struct Web3dPermissionStore {
    webgl_default_allow: std::sync::atomic::AtomicBool,
    webgpu_default_allow: std::sync::atomic::AtomicBool,
    allowed_origins: RwLock<BTreeSet<String>>,
    denied_origins: RwLock<BTreeSet<String>>,
}

impl Web3dPermissionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_webgl_default_allow(&self, allow: bool) { self.webgl_default_allow.store(allow, std::sync::atomic::Ordering::Relaxed); }

    pub fn webgl_default_allow(&self) -> bool { self.webgl_default_allow.load(std::sync::atomic::Ordering::Relaxed) }

    pub fn set_webgpu_default_allow(&self, allow: bool) { self.webgpu_default_allow.store(allow, std::sync::atomic::Ordering::Relaxed); }

    pub fn webgpu_default_allow(&self) -> bool { self.webgpu_default_allow.load(std::sync::atomic::Ordering::Relaxed) }

    pub fn is_allowed(
        &self,
        policy: WebGpuPolicy,
        origin: &str,
        is_secure_context: bool,
        api: Web3dApi,
    ) -> bool {
        // WebGPU spec §3: navigator.gpu is [SecureContext] only (https://, localhost, file://).
        if api == Web3dApi::WebGpu && !is_secure_context {
            return false;
        }
        match policy {
            WebGpuPolicy::Disabled => false,
            WebGpuPolicy::AllowAll => true,
            WebGpuPolicy::PromptPerOrigin => {
                if origin.is_empty() || origin == "null" {
                    return false;
                }
                let denied = self.denied_origins.read().unwrap_or_else(|e| e.into_inner());
                if denied.contains(origin) {
                    return false;
                }
                if matches!(api, Web3dApi::WebGl1 | Web3dApi::WebGl2) && self.webgl_default_allow() { return true; }
                if api == Web3dApi::WebGpu && self.webgpu_default_allow() { return true; }
                let allowed = self.allowed_origins.read().unwrap_or_else(|e| e.into_inner());
                allowed.contains(origin)
            }
        }
    }

    pub fn decision_for(&self, origin: &str) -> Web3dOriginDecision {
        let denied = self.denied_origins.read().unwrap_or_else(|e| e.into_inner());
        if denied.contains(origin) {
            return Web3dOriginDecision::Deny;
        }
        let allowed = self.allowed_origins.read().unwrap_or_else(|e| e.into_inner());
        if allowed.contains(origin) {
            return Web3dOriginDecision::Allow;
        }
        Web3dOriginDecision::Default
    }

    pub fn allow_origin(&self, origin: String) {
        self.denied_origins.write().unwrap_or_else(|e| e.into_inner()).remove(&origin);
        self.allowed_origins.write().unwrap_or_else(|e| e.into_inner()).insert(origin);
    }

    pub fn revoke_origin(&self, origin: &str) {
        self.allowed_origins.write().unwrap_or_else(|e| e.into_inner()).remove(origin);
        self.denied_origins.write().unwrap_or_else(|e| e.into_inner()).insert(origin.to_owned());
    }

    pub fn clear_origin(&self, origin: &str) {
        self.allowed_origins.write().unwrap_or_else(|e| e.into_inner()).remove(origin);
        self.denied_origins.write().unwrap_or_else(|e| e.into_inner()).remove(origin);
    }

    pub fn snapshot_allowed(&self) -> Vec<String> {
        self.allowed_origins
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn snapshot_denied(&self) -> Vec<String> {
        self.denied_origins
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Privacy-sanitized adapter identity (anti-fingerprinting: never exposes real GPU model/PCI ID).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SanitizedAdapterInfo {
    pub vendor: &'static str,
    pub architecture: &'static str,
    pub device: &'static str,
    pub description: &'static str,
    pub gl_vendor: &'static str,
    pub gl_renderer: &'static str,
}

impl SanitizedAdapterInfo {
    pub const DEFAULT: Self = Self {
        vendor: "makepad",
        architecture: "",
        device: "",
        description: "Makepad 3D Engine",
        gl_vendor: "Makepad",
        gl_renderer: "Makepad WebGL",
    };
}

impl Default for SanitizedAdapterInfo {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-origin resource limits (anti-DoS & anti-fingerprinting bucketed ceilings).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuLimits {
    pub max_vram_bytes_per_origin: u64,
    pub max_buffer_size: u64,
    pub max_texture_dim_2d: u32,
    pub max_texture_dim_3d: u32,
    pub max_texture_array_layers: u32,
    pub max_buffers_per_origin: u32,
    pub max_textures_per_origin: u32,
    pub max_pipelines_per_origin: u32,
    pub max_contexts_per_origin: u32,
    pub max_draws_per_frame: u32,
    pub max_dispatches_per_frame: u32,
    pub max_color_attachments: u32,
    pub max_vertex_attribs: u32,
    pub max_sampled_textures_per_stage: u32,
    pub max_uniform_buffers_per_stage: u32,
    pub max_storage_buffers_per_stage: u32,
    pub max_compute_workgroup_size: [u32; 3],
    pub max_compute_invocations: u32,
    pub max_compute_workgroups_per_dim: u32,
    /// `maxComputeWorkgroupStorageSize`: the workgroup variables one compute entry point uses.
    pub max_compute_workgroup_storage_size: u32,
}

impl GpuLimits {
    pub const DEFAULT: Self = Self {
        max_vram_bytes_per_origin: 512 * 1024 * 1024,
        // WebGPU spec defaults (`maxBufferSize`, `maxTextureDimension1D/2D`, `maxTextureDimension3D`).
        max_buffer_size: 256 * 1024 * 1024,
        max_texture_dim_2d: 8192,
        max_texture_dim_3d: 2048,
        max_texture_array_layers: 256,
        max_buffers_per_origin: 4096,
        max_textures_per_origin: 2048,
        max_pipelines_per_origin: 1024,
        max_contexts_per_origin: 4,
        max_draws_per_frame: 16_384,
        max_dispatches_per_frame: 4_096,
        max_color_attachments: 8,
        max_vertex_attribs: 16,
        max_sampled_textures_per_stage: 16,
        max_uniform_buffers_per_stage: 12,
        max_storage_buffers_per_stage: 8,
        max_compute_workgroup_size: [256, 256, 64],
        max_compute_invocations: 256,
        max_compute_workgroups_per_dim: 65_535,
        max_compute_workgroup_storage_size: 16_384,
    };
}

impl Default for GpuLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-origin telemetry entry exposed to `chrome://gpu`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OriginGpuStats {
    pub origin: String,
    pub active_contexts: u32,
    pub vram_bytes: u64,
    pub buffers: u32,
    pub textures: u32,
    pub pipelines: u32,
}

/// Process-wide 3D GPU service telemetry snapshot for `chrome://gpu`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuServiceStats {
    pub backend_name: String,
    pub total_contexts: u32,
    pub total_vram_bytes: u64,
    pub device_lost_count: u64,
    pub origins: Vec<OriginGpuStats>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_types_gpu_policy_defaults_disabled() {
        assert_eq!(WebGpuPolicy::default(), WebGpuPolicy::Disabled);

        let store = Web3dPermissionStore::new();
        let origin = "https://threejs.org";

        // Disabled blocks every API regardless of secure context or allowlist.
        assert!(!store.is_allowed(WebGpuPolicy::Disabled, origin, true, Web3dApi::WebGl1));
        assert!(!store.is_allowed(WebGpuPolicy::Disabled, origin, true, Web3dApi::WebGl2));
        assert!(!store.is_allowed(WebGpuPolicy::Disabled, origin, true, Web3dApi::WebGpu));

        // PromptPerOrigin denies by default and always blocks opaque "null" origins.
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGl2));
        store.allow_origin("null".to_string());
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, "null", true, Web3dApi::WebGl2));
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, "null", true, Web3dApi::WebGpu));

        // Explicit allow enables origin, but WebGPU still enforces [SecureContext].
        store.allow_origin(origin.to_string());
        assert_eq!(store.decision_for(origin), Web3dOriginDecision::Allow);
        assert!(store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGl1));
        assert!(store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGl2));
        assert!(store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGpu));
        assert!(store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, false, Web3dApi::WebGl2));
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, false, Web3dApi::WebGpu));
        assert!(!store.is_allowed(WebGpuPolicy::AllowAll, origin, false, Web3dApi::WebGpu));
        assert!(store.is_allowed(WebGpuPolicy::AllowAll, origin, true, Web3dApi::WebGpu));

        // Revoking removes allow and records explicit denial.
        store.revoke_origin(origin);
        assert_eq!(store.decision_for(origin), Web3dOriginDecision::Deny);
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGl2));
        assert!(!store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGpu));
        assert!(!store.snapshot_allowed().contains(&origin.to_string()));
        assert!(store.snapshot_denied().contains(&origin.to_string()));

        // Re-allowing clears denial cleanly.
        store.allow_origin(origin.to_string());
        assert!(store.is_allowed(WebGpuPolicy::PromptPerOrigin, origin, true, Web3dApi::WebGpu));

        // Sanitized adapter info & bucketed limits defaults.
        let info = SanitizedAdapterInfo::default();
        assert_eq!(info.vendor, "makepad");
        assert_eq!(info.gl_vendor, "Makepad");
        assert_eq!(info.gl_renderer, "Makepad WebGL");
        let limits = GpuLimits::default();
        assert_eq!(limits.max_contexts_per_origin, 4);
        assert_eq!(limits.max_color_attachments, 8);
        assert_eq!(limits.max_vram_bytes_per_origin, 512 * 1024 * 1024);
        // The WebGPU spec defaults every adapter must at least offer.
        assert_eq!(limits.max_buffer_size, 268_435_456, "maxBufferSize spec default");
        assert_eq!(limits.max_texture_dim_2d, 8192, "maxTextureDimension1D/2D spec default");
        assert_eq!(limits.max_texture_dim_3d, 2048, "maxTextureDimension3D spec default");
        assert_eq!(limits.max_texture_array_layers, 256, "maxTextureArrayLayers spec default");
        assert_eq!(limits.max_compute_workgroup_size, [256, 256, 64], "maxComputeWorkgroupSize spec defaults");
        assert_eq!(limits.max_compute_invocations, 256, "maxComputeInvocationsPerWorkgroup spec default");
        assert_eq!(limits.max_compute_workgroups_per_dim, 65_535, "maxComputeWorkgroupsPerDimension spec default");
    }
}
