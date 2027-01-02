//! Graphics quality tiers: what a scene spends on its look, from an
//! integrated laptop GPU to a desktop card.
//!
//! A tier sets the static budgets that cost GPU time in an outdoor scene:
//! where trees turn into impostors (a mesh tree costs far more than its
//! stand-in), how thickly the grass grows on screen, the sun cascades'
//! resolution and reach, screen-space occlusion and the render scale cap.
//! The adaptive governor (thermometer.rs) thins the tier's effects when the
//! frame time runs over (fx_budget.rs); the tier is where it starts.
//!
//! Auto picks the tier once from the GPU the backend reports
//! ([`GraphicsTier::for_gpu`], in a browser [`GraphicsTier::web_profile`]);
//! the host shows the choice as a direct control and the user's pick
//! overrides it.

use crate::cortao::{CortaoResolution, CortaoTier};
use crate::GiReceivers;
use makepad_draw::{Cx, GpuBackend, GpuDeviceKind, GpuInfo, OsType};

/// One of the quality tiers, cheapest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphicsTier {
    Low,
    Medium,
    High,
    Ultra,
}

/// The largest device-pixel ratio WebGL2 should render at: beyond it the
/// pixel count grows faster than the picture improves.
pub const WEB_MAX_DPR: f32 = 1.5;
/// The render scale a tier above the GPU's own starts at ([`GraphicsTier::start_scale`]).
pub const UPSCALE_START: f32 = 0.67;

/// Below this texture side a web device cannot hold the Medium tier's targets.
const WEB_MIN_TEXTURE_SIZE: usize = 4096;

/// The sun cascade edges of the native Low and Medium tiers. On WebGL2 a budget whose
/// cascades are no wider than Low's counts as the cheapest (its anisotropy stays at 4x), and
/// one no wider than Medium's as the middle.
const LOW_CSM_RESOLUTION: usize = 768;
const MEDIUM_CSM_RESOLUTION: usize = 1024;

/// The sharpest sun cascade WebGL2 renders (a 1536-texel target of four), and the
/// cheapest budgets' cascade there (a 1024-texel target).
const WEB_MAX_CSM_RESOLUTION: usize = 768;
const WEB_LOW_CSM_RESOLUTION: usize = 512;

/// The lights WebGL2's Low tier lists per cluster; Medium takes twice, High and up four times.
const WEB_LOW_CLUSTER_LIGHTS: usize = 4;

/// The deepest bloom pyramid WebGL2 records (five passes): the wider levels' glow is not
/// worth two full passes each on its fill rate.
const WEB_BLOOM_LEVELS: usize = 3;

