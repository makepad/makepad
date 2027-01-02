#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GpuPerformance {
    Tier1, // software rasterizers, virtual GPUs, quest 1
    Tier2, // quest 2, small mobile GPUs
    Tier3, // integrated (intel), androids
    Tier4, // discrete nvidia/amd, apple
    Tier5, // the above with 16 GiB of device memory or more
}

/// What kind of GPU the backend renders with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum GpuDeviceKind {
    #[default]
    Unknown = 0,
    /// Shares the CPU's memory.
    Integrated = 1,
    /// Its own memory, across a bus.
    Discrete = 2,
    /// A virtual machine's GPU.
    Virtual = 3,
    /// A rasterizer running on the CPU.
    Software = 4,
}

impl GpuDeviceKind {
    fn from_u8(kind: u8) -> Self {
        match kind {
            1 => Self::Integrated,
            2 => Self::Discrete,
            3 => Self::Virtual,
            4 => Self::Software,
            _ => Self::Unknown,
        }
    }
}

pub struct GpuInfo {
    pub min_uniform_vectors: u32,
    /// Native backends support these formats; WebGL reports its extension.
    pub float_color_targets: bool,
    /// RGBA16Float colour targets that ordinary (BGRA8-declared) draw shaders
    /// can render into WITH blending — an HDR scene pass. Set by backends
    /// that build the matching pipeline variant (Metal; Vulkan where the
    /// device blends RGBA16Float), reported through HAL format capabilities.
    pub float16_blend_targets: bool,
    /// A pass may mix draws writing different subsets of its colour attachments.
    pub mixed_output_passes: bool,
    /// Block-compressed texture formats the backend samples and uploads as
    /// [`crate::texture::TextureFormat::VecMipCompressed`]. Off unless the
    /// backend sets them after probing the device.
    pub texture_bc7: bool,
    pub texture_astc4x4: bool,
    /// None until the first device handshake. An unsupported backend reports empty capabilities.
    pub(crate) volume: Option<crate::texture::VolumeCaps>,
    /// The longest side a texture may have, as the backend or WebGL reports it.
    pub max_texture_size: usize,
    /// The largest renderbuffer (render target) side the backend reports; defaults to
    /// `max_texture_size`.
    pub max_renderbuffer_size: usize,
    /// `vendor` and `renderer` name the real GPU. False when the backend hides it behind a
    /// generic or ambiguous name (a web browser's masked WebGL renderer, Safari's bare "Apple GPU").
    pub unmasked_gpu: bool,
    pub performance: GpuPerformance,
    pub vendor: String,
    pub renderer: String,
    /// Whether the GPU is a discrete card (Some(false): integrated, sharing
    /// the CPU's memory, or a software rasterizer); None when the backend
    /// does not say.
    pub discrete: Option<bool>,
    /// What kind of GPU it is, as the backend reports it (a software
    /// rasterizer is also recognised by its renderer name).
    pub device_kind: GpuDeviceKind,
    /// Backend prefers SDF atlas text over per-pixel Slug Bezier evaluation
    /// (`makepad_hal::info_flags::PREFER_SDF_TEXT`).
    pub prefer_sdf_text: bool,
    /// Whether multi-pass backdrop blur pyramids should run on this GPU.
    /// False on mobile GPUs like Mali-T860 where glass surfaces use their flat
    /// translucent fallback instead of building a Gaussian mip chain.
    pub backdrop_blur: bool,
}

impl Default for GpuInfo {
    fn default() -> Self {
        Self {
            // default to a nice gpu
            min_uniform_vectors: 1024,
            float_color_targets: true,
            float16_blend_targets: false,
            // Start conservative until the page reports its backend.
            mixed_output_passes: cfg!(not(target_arch = "wasm32")),
            volume: if cfg!(target_arch = "wasm32") { Some(Default::default()) } else { None },
            texture_bc7: false,
            texture_astc4x4: false,
            max_texture_size: 8192,
            max_renderbuffer_size: 8192,
            unmasked_gpu: true,
            performance: GpuPerformance::Tier4,
            vendor: "unknown".to_string(),
            renderer: "unknown".to_string(),
            discrete: None,
            device_kind: GpuDeviceKind::Unknown,
            prefer_sdf_text: false,
            backdrop_blur: true,
        }
    }
}

impl GpuInfo {
    /// Supported sampled 3D formats and dimension limit. Empty before device negotiation.
    pub fn volume_caps(&self) -> crate::texture::VolumeCaps { self.volume.unwrap_or_default() }