/// What a tier lets a scene spend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TierBudget {
    /// Multiplier on every model's impostor distance.
    pub impostor_scale: f32,
    /// The narrowest a far grass blade is drawn, in screen pixels: every
    /// blade grows out to where one is this wide, then they thin and widen
    /// (crate::grass::GrassLod), so the blade count follows the image.
    pub grass_pixels: f32,
    /// One sun cascade's edge, texels, and the detail range, metres.
    pub csm_resolution: usize,
    pub csm_range: f32,
    /// Screen-space ambient occlusion.
    pub ao: Option<CortaoTier>,
    /// The occlusion chain's internal size (a host's own setting wins).
    pub ao_resolution: CortaoResolution,
    /// Sun contact shadows marched in the occlusion pass, and their steps per pixel.
    pub contact_shadows: bool,
    pub contact_taps: u32,
    /// Near-field one-bounce light gathered in the occlusion pass (`ssao_map`'s companion).
    pub ssgi: bool,
    /// Reflections that widen with roughness over the scene's radiance pyramid.
    pub ssr_rough_cone: bool,
    /// The fog march takes the clustered and flash lights, not only volumetric ones.
    pub volumetric_clustered: bool,
    /// Drifting density noise in the fog march.
    pub volumetric_wisps: bool,
    /// GI receivers for this tier's scenes: every tier reads the screen cache, whose grabs match
    /// the exact gather's within launch-to-launch noise at about 2 ms less scene time on an
    /// M-series Metal GPU. A host that records no fill (`run_gi_screen`) keeps the gather.
    pub gi_receivers: GiReceivers,
    /// Receiver gloss at which screen-space reflection strength starts rising from zero;
    /// under [`PLAIN_REFLECTION_GLOSS_FLOOR`] only with cone reflections.
    pub reflection_gloss_floor: f32,
    /// The largest render scale the host's automatic scale may use.
    pub render_scale: f32,
    /// How far a level terrain tile blends its paint layers (the splat
    /// lane's per-pixel layer walk, a texture read per candidate layer);
    /// beyond it the heaviest layer alone.
    pub terrain_blend_reach: f32,
    /// The most anisotropic samples a scene shader takes (the context's sampler clamp,
    /// `Cx::set_max_sampler_anisotropy`). Only the ground's splat lane samples
    /// anisotropically today; at play distance 8x looks the same as 16x.
    pub max_anisotropy: u32,
    /// The most steps a pixel's relief march takes; 0 skips relief, and at 4 or fewer its
    /// self shadow is left out.
    pub relief_steps: f32,
    /// Contact-hardening sun shadows when the lighting asks for them; off keeps the fixed disk
    /// filter (its 24 taps are too expensive for the WebGL2 profile).
    pub pcss_shadows: bool,
    /// The most lights one cluster of the clustered forward grid lists, whatever a host's
    /// `ClusterConfig` asks (`ClusteredLights::set_tier_lights_per_cluster`): every pixel walks
    /// its cluster's list. A cluster over it keeps its strongest lights.
    pub lights_per_cluster: usize,
    /// The most levels of the bloom pyramid (`BloomPass::max_levels`): two passes each.
    pub bloom_levels: usize,
    /// The steps of the height fog's march across its whole distance; a march a nearer surface
    /// ends takes fewer. The march is jittered per frame and its resolve keeps most of its
    /// history, so fewer steps still integrate over about ten frames.
    pub fog_steps: f32,
    /// The most pixels the height fog's march and resolve render: their target is the view
    /// scaled evenly down to fit, never above half its side, so a dense display costs no more
    /// than a plain one. At 16:9 the tiers budget 384×216, 448×252, 480×270 and 640×360.
    /// The apply's depth-aware upsample keeps silhouettes sharp.
    pub fog_march_pixels: f32,
    /// GPU time per frame GI's probe updates aim at, ms (`GiConfig::gpu_budget_ms`). Half the
    /// default bought 0.73 ms of p95 in a busy lit scene on an M-series GPU; the bounce light
    /// then settles in about twice the frames.
    pub gi_budget_ms: f32,
    /// The trampled-grass field around the focus (crate::trample): its side
    /// in metres and texels; None: the blades are never pressed.
    pub trample: Option<crate::trample::TrampleBudget>,
    /// Temporal anti-aliasing where the view asks for anti-aliasing
    /// (`TaaMode::Auto`); FXAA alone without it.
    pub temporal_aa: bool,
    /// A planar mirror for the view's dominant calm water or wet floor
    /// (planar_mirror.rs): the scene drawn again from below the plane, at
    /// `planar_mirror_scale` of the view's pixels a side. Desktop High and
    /// Ultra only; below them, and on WebGL2, the cone reflections and
    /// the environment stand in.
    pub planar_mirror: bool,
    pub planar_mirror_scale: f32,
    /// Trace the furnished rooms behind near glass (crate::portals); off, and
    /// on WebGL2, panes show the rooms' pictures at every distance.
    pub traced_rooms: bool,
    /// Trace the static world's proxy boxes where a sharp reflection leaves
    /// the screen (crate::proxy_city).
    pub traced_city: bool,
    /// Texels a side of the cloud dome (crate::cloud_dome).
    pub cloud_texels: usize,
}

/// The roughest receivers mirror-sharp reflections reach: rougher ones need the
/// cone's widening (`ssr_rough_cone`), or they read as chrome.
pub const PLAIN_REFLECTION_GLOSS_FLOOR: f32 = 0.35;

impl TierBudget {
    /// The WebGL2 budget: shadow cascades up to 768 texels with up to 8x
    /// anisotropy (the cheapest budgets, cascades no wider than Low's, at 512 texels and up
    /// to 4x), a bloom pyramid of at most three levels, no
    /// screen-space occlusion (so no contact shadows or near-field bounce either), no cone
    /// reflections, planar mirror, contact-hardening shadows or clustered fog, relief of no more than 0, 4 or 8 steps
    /// (Low, Medium, High and up), and no render scale above 1. A capable desktop GPU picked
    /// High keeps the sharper shadows; the host also caps its device-pixel ratio at
    /// [`WEB_MAX_DPR`].
    pub fn clamp_for_web(mut self) -> TierBudget {
        let cheapest = self.csm_resolution <= LOW_CSM_RESOLUTION;
        let middle = self.csm_resolution <= MEDIUM_CSM_RESOLUTION;
        // Low skips relief, Medium takes 4 steps, the rest 8.
        self.relief_steps = self.relief_steps.min(if cheapest { 0.0 } else if middle { 4.0 } else { 8.0 });
        self.pcss_shadows = false;
        self.bloom_levels = self.bloom_levels.min(WEB_BLOOM_LEVELS);
        self.lights_per_cluster = self.lights_per_cluster.min(if cheapest { WEB_LOW_CLUSTER_LIGHTS } else if middle { 2 * WEB_LOW_CLUSTER_LIGHTS } else { 4 * WEB_LOW_CLUSTER_LIGHTS });
        self.csm_resolution = self.csm_resolution.min(if cheapest { WEB_LOW_CSM_RESOLUTION } else { WEB_MAX_CSM_RESOLUTION });
        self.max_anisotropy = self.max_anisotropy.min(if cheapest { 4 } else { 8 });
        self.ao = None;
        self.contact_shadows = false;
        self.ssgi = false;
        self.ssr_rough_cone = false;
        self.reflection_gloss_floor = self.reflection_gloss_floor.max(PLAIN_REFLECTION_GLOSS_FLOOR);
        self.volumetric_clustered = false;
        self.volumetric_wisps = false;
        self.render_scale = self.render_scale.min(1.0);
        self.planar_mirror = false;
        self.planar_mirror_scale = 0.0;
        self.traced_rooms = false;
        self.traced_city = false;
        self.cloud_texels = self.cloud_texels.min(256);
        self
    }
}

impl GraphicsTier {
    pub const ALL: [GraphicsTier; 4] = [GraphicsTier::Low, GraphicsTier::Medium, GraphicsTier::High, GraphicsTier::Ultra];

    pub fn label(self) -> &'static str {
        match self {
            GraphicsTier::Low => "Low",
            GraphicsTier::Medium => "Medium",
            GraphicsTier::High => "High",
            GraphicsTier::Ultra => "Ultra",
        }
    }

    /// Call when first setting up a view, before its scene shaders compile, so
    /// a Medium launch compiles each splat program once with 8x anisotropy.
    pub fn apply_sampler_clamp(self, cx: &mut Cx) -> usize {
        cx.set_max_sampler_anisotropy(self.budget().max_anisotropy as u8)
    }

    pub fn auto(cx: &Cx) -> GraphicsTier {
        let is_phone = matches!(cx.os_type(), OsType::Web(params) if params.is_phone);
        Self::auto_profile(cx.gpu_backend(), cx.gpu_info(), is_phone).0
    }

    /// The initial tier and render scale, before the frame-time governor takes over.
    pub fn auto_profile(backend: GpuBackend, info: &GpuInfo, is_phone: bool) -> (GraphicsTier, f32) {
        match backend {
            GpuBackend::WebGl | GpuBackend::WebGpu => Self::web_profile(info, is_phone, backend),
            _ => (Self::for_gpu(&info.vendor, &info.renderer, info.discrete), 1.0),
        }
    }

    /// A browser's starting tier and render scale (0.5..=1). A GPU that can hold the frame by
    /// thinning effects starts at full scale: the governor lowers effects, never the resolution.
    /// - no blendable half-float targets, textures under 4096 texels or a software
    ///   rasteriser: Low at 0.5;
    /// - a phone, or a mobile or weak integrated GPU (Adreno, Mali, PowerVR, VideoCore,
    ///   Intel HD/UHD/Iris, Apple A-series): Low at 0.67, as effects alone cannot carry it;
    /// - a discrete desktop card (NVIDIA, Radeon RX/Pro, Intel Arc) or an Apple M-series Pro,
    ///   Max or Ultra: High;
    /// - anything else, a base Apple M-series, an AMD APU or a masked name (Safari's bare
    ///   "Apple GPU" is anything from a phone to a workstation): Medium.
    pub fn web_profile(info: &GpuInfo, is_phone: bool, backend: GpuBackend) -> (GraphicsTier, f32) {
        let webgpu = backend == GpuBackend::WebGpu;
        if !info.float16_blend_targets || info.max_texture_size < WEB_MIN_TEXTURE_SIZE || is_software_renderer(&info.vendor, &info.renderer)
            || webgpu && (info.device_kind == GpuDeviceKind::Software || info.renderer.to_ascii_lowercase().contains("lavapipe")) {
            return (GraphicsTier::Low, 0.5);
        }
        let name = format!("{} {}", info.vendor, info.renderer).to_ascii_lowercase();
        let has = |keys: &[&str]| keys.iter().any(|k| name.contains(k));
        let intel_arc = has(&["intel"]) && has(&["arc"]);
        let weak = has(&["adreno", "mali", "powervr", "videocore", "uhd graphics", "hd graphics", "iris"]) && !intel_arc;
        // A privacy-masked WebGPU adapter may expose only the vendor or architecture.
        let mobile = webgpu && (has(&["qualcomm", "imagination", "apple-a"]) || info.vendor.eq_ignore_ascii_case("arm")
            || has(&["intel"]) && !intel_arc && name.split_whitespace().any(|word| matches!(word, "uhd" | "hd")));
        if is_phone || weak || mobile || apple_series(&name, 'a') {
            return (GraphicsTier::Low, 0.67);
        }
        let discrete = intel_arc || info.discrete == Some(true)
            || has(&["nvidia", "geforce", "rtx", "gtx", "quadro", "radeon rx", "radeon pro"]);
        let large_apple = apple_series(&name, 'm') && has(&["pro", "max", "ultra"]);
        let named = webgpu || info.unmasked_gpu;
        (if named && (discrete || large_apple) { GraphicsTier::High } else { GraphicsTier::Medium }, 1.0)
    }

    /// A browser hides the real GPU, so Auto cannot rank it: Low for a device that lacks float
    /// colour targets or 4096-texel textures, or that rasterises in software; Medium otherwise
    /// (its [`Self::budget`] is clamped for the web there).
    pub fn web_default(float_color_targets: bool, max_texture_size: usize, vendor: &str, renderer: &str) -> GraphicsTier {
        if !float_color_targets || max_texture_size < WEB_MIN_TEXTURE_SIZE || is_software_renderer(vendor, renderer) {
            GraphicsTier::Low
        } else {
            GraphicsTier::Medium
        }
    }

    /// WebGPU uses the same scene budgets as native renderers.
    pub fn budget(self) -> TierBudget {
        match GpuBackend::active_web() {
            Some(backend) => self.budget_for_backend(backend),
            None => self.native_budget(),
        }
    }

    pub fn budget_for_backend(self, backend: GpuBackend) -> TierBudget {
        let budget = self.native_budget();
        if backend.is_webgl2() { budget.clamp_for_web() } else { budget }
    }

    fn native_budget(self) -> TierBudget {
        match self {
            GraphicsTier::Low => TierBudget { impostor_scale: 0.8, grass_pixels: 6.0, csm_resolution: LOW_CSM_RESOLUTION, csm_range: 40.0, ao: None, ao_resolution: CortaoResolution::Auto, contact_shadows: false, contact_taps: 0, ssgi: false, ssr_rough_cone: false, volumetric_clustered: false, volumetric_wisps: false, gi_receivers: GiReceivers::Fast, reflection_gloss_floor: 0.6, render_scale: 0.75, terrain_blend_reach: 150.0, max_anisotropy: 8, relief_steps: 0.0, pcss_shadows: true, lights_per_cluster: crate::clustered::MAX_CLUSTER_LIGHTS, bloom_levels: makepad_render_graph::bloom::MAX_BLOOM_LEVELS, fog_steps: 12.0, fog_march_pixels: 82_944.0, gi_budget_ms: 1.0, trample: None, temporal_aa: false, planar_mirror: false, planar_mirror_scale: 0.0, traced_rooms: false, traced_city: false, cloud_texels: 256 },
            GraphicsTier::Medium => TierBudget { impostor_scale: 1.25, grass_pixels: 4.0, csm_resolution: MEDIUM_CSM_RESOLUTION, csm_range: 60.0, ao: Some(CortaoTier::Medium), ao_resolution: CortaoResolution::Half, contact_shadows: true, contact_taps: 6, ssgi: false, ssr_rough_cone: false, volumetric_clustered: false, volumetric_wisps: false, gi_receivers: GiReceivers::Fast, reflection_gloss_floor: 0.6, render_scale: 1.0, terrain_blend_reach: 450.0, max_anisotropy: 8, relief_steps: 12.0, pcss_shadows: true, lights_per_cluster: crate::clustered::MAX_CLUSTER_LIGHTS, bloom_levels: makepad_render_graph::bloom::MAX_BLOOM_LEVELS, fog_steps: 12.0, fog_march_pixels: 112_896.0, gi_budget_ms: 1.0, trample: Some(crate::trample::TrampleBudget { extent: 64.0, texels: 512 }), temporal_aa: true, planar_mirror: false, planar_mirror_scale: 0.0, traced_rooms: true, traced_city: false, cloud_texels: 512 },
            GraphicsTier::High => TierBudget { impostor_scale: 1.6, grass_pixels: 2.5, csm_resolution: 1536, csm_range: 80.0, ao: Some(CortaoTier::High), ao_resolution: CortaoResolution::Half, contact_shadows: true, contact_taps: 8, ssgi: true, ssr_rough_cone: true, volumetric_clustered: true, volumetric_wisps: false, gi_receivers: GiReceivers::Fast, reflection_gloss_floor: 0.2, render_scale: 1.0, terrain_blend_reach: f32::MAX, max_anisotropy: 16, relief_steps: 24.0, pcss_shadows: true, lights_per_cluster: crate::clustered::MAX_CLUSTER_LIGHTS, bloom_levels: makepad_render_graph::bloom::MAX_BLOOM_LEVELS, fog_steps: 16.0, fog_march_pixels: 129_600.0, gi_budget_ms: 2.0, trample: Some(crate::trample::TrampleBudget { extent: 96.0, texels: 1024 }), temporal_aa: true, planar_mirror: true, planar_mirror_scale: 0.45, traced_rooms: true, traced_city: true, cloud_texels: 1024 },
            GraphicsTier::Ultra => TierBudget { impostor_scale: 2.4, grass_pixels: 1.6, csm_resolution: 2048, csm_range: 120.0, ao: Some(CortaoTier::Ultra), ao_resolution: CortaoResolution::Half, contact_shadows: true, contact_taps: 12, ssgi: true, ssr_rough_cone: true, volumetric_clustered: true, volumetric_wisps: true, gi_receivers: GiReceivers::Fast, reflection_gloss_floor: 0.2, render_scale: 1.0, terrain_blend_reach: f32::MAX, max_anisotropy: 16, relief_steps: 24.0, pcss_shadows: true, lights_per_cluster: crate::clustered::MAX_CLUSTER_LIGHTS, bloom_levels: makepad_render_graph::bloom::MAX_BLOOM_LEVELS, fog_steps: 24.0, fog_march_pixels: 230_400.0, gi_budget_ms: 2.0, trample: Some(crate::trample::TrampleBudget { extent: 96.0, texels: 1024 }), temporal_aa: true, planar_mirror: true, planar_mirror_scale: 0.6, traced_rooms: true, traced_city: true, cloud_texels: 1024 },
        }
    }

    /// The render scale a host starts this tier at on a GPU that
    /// [`GraphicsTier::for_gpu`] ranks as `detected`: the budget's, or
    /// [`UPSCALE_START`] for a tier asked of a lesser GPU, where the temporal
    /// resolve rebuilds the full picture. A setting may still ask for 1.
    pub fn start_scale(self, detected: GraphicsTier) -> f32 {
        let budget = self.budget();
        let rank = |tier| Self::ALL.iter().position(|t| *t == tier);
        if budget.temporal_aa && rank(self) > rank(detected) { budget.render_scale.min(UPSCALE_START) } else { budget.render_scale }
    }

    /// The tier Auto starts at for a GPU, from what the backend reports:
    /// phone, headset and software rasterisers Low, integrated parts
    /// Medium at most, discrete desktop cards High. The governor takes it
    /// down further when the frame time says so.
    /// `discrete`: the backend's word on the device kind (None: unknown).
    pub fn for_gpu(vendor: &str, renderer: &str, discrete: Option<bool>) -> GraphicsTier {
        let (v, r) = (vendor.to_ascii_lowercase(), renderer.to_ascii_lowercase());
        let any = |keys: &[&str]| keys.iter().any(|k| v.contains(k) || r.contains(k));
        if is_software_renderer(vendor, renderer) || any(&["adreno", "mali", "powervr", "qualcomm", "videocore"]) {
            return GraphicsTier::Low;
        }
        if any(&["apple"]) {
            return if any(&["max", "ultra"]) { GraphicsTier::High } else { GraphicsTier::Medium };
        }
        match discrete {
            Some(true) => return GraphicsTier::High,
            Some(false) => return if any(&["intel"]) { GraphicsTier::Low } else { GraphicsTier::Medium },
            None => {}
        }
        if any(&["intel"]) {
            return if any(&["arc a", "arc b"]) { GraphicsTier::High } else { GraphicsTier::Low };
        }
        if any(&["nvidia", "geforce", "quadro", "rtx", "radeon rx", "radeon pro"]) {
            return GraphicsTier::High;
        }
        // An AMD APU names its graphics without a card model.
        if any(&["radeon", "amd"]) {
            return GraphicsTier::Medium;
        }
        GraphicsTier::Medium
    }
}