    pub fn init_from_info(&mut self, min_uniform_vectors: u32, vendor: String, renderer: String) {
        self.vendor = vendor;
        self.vendor.make_ascii_lowercase();
        self.renderer = renderer;
        self.renderer.make_ascii_lowercase();
        self.min_uniform_vectors = min_uniform_vectors;
        self.classify(0);
    }

    /// Sets the performance tier from who the GPU is, its kind and `device_bytes` (its working
    /// set, 0 when unknown), and publishes the kind for readers without a Cx
    /// ([`crate::hardware_budgets::hardware_budgets_current`]). Called again whenever the
    /// backend reports its device.
    pub(crate) fn classify(&mut self, device_bytes: u64) {
        const SOFTWARE_RENDERERS: [&str; 5] = ["llvmpipe", "lavapipe", "swiftshader", "software", "microsoft basic render"];
        // The backend's device name keeps the driver's case.
        let renderer = self.renderer.to_ascii_lowercase();
        if self.device_kind == GpuDeviceKind::Unknown && SOFTWARE_RENDERERS.iter().any(|name| renderer.contains(name)) {
            self.device_kind = GpuDeviceKind::Software;
        }
        let large = device_bytes >= 16 << 30;
        let vendor = self.vendor.as_str();
        let amd = vendor.contains("amd") || vendor.contains("ati technologies") || vendor.contains("advanced micro devices");
        self.performance = match self.device_kind {
            GpuDeviceKind::Software | GpuDeviceKind::Virtual => GpuPerformance::Tier1,
            GpuDeviceKind::Discrete if large => GpuPerformance::Tier5,
            GpuDeviceKind::Discrete => GpuPerformance::Tier4,
            _ if vendor.contains("qualcomm") && renderer.contains("540") => GpuPerformance::Tier1, // quest 1
            _ if vendor.contains("qualcomm") && renderer.contains("610") => GpuPerformance::Tier2, // quest 2
            _ if vendor.contains("apple") && large => GpuPerformance::Tier5,
            _ if vendor.contains("apple") => GpuPerformance::Tier4,
            GpuDeviceKind::Integrated => GpuPerformance::Tier3,
            _ if vendor.contains("nvidia") || amd => GpuPerformance::Tier4,
            _ if ["arm", "imagination", "broadcom"].iter().any(|small| vendor.contains(small)) => GpuPerformance::Tier2,
            _ => GpuPerformance::Tier3,
        };
        GPU_DEVICE_KIND.store(self.device_kind as u8, std::sync::atomic::Ordering::Relaxed);
        GPU_UNIFIED_HIGH_BANDWIDTH.store(self.unified_high_bandwidth(), std::sync::atomic::Ordering::Relaxed);
    }

    /// An Apple GPU on unified memory: textures are written into the memory the CPU works in, at
    /// its bandwidth, rather than sent across a bus.
    pub fn unified_high_bandwidth(&self) -> bool {
        self.vendor.contains("apple") && matches!(self.device_kind, GpuDeviceKind::Integrated | GpuDeviceKind::Unknown)
    }

    pub fn is_low_on_uniform_vectors(&self) -> bool {
        self.min_uniform_vectors < 512
    }
}