/// A CPU rasteriser (llvmpipe, SwiftShader, ANGLE's software backend).
pub fn is_software_renderer(vendor: &str, renderer: &str) -> bool {
    let (v, r) = (vendor.to_ascii_lowercase(), renderer.to_ascii_lowercase());
    ["llvmpipe", "softpipe", "swiftshader", "software", "microsoft basic render"].iter().any(|k| v.contains(k) || r.contains(k))
}

/// Whether a lowercase GPU name holds an Apple part of a series: `apple m1 ultra` for 'm',
/// `apple a15 gpu` for 'a' (the letter, then a digit).
fn apple_series(name: &str, series: char) -> bool {
    name.match_indices("apple ").any(|(at, _)| {
        let mut rest = name[at + 6..].chars();
        rest.next() == Some(series) && rest.next().is_some_and(|c| c.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_starts_low_on_weak_parts_and_high_on_desktop_cards() {
        assert_eq!(GraphicsTier::for_gpu("Intel", "Intel(R) UHD Graphics 620", None), GraphicsTier::Low);
        assert_eq!(GraphicsTier::for_gpu("Mesa", "llvmpipe (LLVM 17.0.6, 256 bits)", None), GraphicsTier::Low);
        assert_eq!(GraphicsTier::for_gpu("apple", "Apple M4", Some(false)), GraphicsTier::Medium);
        assert_eq!(GraphicsTier::for_gpu("apple", "Apple M9 Max", Some(false)), GraphicsTier::High);
        assert_eq!(GraphicsTier::for_gpu("nvidia", "NVIDIA GeForce GPU-A", Some(true)), GraphicsTier::High);
        assert_eq!(GraphicsTier::for_gpu("amd", "AMD Radeon Graphics (RADV REMBRANDT)", Some(false)), GraphicsTier::Medium);
        assert_eq!(GraphicsTier::for_gpu("intel", "Intel(R) Arc(tm) A770 Graphics (DG2)", Some(true)), GraphicsTier::High);
        assert_eq!(GraphicsTier::for_gpu("intel", "Intel(R) Graphics (RPL-P)", Some(false)), GraphicsTier::Low);
        // A tier above the GPU's own starts upscaled; its own, a lesser one
        // and one without the temporal resolve start at their budget.
        use GraphicsTier::{High, Low, Medium};
        assert_eq!((High.start_scale(Medium), Medium.start_scale(Low)), (UPSCALE_START, UPSCALE_START));
        assert_eq!((High.start_scale(High), Medium.start_scale(High), Low.start_scale(Medium)), (1.0, 1.0, Low.budget().render_scale));
    }

    #[test]
    fn tiers_spend_more_as_they_rise() {
        for w in GraphicsTier::ALL.windows(2) {
            let (a, b) = (w[0].budget(), w[1].budget());
            assert!(a.impostor_scale < b.impostor_scale && a.grass_pixels > b.grass_pixels && a.csm_resolution < b.csm_resolution, "{:?} -> {:?}", w[0], w[1]);
            assert!(a.reflection_gloss_floor >= b.reflection_gloss_floor, "higher tiers must reflect at least as much of the gloss range");
            assert!(a.max_anisotropy <= b.max_anisotropy, "scene anisotropy cap fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.relief_steps <= b.relief_steps, "relief step ceiling fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.fog_steps <= b.fog_steps, "fog step count fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.fog_march_pixels <= b.fog_march_pixels, "fog march pixels fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.gi_budget_ms <= b.gi_budget_ms, "GI probe budget fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.contact_taps <= b.contact_taps && (!a.contact_shadows || b.contact_shadows), "contact shadows fell from {:?} to {:?}", w[0], w[1]);
            assert!((!a.ssgi || b.ssgi) && (!a.ssr_rough_cone || b.ssr_rough_cone), "screen bounce or cone reflections fell from {:?} to {:?}", w[0], w[1]);
            assert!((!a.volumetric_clustered || b.volumetric_clustered) && (!a.volumetric_wisps || b.volumetric_wisps), "fog lights fell from {:?} to {:?}", w[0], w[1]);
            assert!(!a.temporal_aa || b.temporal_aa, "temporal anti-aliasing fell from {:?} to {:?}", w[0], w[1]);
            assert!(!a.planar_mirror || b.planar_mirror, "the planar mirror fell from {:?} to {:?}", w[0], w[1]);
            assert!((!a.traced_city || b.traced_city) && a.cloud_texels <= b.cloud_texels, "the city or the clouds fell from {:?} to {:?}", w[0], w[1]);
            assert!(!a.traced_rooms || b.traced_rooms, "traced rooms fell from {:?} to {:?}", w[0], w[1]);
            assert!(a.planar_mirror_scale <= b.planar_mirror_scale, "the mirror's resolution fell from {:?} to {:?}", w[0], w[1]);
        }
        for t in GraphicsTier::ALL {
            let b = t.native_budget();
            assert!(b.ssr_rough_cone || b.reflection_gloss_floor >= PLAIN_REFLECTION_GLOSS_FLOOR, "{t:?} reflects rough receivers without the cone");
        }
    }

    #[test]
    fn every_native_tier_above_low_occludes_and_grounds_contacts() {
        for t in [GraphicsTier::Medium, GraphicsTier::High, GraphicsTier::Ultra] {
            let b = t.native_budget();
            assert!(b.ao.is_some() && b.contact_shadows && b.contact_taps >= 6, "{t:?}");
            assert_eq!(b.ao_resolution, CortaoResolution::Half, "{t:?} resolves contacts bilaterally");
        }
        let medium = GraphicsTier::Medium.native_budget();
        assert_eq!(medium.ao, Some(CortaoTier::Medium));
        assert_eq!(medium.ao_resolution, CortaoResolution::Half);
        assert!(!medium.ssgi && !medium.ssr_rough_cone, "Medium keeps the bounce to multi-bounce AO");
        let low = GraphicsTier::Low.native_budget();
        assert!(low.ao.is_none() && !low.contact_shadows && !low.ssgi);
        assert!(!low.temporal_aa && medium.temporal_aa, "Low keeps FXAA alone; every tier above resolves temporally");
    }

    #[test]
    fn the_planar_mirror_is_desktop_high_and_ultra_only() {
        for t in GraphicsTier::ALL {
            let native = t.native_budget();
            let desktop = matches!(t, GraphicsTier::High | GraphicsTier::Ultra);
            assert_eq!(native.planar_mirror, desktop, "{t:?}");
            assert_eq!(native.planar_mirror_scale > 0.0, desktop, "{t:?}: a mirror off draws nothing");
            assert!(native.planar_mirror_scale <= 1.0, "{t:?}: never above the view's own resolution");
            let web = native.clamp_for_web();
            assert!(!web.planar_mirror && web.planar_mirror_scale == 0.0, "{t:?}: WebGL2 never mirrors");
            assert!(!web.traced_city && web.cloud_texels == 256, "{t:?}");
            assert!(native.traced_rooms == (t != GraphicsTier::Low) && !web.traced_rooms, "{t:?}");
        }
        assert_eq!(GraphicsTier::High.native_budget().planar_mirror_scale, 0.45);
        assert_eq!(GraphicsTier::Ultra.native_budget().planar_mirror_scale, 0.6);
    }

    #[test]
    fn web_defaults_start_low_on_weak_devices_and_clamp_medium() {
        let web = |float, size, renderer| GraphicsTier::web_default(float, size, "Google Inc.", renderer);
        let gpu = "ANGLE (Apple, ANGLE Metal Renderer: Apple M4, Unspecified Version)";
        assert_eq!(web(false, 16384, gpu), GraphicsTier::Low);
        assert_eq!(web(true, 2048, gpu), GraphicsTier::Low);
        assert_eq!(web(true, 16384, "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader driver)"), GraphicsTier::Low);
        assert_eq!(web(true, 16384, "ANGLE (Mesa, llvmpipe (LLVM 17), OpenGL 4.5)"), GraphicsTier::Low);
        assert_eq!(web(true, 16384, "ANGLE (Microsoft, Microsoft Basic Render Driver Software, D3D11)"), GraphicsTier::Low);
        let tier = web(true, 16384, gpu);
        assert_eq!(tier, GraphicsTier::Medium);
        let low = GraphicsTier::Low.native_budget().clamp_for_web();
        assert_eq!((low.csm_resolution, low.max_anisotropy), (512, 4), "Low takes 512 texels (a 1024-texel target) and 4x on the web");
        let high = GraphicsTier::High.native_budget().clamp_for_web();
        assert_eq!((high.csm_resolution, high.max_anisotropy), (768, 8), "a High pick keeps sharper shadows and 8x");
        for t in GraphicsTier::ALL {
            let b = t.native_budget().clamp_for_web();
            assert!(b.csm_resolution <= 768 && b.max_anisotropy <= 8 && b.ao.is_none() && b.render_scale <= 1.0, "{t:?}");
            assert!(!b.contact_shadows && !b.ssgi && !b.ssr_rough_cone && !b.volumetric_clustered && !b.volumetric_wisps, "{t:?}");
            assert!(b.reflection_gloss_floor >= PLAIN_REFLECTION_GLOSS_FLOOR, "{t:?} reflects rough receivers without the cone");
        }
        for w in GraphicsTier::ALL.windows(2) {
            let (a, b) = (w[0].native_budget().clamp_for_web(), w[1].native_budget().clamp_for_web());
            assert!(a.csm_resolution <= b.csm_resolution && a.max_anisotropy <= b.max_anisotropy, "{:?} -> {:?}", w[0], w[1]);
        }
        assert_eq!(WEB_MAX_DPR, 1.5, "above 1.5 the pixel count outgrows what a browser's GPU keeps up with");
        let relief = |t: GraphicsTier| t.native_budget().clamp_for_web().relief_steps;
        assert_eq!((relief(GraphicsTier::Low), relief(GraphicsTier::Medium), relief(GraphicsTier::High), relief(GraphicsTier::Ultra)), (0.0, 4.0, 8.0, 8.0));
        assert_eq!(GraphicsTier::Low.native_budget().relief_steps, 0.0, "Low skips the relief march everywhere");
        for t in GraphicsTier::ALL {
            assert_eq!(t.native_budget().bloom_levels, makepad_render_graph::bloom::MAX_BLOOM_LEVELS, "{t:?}");
            assert_eq!(t.native_budget().clamp_for_web().bloom_levels, 3, "{t:?}: five bloom passes, not seven");
        }
        let cluster = |t: GraphicsTier| t.native_budget().clamp_for_web().lights_per_cluster;
        assert_eq!((cluster(GraphicsTier::Low), cluster(GraphicsTier::Medium), cluster(GraphicsTier::High)), (4, 8, 16));
        for t in GraphicsTier::ALL {
            assert_eq!(t.native_budget().lights_per_cluster, crate::clustered::MAX_CLUSTER_LIGHTS, "{t:?}: native lists what the host's config asks");
            assert!(!t.native_budget().clamp_for_web().pcss_shadows, "{t:?}: WebGL2 keeps the fixed shadow disk");
            assert!(t.native_budget().pcss_shadows, "{t:?}: native keeps contact hardening");
        }
    }

    /// The sun cascades' target (four tiles, `2 * csm_resolution` a side) per tier: Ultra's
    /// 4096-texel square, High's 3072, Medium's 2048, Low's 1536; on WebGL2 1536 at most and
    /// 1024 for Low.
    #[test]
    fn sun_cascade_targets_fit_each_tier() {
        let edges = |web: bool| GraphicsTier::ALL.map(|t| {
            let b = if web { t.native_budget().clamp_for_web() } else { t.native_budget() };
            2 * b.csm_resolution
        });
        assert_eq!(edges(false), [1536, 2048, 3072, 4096]);
        assert_eq!(edges(true), [1024, 1536, 1536, 1536]);
    }

    fn gpu(vendor: &str, renderer: &str, unmasked: bool) -> GpuInfo {
        let mut info = GpuInfo::default();
        (info.float_color_targets, info.float16_blend_targets, info.max_texture_size, info.unmasked_gpu) = (true, true, 16384, unmasked);
        info.vendor = vendor.to_ascii_lowercase();
        info.renderer = renderer.to_ascii_lowercase();
        info
    }

    #[test]
    fn webgpu_keeps_desktop_budgets_and_ranks_weak_devices_first() {
        for tier in GraphicsTier::ALL {
            assert_eq!(tier.budget_for_backend(GpuBackend::WebGpu), tier.native_budget());
            assert_eq!(tier.budget_for_backend(GpuBackend::WebGl), tier.native_budget().clamp_for_web());
        }
        let profile = |info: &GpuInfo, phone| GraphicsTier::auto_profile(GpuBackend::WebGpu, info, phone);
        for (vendor, renderer, named, tier) in [
            ("Apple", "Apple M1", true, GraphicsTier::Medium), ("Apple", "Apple M2", true, GraphicsTier::Medium),
            ("Apple", "Apple GPU", false, GraphicsTier::Medium), ("Apple", "metal-3", false, GraphicsTier::Medium),
            ("unknown", "unknown", false, GraphicsTier::Medium), ("AMD", "Radeon Graphics", true, GraphicsTier::Medium),
            ("Apple", "Apple M1 Pro", true, GraphicsTier::High), ("Apple", "Apple M1 Max", true, GraphicsTier::High),
            ("Apple", "Apple M2 Ultra", true, GraphicsTier::High), ("NVIDIA", "GeForce", true, GraphicsTier::High),
            ("AMD", "Radeon RX", true, GraphicsTier::High), ("Intel", "Arc(TM) Graphics", true, GraphicsTier::High),
        ] {
            let info = gpu(vendor, renderer, named);
            assert_eq!(profile(&info, false), (tier, 1.0), "{renderer}: full resolution, whatever the tier");
            assert_eq!(profile(&info, true).0, GraphicsTier::Low);
        }
        assert_eq!(profile(&gpu("unknown", "unknown", false), false).0, GraphicsTier::Medium);
        for (vendor, renderer) in [
            ("Apple", "Apple A16 GPU"), ("ARM", "Mali"), ("Qualcomm", "Adreno"), ("Imagination", "PowerVR"),
            ("Intel", "Intel(R) UHD Graphics"), ("Intel", "Intel(R) UHD 620"), ("Intel", "HD Graphics"),
            ("Google", "SwiftShader"), ("Mesa", "lavapipe"),
        ] {
            assert_eq!(profile(&gpu(vendor, renderer, false), false).0, GraphicsTier::Low, "{renderer}");
        }
    }

    #[test]
    fn web_profile_ranks_browser_gpus_and_picks_a_render_scale() {
        let profile = |info: &GpuInfo, phone: bool| GraphicsTier::web_profile(info, phone, GpuBackend::WebGl);
        let low = (GraphicsTier::Low, 0.5);
        assert_eq!(profile(&gpu("Google Inc. (Google)", "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero)), SwiftShader driver)", true), false), low);
        assert_eq!(profile(&gpu("Mesa", "llvmpipe (LLVM 17.0.6, 256 bits)", true), false), low);
        assert_eq!(profile(&gpu("Google Inc. (Microsoft)", "ANGLE (Microsoft, Microsoft Basic Render Driver, D3D11)", true), false), low);
        let mut no_half = gpu("Google Inc. (NVIDIA)", "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Direct3D11 vs_5_0 ps_5_0, D3D11)", true);
        no_half.float16_blend_targets = false;
        assert_eq!(profile(&no_half, false), low, "no blendable half floats: no HDR targets");
        let mut small = gpu("Google Inc. (Apple)", "ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)", true);
        small.max_texture_size = 2048;
        assert_eq!(profile(&small, false), low);

        let weak = (GraphicsTier::Low, 0.67);
        assert_eq!(profile(&gpu("Qualcomm", "Adreno (TM) 740", true), false), weak);
        assert_eq!(profile(&gpu("ARM", "Mali-G78", true), false), weak);
        assert_eq!(profile(&gpu("Google Inc. (Intel)", "ANGLE (Intel, Intel(R) UHD Graphics 620 Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), weak);
        assert_eq!(profile(&gpu("Google Inc. (Intel)", "ANGLE (Intel, Intel(R) Iris(R) Xe Graphics Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), weak);
        assert_eq!(profile(&gpu("Apple Inc.", "Apple A15 GPU", true), false), weak);
        assert_eq!(profile(&gpu("Apple Inc.", "Apple GPU", false), true), weak, "a phone is a phone, masked or not");

        let medium = (GraphicsTier::Medium, 1.0);
        assert_eq!(profile(&gpu("Apple Inc.", "Apple GPU", false), false), medium, "Safari's bare name could be any Apple part");
        assert_eq!(profile(&gpu("Mozilla", "Mozilla", false), false), medium);

        assert_eq!(profile(&gpu("Google Inc. (Apple)", "ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)", true), false), medium);
        assert_eq!(profile(&gpu("Google Inc. (AMD)", "ANGLE (AMD, AMD Radeon(TM) Graphics Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), medium);
        let high = (GraphicsTier::High, 1.0);
        assert_eq!(profile(&gpu("Google Inc. (Apple)", "ANGLE (Apple, ANGLE Metal Renderer: Apple M1 Ultra, Unspecified Version)", true), false), high);
        assert_eq!(profile(&gpu("Google Inc. (NVIDIA)", "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), high);
        assert_eq!(profile(&gpu("Google Inc. (AMD)", "ANGLE (AMD, AMD Radeon RX 6600 Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), high);
        assert_eq!(profile(&gpu("Google Inc. (Intel)", "ANGLE (Intel, Intel(R) Arc(TM) A770 Graphics Direct3D11 vs_5_0 ps_5_0, D3D11)", true), false), high);
    }
}