#[cfg(target_arch = "wasm32")]
static GPU_IS_WEBGPU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl crate::GpuBackend {
    /// The page's negotiated backend for callers without a Cx. WebGL2 until
    /// the device handshake, None on native platforms.
    pub fn active_web() -> Option<Self> {
        #[cfg(target_arch = "wasm32")]
        { Some(if GPU_IS_WEBGPU.load(std::sync::atomic::Ordering::Relaxed) { Self::WebGpu } else { Self::WebGl }) }
        #[cfg(not(target_arch = "wasm32"))]
        { None }
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) fn publish_web(self) {
        GPU_IS_WEBGPU.store(self == Self::WebGpu, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The largest single GPU buffer the device allocates, in bytes (Metal's
/// `maxBufferLength`); 0 while unknown. A mesh past it cannot be drawn in
/// one buffer.
static MAX_GPU_BUFFER_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn max_gpu_buffer_bytes() -> u64 {
    MAX_GPU_BUFFER_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set by the backend once it knows its device (under the HAL: from the `HalInfo` the session opened with).
pub fn set_max_gpu_buffer_bytes(bytes: u64) {
    MAX_GPU_BUFFER_BYTES.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// The memory the device works in, in bytes (Metal's
/// `recommendedMaxWorkingSetSize`, else half the machine's memory); 0
/// while unknown. Everything a mesh holds at once on its way to the GPU
/// must fit in it.
static GPU_WORKING_SET_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn gpu_working_set_bytes() -> u64 {
    GPU_WORKING_SET_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// `MAKEPAD_GPU_WORKING_SET=<bytes>` runs as on a device with no more
/// memory than that (a smaller device's limits, tried on this one).
pub fn set_gpu_working_set_bytes(bytes: u64) {
    let emulated = std::env::var("MAKEPAD_GPU_WORKING_SET").ok().and_then(|v| v.parse::<u64>().ok());
    let bytes = match emulated {
        Some(e) if bytes == 0 || e < bytes => e,
        _ => bytes,
    };
    GPU_WORKING_SET_BYTES.store(bytes, std::sync::atomic::Ordering::Relaxed);
}

/// The kind of GPU the backend renders with ([`GpuInfo::device_kind`]), and whether it is a
/// unified-memory GPU with the CPU's bandwidth ([`GpuInfo::unified_high_bandwidth`]): published by
/// [`GpuInfo::classify`] for readers without a Cx.
static GPU_DEVICE_KIND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static GPU_UNIFIED_HIGH_BANDWIDTH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn gpu_device_kind() -> GpuDeviceKind {
    GpuDeviceKind::from_u8(GPU_DEVICE_KIND.load(std::sync::atomic::Ordering::Relaxed))
}

pub fn gpu_unified_high_bandwidth() -> bool {
    GPU_UNIFIED_HIGH_BANDWIDTH.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classified(vendor: &str, renderer: &str, kind: GpuDeviceKind, device_bytes: u64) -> GpuInfo {
        let mut gpu = GpuInfo { vendor: vendor.into(), renderer: renderer.into(), device_kind: kind, ..Default::default() };
        gpu.classify(device_bytes);
        gpu
    }

    #[test]
    fn gpus_are_tiered_by_kind_vendor_and_memory() {
        let mut gpu = GpuInfo::default();
        gpu.init_from_info(1024, "Apple Inc.".into(), "Apple GPU".into());
        assert_eq!((gpu.performance, gpu.unified_high_bandwidth()), (GpuPerformance::Tier4, true), "an apple GPU fell through to tier 3");
        // "Intel Corporation" contains "ati": it is still an integrated tier-3 GPU.
        gpu.init_from_info(1024, "Intel Corporation".into(), "Mesa Intel(R) Graphics".into());
        assert_eq!((gpu.performance, gpu.device_kind), (GpuPerformance::Tier3, GpuDeviceKind::Unknown));
        for renderer in ["llvmpipe (LLVM 17.0.6, 256 bits)", "Google SwiftShader", "Microsoft Basic Render Driver"] {
            let mut gpu = GpuInfo::default();
            gpu.init_from_info(1024, "Mesa".into(), renderer.into());
            assert_eq!((gpu.performance, gpu.device_kind), (GpuPerformance::Tier1, GpuDeviceKind::Software), "{renderer}");
        }
        let gib = 1u64 << 30;
        assert_eq!(classified("apple", "apple gpu", GpuDeviceKind::Integrated, 48 * gib).performance, GpuPerformance::Tier5);
        assert_eq!(classified("nvidia", "a large card", GpuDeviceKind::Discrete, 24 * gib).performance, GpuPerformance::Tier5);
        assert_eq!(classified("amd", "a mid-range card", GpuDeviceKind::Discrete, 8 * gib).performance, GpuPerformance::Tier4);
        assert_eq!(classified("intel", "a small card", GpuDeviceKind::Discrete, 6 * gib).performance, GpuPerformance::Tier4);
        assert_eq!(classified("amd", "an integrated gpu", GpuDeviceKind::Integrated, 8 * gib).performance, GpuPerformance::Tier3);
        assert_eq!(classified("nvidia", "virtual gpu", GpuDeviceKind::Virtual, 8 * gib).performance, GpuPerformance::Tier1);
        assert_eq!(classified("qualcomm", "adreno (tm) 540", GpuDeviceKind::Integrated, 0).performance, GpuPerformance::Tier1);
        assert_eq!(classified("arm", "mali", GpuDeviceKind::Unknown, 0).performance, GpuPerformance::Tier2);
        assert!(!classified("apple", "a discrete card", GpuDeviceKind::Discrete, 8 * gib).unified_high_bandwidth());
        // A backend's device name, as its driver writes it.
        assert_eq!(classified("unknown", "SwiftShader Device (Subzero)", GpuDeviceKind::Unknown, 0).device_kind, GpuDeviceKind::Software);
    }
}
