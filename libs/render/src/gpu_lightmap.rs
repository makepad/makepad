//! GPU-resident world lightmap bake: the CPU ray bake's per-texel work as
//! fragment-shader passes, ZERO CPU readback. The output is bit-compatible
//! with lightmap.rs's atlas conventions (A = sun SDF with 128 the edge,
//! RGB = lamp light / lightmap::LM_LAMP_CEIL, plus the R8-style shadow-top
//! plane), so the material shaders consume it unchanged.
//!
//! # Pass pipeline (all raster, per dirty region)
//!
//! 1. sun depth: every caster (mesh instances + occluder boxes + movers in
//!    Realtime) from the region's fitted ortho sun camera into an R32F
//!    scratch (hardware z-test keeps the nearest).
//! 2. sun gather: the region's OWN geometry rasterized in lightmap-uv space
//!    at 4x its atlas resolution — the fragment is one supersample doing
//!    the depth compare (lightmap.rs's `sun_bit`, bias for rays).
//! 3. despeckle (3x3 vote) at 4x, then 4x->1x coverage downsample into an
//!    atlas-layout coverage texture.
//! 4. distance transform at 1x as iterated 3/4-chamfer relaxation over the
//!    coverage majority (see below for why not seed-JFA), rect-clamped so
//!    regions never bleed.
//! 5. lamps: the accumulator is first HARD-ZEROED over this batch's write
//!    footprint (each region's rect + pad ring — [`batch_zero_rects`]),
//!    because it loads and a batch owns only its own regions; then per lamp
//!    a 6-face tiled depth render + one additive gather over every receiving
//!    region in radius (N.L x (1-d/r)^2 x cone^2 with SPILL = 0.35,
//!    mirroring the CPU lamp loop), then the two-ring rim dilation + 4/2/1
//!    smooth. Re-baking an unedited world must land on the same bytes;
//!    MAKEPAD_GPU_LM_REBAKE (renderer.rs) measures that end to end.
//! 6. encode: A from the signed distance blended toward measured coverage
//!    at mixed texels (the CPU's thin-feature guard), RGB from the lamp
//!    accumulation. Region quads are expanded one texel so the pad ring
//!    keeps the "fully lit / no lamps" default.
//! 7. shadow-top plane from the GROUND region's sun depth, + two min-dilate
//!    rings (bake_top_plane's contract).
//!
//! # Why chamfer iterations instead of seed-JFA
//!
//! The encoded band is only ±4 texels, so 5 relaxation steps of the exact
//! 3/4-chamfer metric reproduce the CPU transform bit-for-bit-ish in the
//! only range that is ever decoded — with two byte channels in a plain
//! BGRA8 ping-pong. JFA needs 2x11-bit seed coordinates per class, which
//! wants integer targets for no accuracy gain inside the band.
//!
//! # Scheduling modes — the two-tier shadow contract
//!
//! The ATLAS is static-only and mode-independent: one camera-blind bake per
//! dirty kick (world edit / explicit sun change, settle-debounced by the
//! renderer), identical bytes in both modes. The bake is AMORTIZED — a kick
//! queues every region and each frame encodes at most [`DEFAULT_BAKE_BUDGET`]
//! of them, so a world appears immediately in flat light and its shadows
//! land over the next frames instead of behind a multi-second freeze. The
//! caller keeps drawing (a game view always does); [`GpuLightmapBaker::bake_progress`]
//! says whether lighting is still filling in, for an app that wants to tell
//! the player. What differs between modes is how DYNAMIC
//! casters shadow and where SUN visibility comes from at shade time:
//!
//! [`GpuLightmapMode::OnChange`] (the type's default, the slow-GPU tier):
//! the atlas and settled sun cascades hold the static shadows. Dynamics
//! cast through prebaked SDF silhouette quads ([`dynamic_shadow_tiers`]).
//!
//! [`GpuLightmapMode::Realtime`] (fast GPUs; [`GpuLightmapMode::for_gpu`]
//! picks it for desktop-class HDR GPUs): classic CASCADED
//! SHADOW MAPS — per frame, [`crate::shadow_csm`] fits ortho cascades to
//! the view frustum and ONE depth pass renders every caster (statics,
//! entity boxes, movers, skinned characters) into them, chained ahead of
//! the scene pass in the same frame's command stream. Material shaders
//! take sun visibility from a PCF compare against the cascades and IGNORE
//! the atlas A channel; the atlas serves only lamps RGB (and the models'
//! AO textures ride their own sidecars). One receive path for every
//! surface class — a mover cannot inherit ground-projected shadow
//! bookkeeping, because there is none in this tier. The steady-state atlas
//! cost in Realtime is therefore ZERO passes, exactly like OnChange; the
//! per-frame cost is the cascade depth pass.

use crate::lightmap::{plan_atlas, LmLight, LmRect, LmScene};
use crate::shadow_csm::{
    cascade_overlaps, csm_tile_clip, CsmFrame, CSM_DEPTH_WINDOW,
    CsmView, CSM_CASCADES, CSM_GRID,
};
use crate::shaders::*;
use makepad_draw::*;

/// Mirrors lightmap.rs's private constants — the GPU passes must agree with
/// the CPU conventions the material shaders were tuned against.
const RAY_OFFSET: f32 = 0.02;
/// Lowest sun (dir.y) the cascades still render for: the sun disc keeps
/// throwing gold light until it is fully below the horizon (sun.rs fades
/// it over -2..0.5 degrees), so its shadows must last as long as it does.
const CSM_MIN_SUN_Y: f32 = 0.005;

/// How the baker schedules work. Pure runtime policy — no platform
/// conditionals; switchable live via [`Renderer::set_gpu_lightmap_mode`].
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum GpuLightmapMode {
    /// The universal default (slow-GPU tier): static atlas and settled sun
    /// cascades, dynamics through the prebaked SDF quad tier.
    #[default]
    OnChange,
    /// Fast-GPU tier: per-frame cascaded shadow maps serve SUN visibility
    /// for every receiver; every caster (characters included) renders into
    /// the cascades; the SDF quad tier draws nothing.
    Realtime,
    /// No dynamic sun shadows. Cascades and SDF quads are both off;
    /// `csm_vis` returns 1 and materials see full sun. Preview / debug
    /// toggle — does not kick an OnChange atlas bake.
    Off,
}

impl GpuLightmapMode {
    /// The tier a device should boot in, by one explicit rule: Realtime
    /// cascades on a GPU that runs the HDR scene lane (float16 blend
    /// targets: every Metal device, desktop Vulkan on discrete and
    /// integrated parts) unless it is a mobile or XR part (a phone or Quest
    /// target, or an Adreno / Mali / PowerVR GPU); OnChange everywhere else
    /// (Quest, phones, the web, GL fallbacks). `vendor` and `renderer` are
    /// the lower-cased GpuInfo strings.
    pub fn for_gpu(float16_blend_targets: bool, vendor: &str, renderer: &str) -> Self {
        let mobile_target = cfg!(any(target_os = "android", target_os = "ios", target_arch = "wasm32"));
        let mobile_gpu = vendor == "arm"
            || ["qualcomm", "adreno", "mali", "powervr", "imagination"]
                .iter()
                .any(|part| vendor.contains(part) || renderer.contains(part));
        if float16_blend_targets && !mobile_target && !mobile_gpu {
            Self::Realtime
        } else {
            Self::OnChange
        }
    }
}

/// Device-local budget for the sun cascades.
///
/// `tile_resolution` is the edge of ONE cascade. The four cascade tiles sit
/// in a 2x2 grid (shadow_csm::CSM_GRID), with one R32F color target and one
/// D32 depth target, so target memory is `32 * tile_resolution^2` bytes.
/// `far_range` is the detail range (the third cascade ends near it); the
/// far cascade reaches `far_range * shadow_csm::FAR_REACH`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CsmConfig {
    pub tile_resolution: usize,
    pub far_range: f32,
}

pub const DEFAULT_CSM_CONFIG: CsmConfig = CsmConfig {
    tile_resolution: 2048,
    far_range: 80.0,
};

const MIN_CSM_TILE_RESOLUTION: usize = 256;
const MAX_CSM_TILE_RESOLUTION: usize = 4096;
const MAX_SETTLED_TILE_RESOLUTION: usize = 1024;
const MIN_CSM_FAR_RANGE: f32 = 0.05;
const MAX_CSM_FAR_RANGE: f32 = 4096.0;

impl Default for CsmConfig {
    fn default() -> Self {
        DEFAULT_CSM_CONFIG
    }
}

impl CsmConfig {
    fn clamped(tile_resolution: usize, far_range: f32) -> Self {
        Self {
            tile_resolution: tile_resolution
                .clamp(MIN_CSM_TILE_RESOLUTION, MAX_CSM_TILE_RESOLUTION),
            far_range: if far_range.is_finite() {
                far_range.clamp(MIN_CSM_FAR_RANGE, MAX_CSM_FAR_RANGE)
            } else {
                DEFAULT_CSM_CONFIG.far_range
            },
        }
    }
}

/// Runtime device policy plus optional launch-time locks. Explicit
/// `MAKEPAD_CSM_RES` / `MAKEPAD_CSM_FAR` values always win over a later
/// device-tier request (for example the sandbox's first-XR-frame cut).
#[derive(Clone, Copy, Debug)]
struct CsmPolicy {
    device: CsmConfig,
    env_resolution: Option<usize>,
    env_far_range: Option<f32>,
}

impl Default for CsmPolicy {
    fn default() -> Self {
        Self {
            device: CsmConfig::default(),
            env_resolution: std::env::var("MAKEPAD_CSM_RES")
                .ok()
                .and_then(|value| value.parse().ok()),
            env_far_range: std::env::var("MAKEPAD_CSM_FAR")
                .ok()
                .and_then(|value| value.parse().ok()),
        }
    }
}

impl CsmPolicy {
    fn effective(&self) -> CsmConfig {
        CsmConfig::clamped(
            self.env_resolution
                .unwrap_or(self.device.tile_resolution),
            self.env_far_range.unwrap_or(self.device.far_range),
        )
    }

    fn set_device(&mut self, tile_resolution: usize, far_range: f32) -> CsmConfig {
        self.device = CsmConfig::clamped(tile_resolution, far_range);
        self.effective()
    }

    /// An explicit launch resolution also overrides the settled tier's memory budget.
    fn tile_resolution(&self, mode: GpuLightmapMode) -> usize {
        let res = self.effective().tile_resolution;
        if dynamic_shadow_tiers(mode).static_csm && self.env_resolution.is_none() {
            res.min(MAX_SETTLED_TILE_RESOLUTION)
        } else {
            res
        }
    }
}

/// Which tier serves the DYNAMIC casters under a scheduling mode. ONE
/// decision point, consumed by both the renderer's SDF-quad/blob/drape draw
/// gates and its mover collection, so the two can never disagree — a caster
/// drawing both tiers doubles its shadow, drawing neither loses it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicShadowTiers {
    /// Prebaked SDF silhouette quads (plus their blob/hull fallbacks).
    pub sdf_quads: bool,
    /// Everything renders into the per-frame shadow-map cascades (and every
    /// material samples them for sun visibility).
    pub csm: bool,
    /// Static casters alone render into settled cascades. Realtime already
    /// includes them in its dynamic cascade pass.
    pub static_csm: bool,
}

pub fn dynamic_shadow_tiers(mode: GpuLightmapMode) -> DynamicShadowTiers {
    match mode {
        GpuLightmapMode::OnChange => DynamicShadowTiers {
            sdf_quads: true,
            csm: false,
            static_csm: true,
        },
        GpuLightmapMode::Realtime => DynamicShadowTiers {
            sdf_quads: false,
            csm: true,
            static_csm: false,
        },
        GpuLightmapMode::Off => DynamicShadowTiers {
            sdf_quads: false,
            csm: false,
            static_csm: false,
        },
    }
}

/// Regions one frame may bake before the rest wait for the next frame. A
/// city of 3285 lit props is 13k passes: encoded in one frame that is a
/// four-second freeze on first load, and the world does not appear at all
/// until it ends. Encoded a slice at a time, the world is on screen from
/// frame one in flat light and its shadows land over the following second.
/// `MAKEPAD_GPU_LM_BAKE_BUDGET=0` restores the everything-at-once bake (the
/// honest choice for an offline capture, where a settled frame matters and
/// no one is watching it arrive).
const DEFAULT_BAKE_BUDGET: usize = 24;

/// The ATLAS scheduling decision, pure and mode-independent: the dirty bit
/// — set only by a realized job (a world edit's settle kick), never by
/// routine mover or replication traffic — queues ALL regions once,
/// camera-blind, and a clean bit with a drained queue encodes ZERO atlas
/// passes. Realtime's per-frame work is the CASCADES, never the atlas (the
/// invariant the tests below pin for both modes).
///
/// The queue is what makes the bake amortizable: a kick fills it, every
/// frame drains at most `budget` of it (0 = no budget, the whole kick in
/// one frame), and the atlas is correct-so-far the whole way — each
/// region's chain writes only its own rect of the persistent atlas, so a
/// half-drained queue is a world whose remaining props are still flat, not
/// a world whose lighting is wrong.
///
/// `only_region` is the MAKEPAD_GPU_LM_ONLY_REGION debug pin (stage
/// dumps).
fn schedule_regions(
    dirty: &mut bool,
    queue: &mut std::collections::VecDeque<usize>,
    region_count: usize,
    only_region: Option<usize>,
    budget: usize,
) -> Vec<usize> {
    if *dirty {
        *dirty = false;
        // A fresh kick supersedes whatever the last one had left: the
        // layout it was baking is gone.
        queue.clear();
        match only_region.filter(|only| *only < region_count) {
            Some(only) => queue.push_back(only),
            None => queue.extend(0..region_count),
        }
    }
    let take = if budget == 0 {
        queue.len()
    } else {
        budget.min(queue.len())
    };
    queue.drain(..take).collect()
}

/// One caster the depth passes rasterize.
#[derive(Clone)]
pub struct GpuBakeMesh {
    pub geometry: GeometryId,
    pub transform: Mat4f,
    /// World AABB (transformed model bounds).
    pub min: Vec3f,
    pub max: Vec3f,
    /// This layer's derived Splash caster. None uses the stock or texture-cutout caster.
    pub material: Option<MoverMaterial>,
    /// A cut-out layer (leaf cards): its base-colour texture, alpha-tested
    /// in the cascades (DrawLmSunDepthCutout).
    pub cutout: Option<Texture>,
    /// Text distance fields need material coverage, not the raw badge SDF.
    /// The two scalars are ink alpha and the per-copy digit selector.
    pub msdf: Option<(crate::material_surface::MsdfText, f32, f32)>,
    /// Which cascades draw it (foliage LOD for shadows).
    pub band: CasterBand,
}

/// A run of consecutive static casters (`start..end` of their list) and
/// the union of their world bounds: a cascade that misses the run skips
/// all of it. Built with the list, which keeps each layer's copies in
/// spatial order, so a run is a small patch of the world.
#[derive(Clone, Copy, Debug)]
pub struct CasterBlock {
    pub start: u32,
    pub end: u32,
    pub min: Vec3f,
    pub max: Vec3f,
}

/// Static casters for the cascades: a list and its blocks (none: every
/// caster is tested on its own).
#[derive(Clone, Copy)]
pub struct CasterSlice<'a> {
    pub casters: &'a [GpuBakeMesh],
    pub blocks: &'a [CasterBlock],
}

/// Casters a host draws itself: geometry the renderer holds no mesh of. The cascade pass asks
/// them per cascade, after its own casters.
pub trait CascadeCasters {
    /// Changes when what they draw changes: the cascades are kept while this and their fit hold.
    fn revision(&self) -> u64;
    /// Draws into one cascade's tile of the open pass; how many draws it added.
    fn draw_cascade(&mut self, cx: &mut CxDraw, at: &CascadeTile) -> usize;
}

/// One cascade of the pass being drawn. With z01 the cascade's own depth, a caster's clip position
/// is `(ndc_x * tile.x + tile.z, ndc_y * tile.y + tile.w, z01 * depth.0 + depth.1, 1)`.
pub struct CascadeTile<'a> {
    pub cascade: &'a crate::shadow_csm::CsmCascade,
    /// The next finer cascade, which may already hold a caster's whole shadow
    /// ([`crate::shadow_csm::cascade_holds_shadow`]).
    pub finer: Option<&'a crate::shadow_csm::CsmCascade>,
    pub tile: Vec4f,
    pub depth: (f32, f32),
    /// The tile in target pixels, where the backend applies it.
    pub scissor: Option<[u32; 4]>,
}

pub(crate) struct TracedGroup {
    pub(crate) geometry: GeometryId,
    pub(crate) transform: Mat4f,
    pub(crate) min: Vec3f,
    pub(crate) max: Vec3f,
}

/// Published groups share their program's volume binding and tile pitch.
#[derive(Default)]
pub(crate) struct TracedSunBatch {
    pub(crate) groups: Vec<TracedGroup>,
    pub(crate) draw: Option<DrawTracedSun>,
    pub(crate) draw_serial: u64,
}

#[derive(PartialEq)]
struct TracedCasterKey {
    draw_serial: u64,
    volumes: [Option<(TextureId, u64)>; 2],
    geometry: GeometryId,
    geometry_generation: u64,
    transform: Mat4f,
    min: Vec3f,
    max: Vec3f,
}

/// Far CSM cascades trace occupied `2³` coarse cells instead of fine `1³`
/// voxels once a shadow texel spans at least `1.5×` the volume's cell pitch.
#[inline]
fn traced_cascade_coarse_only(texel_world: f32, pitch: Option<f32>) -> f32 {
    match pitch {
        Some(pitch) if pitch.is_finite() && pitch > 0.0 && texel_world >= 1.5 * pitch => 1.0,
        _ => 0.0,
    }
}

#[inline]
fn traced_batch_pitch(cx: &Cx, draw: &DrawTracedSun) -> Option<f32> {
    let (offset, slots) = draw.draw_vars.uniform_range(cx, live_id!(trace_cells_per_unit))?;
    if slots == 0 {
        return None;
    }
    let cells_per_unit = *draw.draw_vars.dyn_uniforms.get(offset)?;
    (cells_per_unit.is_finite() && cells_per_unit > 0.0).then(|| cells_per_unit.recip())
}

/// Runs of up to 32 consecutive casters.
pub fn caster_blocks(casters: &[GpuBakeMesh]) -> Vec<CasterBlock> {
    casters.chunks(32).enumerate().map(|(k, run)| {
        let (mut min, mut max) = (run[0].min, run[0].max);
        for m in &run[1..] {
            min = v3(min.x.min(m.min.x), min.y.min(m.min.y), min.z.min(m.min.z));
            max = v3(max.x.max(m.max.x), max.y.max(m.max.y), max.z.max(m.max.z));
        }
        CasterBlock { start: (k * 32) as u32, end: (k * 32 + run.len()) as u32, min, max }
    }).collect()
}

/// The casters of `slices` in blocks that reach cascade `casc`, in list order.
fn casters_reaching<'a>(slices: &'a [CasterSlice<'a>], casc: &'a crate::shadow_csm::CsmCascade) -> impl Iterator<Item = &'a GpuBakeMesh> + 'a {
    slices.iter().flat_map(move |s| {
        let whole = std::iter::once((0, s.casters.len())).filter(move |_| s.blocks.is_empty());
        let blocks = s.blocks.iter()
            .filter(move |b| cascade_overlaps(casc, b.min, b.max) && crate::shadow_csm::cascade_sees(casc, b.min, b.max))
            .map(|b| (b.start as usize, b.end as usize));
        whole.chain(blocks).flat_map(move |(a, e)| s.casters[a..e].iter())
    })
}

/// A model with a far stand-in (impostor.rs) casts its own layers into the
/// near cascade and only its stand-in's cards into the others: a hillside
/// of trees there is a few thousand alpha-cut quads, not millions of
/// triangles. (An opaque ~100-triangle crown proxy for the outer cascades
/// was measured slower on the M4 than the cards: the cost there is per
/// instance and vertex, not the alpha test.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CasterBand {
    #[default]
    All,
    Near,
    Far,
}

impl CasterBand {
    /// Cascade 0 (the first ~10 m) takes the tree's own layers, every
    /// outer one (to ~320 m) its stand-in: a tree casts in every cascade
    /// that covers it, so its shadow never cuts in as it nears, and the
    /// receivers cross-fade each seam between two of them.
    pub fn draws_in(self, cascade: usize) -> bool {
        match self { CasterBand::All => true, CasterBand::Near => cascade == 0, CasterBand::Far => cascade >= 1 }
    }
}

/// A dynamic caster for Realtime mode's depth passes. No identity, no
/// history: Realtime is stateless, every visible region re-bakes with the
/// current caster set each frame.
pub struct GpuLmMover {
    pub geometry: GeometryId,
    pub transform: Mat4f,
    /// Model-space bounds (lamp-face culling via the world transform).
    pub min: Vec3f,
    pub max: Vec3f,
    /// Skinned casters (characters): rest mesh in `geometry`, pose from the
    /// frame's joint palette. `None` = rigid.
    pub skin: Option<GpuLmSkin>,
    pub morph: Option<crate::asset_morph::DepthMorph>,
    /// A Splash material's derived caster (custom_material.rs): its
    /// displaced or alpha-tested shadow instead of the stock one.
    pub material: Option<MoverMaterial>,
}

/// The derived caster a layer's material asked for, and what it binds.
#[derive(Clone)]
pub struct MoverMaterial {
    pub shader: DrawShaderId,
    pub params: Vec4f,
    /// Alpha under this cuts the caster (Mask); 0 = none.
    pub cutoff: f32,
    /// The layer's base texture (the Mask test samples it).
    pub texture: Texture,
}

/// A skinned mover's pose source: the frame's shared joint-palette texture
/// and this caster's first texel in it — exactly what the visible
/// DrawSceneSkinnedGpu draw binds, so bake and picture skin identically.
#[derive(Clone)]
pub struct GpuLmSkin {
    pub joint_tex: Texture,
    pub joint_base: f32,
}

/// Last submitted static bindings. A host can overwrite its model list in place,
/// so comparing the new inputs needs a snapshot independent of the placed list.
#[derive(Default)]
pub(crate) struct StaticCasterBindings {
    pub tracking: bool,
    pub copies: Vec<SubmittedCasterBinding>,
    pub layout: u64,
    pub key: u64,
}

pub(crate) struct SubmittedCasterBinding {
    pub slot: usize,
    pub model: Option<usize>,
    pub material: Option<crate::renderer::CustomMaterialInstance>,
    pub layers: Vec<crate::renderer::LayerMaterialInstance>,
}

/// A snapshot the renderer hands over on the settle path (the same moment
/// the CPU bake used to be kicked).
pub struct GpuBakeJob {
    /// Layout identity; a completed atlas cannot bind to a newer model list.
    pub world_revision: (u64, u64),
    pub scene: LmScene,
    /// Parallel to `scene.meshes`: each instance's GPU geometry.
    pub mesh_geometry: Vec<GeometryId>,
    /// Parallel to `scene.meshes`. A chart has one geometry, so a copy with
    /// per-layer bindings uses the stock caster. An instance-wide binding can cut it.
    pub mesh_materials: Vec<Option<MoverMaterial>>,
    /// Parallel to `scene.meshes`: the placed-model index each region maps
    /// back to (for the renderer's lm_remaps).
    pub mesh_map: Vec<usize>,
    /// Static instances WITHOUT a lightmap layout of their own (no AO
    /// bake): they own no region — they light analytically — but they still
    /// stand in the sun, so they join every sun-depth pass as casters. A
    /// fence without a bake used to throw no shadow at all.
    pub casters_only: Vec<GpuBakeMesh>,
    /// World xz rect of the ground region (x0, z0, span, span).
    pub terrain_world: Option<Vec4f>,
    /// Why this bake was scheduled, for the log. The bake is the one thing
    /// in the frame that can change a settled picture seconds after the
    /// world appeared, so it says so out loud.
    pub trigger: BakeTrigger,
}

/// What asked for a bake. Purely for the log line — a blowout that "pops
/// in" has to be attributable to the run that caused it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BakeTrigger {
    /// The first bake of a realm: the world just loaded.
    #[default]
    FirstBake,
    /// The world changed — an edit, a re-eval, streamed-in props.
    WorldEdit,
    /// The sun moved far enough to restrengthen the lamps.
    SunChange,
    /// A material that fell back during the bake can now draw its caster.
    CasterReady,
}

impl BakeTrigger {
    fn label(self) -> &'static str {
        match self {
            BakeTrigger::FirstBake => "first bake",
            BakeTrigger::WorldEdit => "world edit / re-eval",
            BakeTrigger::SunChange => "sun change",
            BakeTrigger::CasterReady => "material caster ready",
        }
    }
}

/// The sum a lamp is allowed to leave on flat, unshadowed, up-facing
/// ground: daylight plus every pool that reaches it. Above 1.0 the frame
/// clips — a near-white albedo goes to pure white with the warm rim of the
/// tint's red channel saturating first. `lightmap::lamp_daylight_scale` is
/// the rail that keeps this true; this constant is what the bake CHECKS,
/// so a future path that skips the rail is caught by its own log line
/// instead of by a screenshot.
const LM_EXPOSURE_CEILING: f32 = 1.0;

/// What the renderer stores when a scheduled layout is first realized.
pub struct GpuLmDelivery {
    pub world_revision: (u64, u64),
    pub atlas: Texture,
    pub top: (Texture, f32, f32),
    pub size: usize,
    pub mesh_rects: Vec<LmRect>,
    pub planar_rects: Vec<LmRect>,
    pub mesh_map: Vec<usize>,
    pub terrain_world: Option<Vec4f>,
}

/// A fitted sun (or lamp-face) camera as shader rows:
/// `dot(row.xyz, world) + row.w` = ndc x / ndc y / z01.
#[derive(Clone, Copy)]
struct SunCam {
    rx: Vec4f,
    ry: Vec4f,
    rz: Vec4f,
    /// z01 span in world units (decodes z01 deltas back to distances).
    zr: f32,
    /// Depth bias in z01 units, scaled by the map's texel footprint.
    bias01: f32,
}

struct GroundInfo {
    /// World rect (x0, z0, span_x, span_z).
    world: Vec4f,
    /// Heightfield decode: (origin_x, origin_z, cell, n).
    hf: Vec4f,
    heights_tex: Texture,
    /// Shadow-top encode window.
    top_base: f32,
    top_range: f32,
}

enum RegionKind {
    /// Index into `BakeState::meshes`.
    Mesh(usize),
    Ground,
}

struct Region {
    rect: LmRect,
    kind: RegionKind,
    /// World bounds of the receiver (light culling, sun camera fit).
    min: Vec3f,
    max: Vec3f,
    /// Measured chart density, atlas texels per world unit of SURFACE
    /// (lightmap::chart_density; ground = rect over span). Converts the
    /// world-space sun band into this region's texels at encode time.
    tpu: f32,
}

struct BakeTextures {
    atlas: Texture,
    top_a: Texture,
    top_b: Texture,
    cov: Texture,
    lamp_a: Texture,
    lamp_b: Texture,
    dt_a: Texture,
    dt_b: Texture,
    mask_a: Texture,
    mask_b: Texture,
    sun_depth: Texture,
    sun_depth_z: Texture,
    /// FAR sun depth (max z01 = the surface nearest the GROUND along the
    /// ray): the shadow-top plane records where a ground ray is first
    /// BLOCKED, i.e. a slab's underside — the CPU bake's
    /// `scene_nearest_block` semantics. The near map would put the blocker
    /// at the slab's TOP, and every receiver at that height re-shadowed.
    sun_far: Texture,
    lamp_depth: Texture,
    lamp_depth_z: Texture,
    mask_w: usize,
    mask_h: usize,
}

/// The realized layout: everything a frame's passes read.
struct BakeState {
    size: usize,
    regions: Vec<Region>,
    meshes: Vec<GpuBakeMesh>,
    /// Prefix of `meshes` that owns lightmap regions. The suffix is the
    /// caster-only snapshot used by atlas passes. Realtime takes uncharted
    /// statics from the renderer's per-layer registry.
    region_mesh_count: usize,
    /// In mesh order, so cut-out draws follow the opaque geometry without a second scene walk.
    material_meshes: Vec<usize>,
    /// All occluder boxes packed as one world-space triangle soup.
    box_geometry: Option<Geometry>,
    lights: Vec<LmLight>,
    /// All regions of an amortized bake use the same sun snapshot.
    sun_dir: Vec3f,
    ground: Option<GroundInfo>,
    /// Scene AABB (casters + ground) — bounds every sun camera's near plane
    /// and the cascades' z windows.
    scene_min: Vec3f,
    scene_max: Vec3f,
    tex: BakeTextures,
}

/// All the baker's draw shaders, lazily constructed from their script
/// type defaults.
struct LmDraws {
    zero: DrawLmZero,
    sun_depth: DrawLmSunDepth,
    sun_depth_cutout: DrawLmSunDepthCutout,
    /// Far stand-ins' quads, turned to the sun (shaders/lm_depth.rs).
    sun_depth_impostor: DrawLmSunDepthImpostor,
    sun_depth_inside: DrawLmSunDepthInside,
    sun_depth_skinned: DrawLmSunDepthSkinned,
    /// Splash materials' derived casters: one draw struct, the variant's
    /// shader swapped in per caster (every variant has this struct's layout).
    material_shadow: Option<crate::custom_material::DrawMaterialShadow>,
    lamp_depth: DrawLmLampDepth,
    gather_mesh: DrawLmSunGatherMesh,
    gather_ground: DrawLmSunGatherGround,
    despeckle: DrawLmDespeckle,
    downsample: DrawLmDownsample,
    chamfer: DrawLmChamfer,
    lamp_mesh: DrawLmLampGatherMesh,
    lamp_ground: DrawLmLampGatherGround,
    lamp_dilate: DrawLmLampDilate,
    encode: DrawLmEncode,
    top: DrawLmTop,
    top_dilate: DrawLmTopDilate,
}

/// THE ZERO FOOTPRINT of one batch: every region it is about to bake, each
/// over the rect the bake actually writes ([`LmRect::padded`] — the chart
/// rect plus the pad ring the encode stamps and the dilate reads).
///
/// Exactly the batch, and nothing else: a region this batch does NOT bake
/// keeps its content, which is what makes the amortized kick (24 regions a
/// frame) and any partial re-bake correct — and the pack's gutter
/// (`lightmap::LM_PAD`) guarantees a padded rect can never reach into a
/// neighbouring region's texels.
fn batch_zero_rects(regions: &[Region], batch: &[usize], size: usize) -> Vec<LmRect> {
    batch.iter().map(|ri| regions[*ri].rect.padded(size)).collect()
}

/// Hard-zero one footprint rect in the pass that is currently open.
/// Blending is off in `DrawLmZero`, so this is a real clear, not another
/// accumulation.
fn zero_rect(cx: &mut CxDraw, d: &mut DrawLmZero, rect: LmRect, size: usize, fill: Vec4f) {
    d.quad_a = rect.uv_remap(size);
    d.fill_a = fill;
    if d.draw_vars.can_instance() {
        cx.add_instance(&mut d.draw_vars);
    }
}

/// Grow `pool` to `n` reusable passes. A free function rather than a method
/// so the atlas chain and the cascade chain can each own a pool while the
/// baker keeps the rest of its state borrowable.
fn ensure_pool(pool: &mut Vec<BakePass>, cx: &mut Cx, n: usize, time: Option<f32>) {
    while pool.len() < n {
        let pass = crate::renderer::new_scene_pass(cx, "lightmap", time);
        // Recover the pool index of this pass id: pass ids are small
        // (one per pass ever alive), so a linear probe terminates fast.
        let probe = (0..1_000_000)
            .find(|i| pass.id_equals(*i))
            .unwrap_or(usize::MAX);
        pool.push(BakePass {
            pass,
            list: DrawList::new(cx),
            probe,
            sun_depth_binding: None,
        });
    }
}

/// Pool indices in execution order (descending pass id), truncated to the
/// `n` passes this frame actually encodes.
fn pass_order(pool: &[BakePass], n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..pool.len()).collect();
    order.sort_by(|a, b| pool[*b].probe.cmp(&pool[*a].probe));
    order.truncate(n);
    order
}

struct BakePass {
    pass: DrawPass,
    list: DrawList,
    /// Probed pool index of the pass id — the execution order sorts by
    /// this DESCENDING so the platform's child-before-parent insertion
    /// yields exactly the chain order (a child must carry a HIGHER id than
    /// the pass that consumes its output).
    probe: usize,
    /// Last atlas batch and position at which this pass acquired its current sun-depth binding.
    sun_depth_binding: Option<(u64, usize)>,
}

/// One frame's chained pass sequence over the (persistent) pool: opens
/// passes in execution order, wiring each pass's parent to the NEXT one so
/// the platform renders them in exactly this order, ending at the pass
/// currently being drawn (the game's 3D pass).
struct PassSeq<'a> {
    pool: &'a mut Vec<BakePass>,
    /// Pool indices in execution order (descending pass id).
    order: Vec<usize>,
    cursor: usize,
    /// The atlas sun targets and their shared depth attachment. Cascades have their own pool.
    sun_targets: Option<([TextureId; 2], TextureId, u64)>,
}

impl<'a> PassSeq<'a> {
    fn open(
        &mut self,
        cx: &mut CxDraw,
        w: usize,
        h: usize,
        color: &Texture,
        clear: DrawPassClearColor,
        depth: Option<&Texture>,
    ) -> usize {
        let n = self.order.len();
        let k = self.cursor;
        self.cursor += 1;
        // Parent chain: pass k renders before pass k+1; the tail parents to
        // whatever pass is open right now.
        if k + 1 < n {
            let parent_id = self.pool[self.order[k + 1]].pass.draw_pass_id();
            self.pool[self.order[k]].pass.set_pass_parent(cx.cx, parent_id);
        } else {
            cx.make_child_pass(&self.pool[self.order[k]].pass);
        }
        let bp = &mut self.pool[self.order[k]];
        bp.sun_depth_binding = self.sun_targets.and_then(|(colors, z, batch)| {
            (depth.is_some_and(|t| t.texture_id() == z) && colors.contains(&color.texture_id()))
                .then_some((batch, k))
        });
        cx.begin_pass(&bp.pass, Some(1.0));
        bp.pass.set_size(cx.cx, dvec2(w as f64, h as f64));
        bp.pass.clear_color_textures(cx.cx);
        bp.pass.set_color_texture(cx.cx, color, clear);
        match depth {
            Some(t) => {
                bp.pass
                    .set_depth_texture(cx.cx, t, DrawPassClearDepth::ClearWith(1.0));
            }
            None => {
                bp.pass.clear_depth_texture(cx.cx);
            }
        }
        bp.list.begin_always(cx);
        self.order[k]
    }

    fn close(&mut self, cx: &mut CxDraw, idx: usize) {
        let bp = &mut self.pool[idx];
        bp.list.end(cx);
        cx.end_pass(&bp.pass);
    }
}

pub struct GpuLightmapBaker {
    scene_time: Option<f32>,
    mode: GpuLightmapMode,
    /// CSM resolution/range are presentation policy, not realm
    /// state. They survive realm switches and may change live.
    csm_policy: CsmPolicy,
    /// See [`GpuLightmapBaker::set_csm_far_reach`].
    csm_far_reach: f32,
    /// See [`GpuLightmapBaker::set_csm_near_bounds`].
    csm_near: Option<(Vec3f, Vec3f)>,
    /// A job scheduled by the renderer, realized on the next draw.
    pending: Option<GpuBakeJob>,
    /// Keep the previous completed atlas visible until every new region is
    /// encoded. Publishing on realization exposed an empty atlas each kick.
    pending_delivery: Option<GpuLmDelivery>,
    state: Option<BakeState>,
    draws: Option<Box<LmDraws>>,
    pool: Vec<BakePass>,
    atlas_batch: u64,
    fallback_shaders: Vec<DrawShaderId>,
    fallback_pass: Option<DrawPassId>,
    fallback_checked_at: Option<u64>,
    pub(crate) caster_ready_revision: u64,
    pub(crate) caster_ready_kick: bool,
    pub(crate) caster_bindings: StaticCasterBindings,
    /// The baker owns both cascade tiers' targets because a world can have no
    /// realized lightmap atlas. Tying them to the atlas used to drop every
    /// dynamic shadow when F8 switched such a world to Realtime.
    /// OnChange keeps the four tiles resident. At the capped 1024 tile edge,
    /// the Rf32 colour and D32 depth attachments use 16 MiB each (32 MiB total).
    /// Off releases both attachments.
    csm_tex: Option<Texture>,
    csm_depth: Option<Texture>,
    /// Targets a tier or resolution change let go, their storage released at
    /// the next `sync_csm_targets`. Dropping our handles alone frees nothing
    /// while a receiver that does not draw in the new tier (another lane
    /// variant, the fog march) still binds the old depth.
    csm_spent: Vec<Texture>,
    /// One cascade tile's edge, texels — latched when the targets allocate,
    /// so a live `set_csm_config` can never mix a new inverse resolution
    /// with an old target.
    csm_res: usize,
    /// The cascade pass owns its own one-entry pool: it is encoded on
    /// frames where the atlas encodes nothing, and both chains hang off the
    /// 3D pass independently.
    csm_pool: Vec<BakePass>,
    /// The whole dirt model, both modes: the next run queues ALL atlas
    /// regions for re-bake. Set only by a realized job — the atlas is
    /// static-only and mode-independent, so mode switches never touch it.
    dirty: bool,
    /// Regions of the current kick still to bake, drained `bake_budget` at
    /// a time. Non-empty means "the lighting is still filling in".
    bake_queue: std::collections::VecDeque<usize>,
    /// Regions in the kick that filled `bake_queue` — the denominator of
    /// [`Self::bake_progress`].
    bake_total: usize,
    /// Regions per frame (0 = the whole kick at once); see
    /// [`DEFAULT_BAKE_BUDGET`].
    bake_budget: usize,
    /// This kick's accumulated cost, so the finish can report the whole
    /// bake instead of one slice of it.
    bake_frames: u32,
    bake_passes: usize,
    bake_us: u64,
    /// This frame's fitted cascades for the renderer's material uniforms.
    csm_last: Option<CsmFrame>,
    /// Whether the sun can serve a binding. The first world draw sets the actual elevation.
    csm_sun_up: bool,
    /// World-space snap distance, derived when the device budget changes.
    settled_cell: f32,
    /// Inputs of the settled rings in `csm_tiles`. A caster invalidation also
    /// invalidates the keep, since their world bounds contribute to the fit.
    settled_fit: Option<SettledFit>,
    /// The cascade filter's rotation seed for the frames that follow
    /// ([`CsmFrame::seed`]).
    csm_seed: f32,
    /// The last announced `(static, live)` caster counts. A scene can upload
    /// after the first empty Realtime frame, so count changes announce again
    /// instead of leaving the log permanently claiming zero casters.
    csm_logged: Option<(usize, usize)>,
    /// Realtime perf probe accumulators (`MAKEPAD_GPU_LM_PERF=1` logs the
    /// per-frame cascade-encode averages every 120 frames).
    rt_frames: u64,
    rt_us: u64,
    /// Last Realtime frame: (static casters, movers, CPU encode us); zero
    /// when the cascades did not render.
    csm_frame_stats: (usize, usize, u64),
    /// GPU time of the cascade pass, ms: an exponential average of the
    /// command-buffer samples the backend reports (Metal; 0 elsewhere).
    csm_gpu_ms: f32,
    /// Caster instances the last cascade pass encoded, summed over the
    /// cascades after per-cascade culling.
    csm_draws: usize,
    pub(crate) csm_kept: bool,
    /// The last frame's cascades hold every caster it has: drawn from a
    /// clear (with or without casters in view) or kept from the drawing
    /// before. False when they did not render, or published only lit.
    pub(crate) csm_whole: bool,
    /// An aux draw is recording (a map that shades nothing with the sun):
    /// its receivers take the off binding, never the scene's cascades.
    csm_unbound: bool,
    /// The drawing (`Cx::drawing_id`) whose scene draw ran the cascade step
    /// last: a view of the frame binds `csm_last` only when it is its own.
    csm_drawing: Option<u64>,
    csm_mover_bounds: Vec<(Vec3f, Vec3f)>,
    /// Admitted batches for this recording of the realtime cascades.
    pub(crate) traced_casters: Vec<std::rc::Rc<std::cell::RefCell<TracedSunBatch>>>,
    traced_drawn: Vec<TracedCasterKey>,
    traced_scratch: Vec<TracedCasterKey>,
    /// Rigid movers grouped by geometry (scratch, per frame).
    csm_mover_order: Vec<usize>,
    /// The cascades the tiles were rendered with this frame (receivers
    /// compare against them).
    csm_tiles: CsmFrame,
    /// A 1x1 sampled depth texture parked in the `csm_map` slot while the
    /// tier is off: the slot is a depth texture in every material family.
    csm_fallback: Option<Texture>,
    /// The host's per-element lookup, read by the cascades' casters
    /// (`Renderer::set_element_lookup`), and the host's key of what the
    /// casters read in it.
    element_lookup: Option<(Texture, [f32; 4])>,
    element_lookup_casters: u64,
    /// What the cascade target holds: the inputs it was drawn from and the
    /// repaint it was recorded at. While they stay the same the target is
    /// kept instead of drawn again (a part dragged that casts no cascade
    /// shadow, a settled view drawn for anything else). Anything that
    /// changes what a caster draws clears it ([`Self::csm_casters_changed`]).
    csm_drawn: Option<(CsmDrawn, u64)>,
    /// What the host draws into the cascades itself.
    cascade_casters: Option<std::rc::Rc<std::cell::RefCell<dyn CascadeCasters>>>,
}

/// The inputs of one cascade drawing, compared whole: the fitted cascades
/// (sun, camera, scene bounds, resolution all land in them) and the element
/// lookup the casters read.
#[derive(Clone, Copy, PartialEq)]
struct CsmDrawn {
    frame: [crate::shadow_csm::CsmCascade; CSM_CASCADES],
    res: usize,
    lookup: Option<(TextureId, [u32; 4], u64)>,
    casters: u64,
}

#[derive(Clone, Copy)]
struct SettledFit {
    eye: Vec3f,
    sun: Vec3f,
    disc: Option<([f32; 2], f32)>,
    light_dir: Vec3f,
    scene_bounds: Option<(Vec3f, Vec3f)>,
}

impl GpuLightmapBaker {
    fn collect_traced_keep_key(&mut self, cx: &Cx) -> bool {
        self.traced_scratch.clear();
        for batch in &self.traced_casters {
            let batch = batch.borrow();
            let draw = batch.draw.as_ref().expect("admitted Sun draw");
            let mut volumes = [None; 2];
            for (key, volume) in volumes.iter_mut().zip(draw.draw_vars.texture_slots.iter().flatten()) {
                let Some(texels) = volume.uploaded_texel_generation(cx) else { return false };
                *key = Some((volume.texture_id(), texels));
            }
            self.traced_scratch.extend(batch.groups.iter().map(|g| TracedCasterKey {
                draw_serial: batch.draw_serial, volumes,
                geometry: g.geometry, geometry_generation: cx.geometries[g.geometry].data_generation,
                transform: g.transform, min: g.min, max: g.max,
            }));
        }
        true
    }
}

impl Default for GpuLightmapBaker {
    fn default() -> Self {
        let csm_policy = CsmPolicy::default();
        let config = csm_policy.effective();
        Self {
            mode: GpuLightmapMode::default(),
            csm_policy,
            csm_far_reach: 0.0,
            csm_near: None,
            pending: None,
            pending_delivery: None,
            state: None,
            draws: None,
            scene_time: None,
            pool: Vec::new(),
            atlas_batch: 0,
            fallback_shaders: Vec::new(),
            fallback_pass: None,
            fallback_checked_at: None,
            caster_ready_revision: 0,
            caster_ready_kick: false,
            caster_bindings: Default::default(),
            csm_tex: None,
            csm_depth: None,
            csm_spent: Vec::new(),
            csm_res: DEFAULT_CSM_CONFIG.tile_resolution,
            csm_pool: Vec::new(),
            dirty: false,
            bake_queue: std::collections::VecDeque::new(),
            bake_total: 0,
            bake_budget: bake_budget_from_env(),
            bake_frames: 0,
            bake_passes: 0,
            bake_us: 0,
            csm_last: None,
            csm_sun_up: true,
            settled_cell: crate::shadow_csm::settled_cell(config.far_range, csm_policy.tile_resolution(GpuLightmapMode::OnChange) as f32),
            settled_fit: None,
            csm_seed: 0.0,
            csm_logged: None,
            rt_frames: 0,
            rt_us: 0,
            csm_frame_stats: (0, 0, 0),
            csm_gpu_ms: 0.0,
            csm_draws: 0,
            csm_kept: false,
            csm_whole: false,
            csm_unbound: false,
            csm_drawing: None,
            csm_mover_bounds: Vec::new(),
            traced_casters: Vec::new(),
            traced_drawn: Vec::new(),
            traced_scratch: Vec::new(),
            csm_mover_order: Vec::new(),
            csm_tiles: CsmFrame::default(),
            csm_fallback: None,
            element_lookup: None,
            element_lookup_casters: 0,
            csm_drawn: None,
            cascade_casters: None,
        }
    }
}

/// `MAKEPAD_GPU_LM_BAKE_BUDGET` regions per frame, else the default. Read
/// once per baker rather than per frame: this is a launch policy, and a
/// bake that changed budget halfway through would report nonsense progress.
fn take_completed_delivery<T>(delivery: &mut Option<T>, dirty: bool, remaining: usize) -> Option<T> {
    if dirty || remaining != 0 { None } else { delivery.take() }
}

fn bake_budget_from_env() -> usize {
    std::env::var("MAKEPAD_GPU_LM_BAKE_BUDGET")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_BAKE_BUDGET)
}

fn v3(x: f32, y: f32, z: f32) -> Vec3f {
    Vec3f { x, y, z }
}

/// One smoothing step for a GPU pass timer (about a 16-sample window);
/// the first sample seeds it.
pub(crate) fn ema_ms(avg: f32, sample: f64) -> f32 {
    let sample = sample as f32;
    if avg <= 0.0 { sample } else { avg + (sample - avg) * 0.0625 }
}

/// The slot a cut-out caster's alpha texture (`tex`) binds to. The depth
/// casters inherit `morph_map` from DrawLmSunDepth, so `tex` is NOT slot 0:
/// binding the alpha at 0 fed it to the morph lane and left the alpha test
/// reading whatever the slot held last — stand-in cards cast nothing, or
/// (with a float palette left bound) their whole rectangles, which a low
/// sun stretches into long straight-edged bands.
pub(crate) fn cutout_slot(cx: &Cx, dv: &DrawVars) -> Option<usize> {
    let id = dv.draw_shader_id?;
    cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == live_id!(tex))
}

#[derive(Clone, Copy)]
enum SunCasterDraw {
    Stock,
    Derived,
    Fallback(DrawShaderId),
}

fn new_material_shadow(cx: &mut Cx) -> Option<crate::custom_material::DrawMaterialShadow> {
    cx.try_with_vm(|vm| {
        crate::custom_material::register(vm);
        crate::custom_material::DrawMaterialShadow::script_new_with_default(vm)
    })
}

/// Both sun tiers use the pass projection (rows, flip, tile and scissor) set on
/// `stock`. Lamp cube faces have a different projection and keep their stock caster.
fn draw_sun_caster(
    cx: &mut CxDraw,
    stock: &mut DrawLmSunDepth,
    shadow: &mut Option<crate::custom_material::DrawMaterialShadow>,
    create_shadow: &mut bool,
    material: Option<&MoverMaterial>,
    geometry: GeometryId,
    transform: Mat4f,
    morph: Option<&crate::asset_morph::DepthMorph>,
) -> SunCasterDraw {
    // Waiting: the drawer or the caster's pipeline in this pass is not there
    // yet, and a later answer can change that. A ready caster that still
    // cannot instance would not, so it draws stock without asking again.
    let mut waiting = false;
    if let Some(mat) = material {
        if std::mem::take(create_shadow) {
            *shadow = new_material_shadow(cx.cx);
        }
        waiting = shadow.is_none() || !cx.draw_shader_ready_here(mat.shader);
        if let Some(dm) = shadow.as_mut().filter(|_| !waiting) {
            dm.draw_vars.draw_shader_id = Some(mat.shader);
            dm.set_morph(cx.cx, morph);
            dm.depth.depth.flip_a = stock.flip_a;
            dm.depth.depth.tile_a = stock.tile_a;
            dm.depth.depth.draw_vars.options.scissor = stock.draw_vars.options.scissor;
            dm.depth.depth.sun_rx = stock.sun_rx;
            dm.depth.depth.sun_ry = stock.sun_ry;
            dm.depth.depth.sun_rz = stock.sun_rz;
            dm.depth.depth.transform = transform;
            dm.params = mat.params;
            dm.cutoff = mat.cutoff;
            dm.draw_vars.geometry_id = Some(geometry);
            if let Some(slot) = cutout_slot(cx.cx, &dm.draw_vars) {
                dm.draw_vars.set_texture(slot, &mat.texture);
            }
            if dm.draw_vars.can_instance() {
                cx.add_instance(&mut dm.draw_vars);
                return SunCasterDraw::Derived;
            }
        }
    }
    stock.set_morph(cx.cx, morph);
    stock.transform = transform;
    stock.draw_vars.geometry_id = Some(geometry);
    if stock.draw_vars.can_instance() {
        cx.add_instance(&mut stock.draw_vars);
    }
    match material {
        Some(m) if waiting => SunCasterDraw::Fallback(m.shader),
        _ => SunCasterDraw::Stock,
    }
}

fn draw_atlas_sun_depth(
    cx: &mut CxDraw, draws: &mut LmDraws, state: &BakeState, cam: SunCam, flip: Vec4f,
    create_shadow: &mut bool, fallbacks: &mut Vec<DrawShaderId>,
) {
    let stock = &mut draws.sun_depth;
    stock.sun_rx = cam.rx;
    stock.sun_ry = cam.ry;
    stock.sun_rz = cam.rz;
    stock.flip_a = flip;
    stock.tile_a = FULL_TILE;
    stock.draw_vars.options.scissor = None;
    for mesh in state.meshes.iter().filter(|m| m.material.is_none()) {
        draw_sun_caster(cx, stock, &mut draws.material_shadow, create_shadow, None,
            mesh.geometry, mesh.transform, None);
    }
    if let Some(boxes) = &state.box_geometry {
        draw_sun_caster(cx, stock, &mut draws.material_shadow, create_shadow, None,
            boxes.geometry_id(), Mat4f::identity(), None);
    }
    for &i in &state.material_meshes {
        let mesh = &state.meshes[i];
        if let SunCasterDraw::Fallback(shader) = draw_sun_caster(cx, stock, &mut draws.material_shadow,
            create_shadow, mesh.material.as_ref(), mesh.geometry, mesh.transform, None)
        {
            if !fallbacks.contains(&shader) { fallbacks.push(shader); }
        }
    }
}

fn csm_caster_counts(
    state: Option<&BakeState>,
    registered_statics: usize,
    live: usize,
) -> (usize, usize) {
    (
        state.map_or(0, |state| state.region_mesh_count) + registered_statics,
        live,
    )
}

/// The one number a region's exposure report is about: what the brightest
/// texel of `region` can read once the bake lands, and how it got there.
struct RegionExposure {
    /// Lamps whose reach touches the region.
    lamps: usize,
    /// The brightest lamp light any texel of the region can receive.
    /// Evaluated AT each touching bulb's own hot spot and summed there, so
    /// two pools 26 m apart do not add into a number neither of them
    /// delivers — a report that cries wolf is worse than no report.
    lamp_peak: f32,
    /// `daylight + lamp_peak`: the composite an unshadowed, flat, up-facing
    /// texel of this region reads on an albedo of 1. Over
    /// [`LM_EXPOSURE_CEILING`] the frame CLIPS.
    sum: f32,
    /// GROUND regions only: how many texels the pools drive past the
    /// FRAME's clip point. `LM_LAMP_SAT_TEXELS` of them is the collar a
    /// fixture is allowed (5cf85a720: "a lamp may blow out a 1.13 m collar,
    /// never the street"); more than that is the street.
    clip_texels: f32,
}

fn region_exposure(
    region: &Region,
    lights: &[LmLight],
    daylight: f32,
    texels_per_unit: f32,
) -> RegionExposure {
    use crate::lightmap::{
        lamp_ground_light, lamp_ground_texels_over, lamp_mount_from_radius, lamp_peak_in_box,
        LM_LAMP_CEIL,
    };
    let ground = matches!(region.kind, RegionKind::Ground);
    let headroom = (LM_EXPOSURE_CEILING - daylight).max(0.0);
    let touching: Vec<&LmLight> = lights
        .iter()
        .filter(|l| sphere_touches_box(l.pos, l.radius, region.min, region.max))
        .collect();
    // What light `l` lays at world point `p`. On the ground that is the
    // pool's own arithmetic and exact for a harvested fixture; on a mesh
    // the surface normal is unknown, so the distance falloff alone is the
    // honest upper bound.
    let at = |l: &LmLight, p: Vec3f| -> f32 {
        let cmax = l.color.x.max(l.color.y).max(l.color.z);
        if ground {
            let mount = lamp_mount_from_radius(l.radius);
            let rho = ((p.x - l.pos.x).powi(2) + (p.z - l.pos.z).powi(2)).sqrt();
            lamp_ground_light(mount, rho, l.radius, cmax, l.spot)
        } else {
            let d = ((p.x - l.pos.x).powi(2) + (p.y - l.pos.y).powi(2) + (p.z - l.pos.z).powi(2))
                .sqrt();
            if d >= l.radius {
                0.0
            } else {
                let att = 1.0 - d / l.radius;
                cmax * att * att
            }
        }
    };
    // The hot spot is under one of the bulbs; overlap between pools shows
    // up because every OTHER pool is evaluated at that same point.
    let mut lamp_peak = 0.0f32;
    let mut clip_texels = 0.0f32;
    for l in &touching {
        let p = Vec3f {
            x: l.pos.x.clamp(region.min.x, region.max.x),
            y: l.pos.y.clamp(region.min.y, region.max.y),
            z: l.pos.z.clamp(region.min.z, region.max.z),
        };
        let here: f32 = touching.iter().map(|o| at(o, p)).sum();
        // On a mesh the point-sample IS `lamp_peak_in_box`; take the pair's
        // max so the bound can never read under the closest approach.
        lamp_peak = lamp_peak
            .max(here)
            .max(if ground { 0.0 } else { lamp_peak_in_box(l, region.min, region.max) });
        if ground {
            let cmax = l.color.x.max(l.color.y).max(l.color.z);
            clip_texels += lamp_ground_texels_over(
                lamp_mount_from_radius(l.radius),
                l.radius,
                cmax,
                l.spot,
                texels_per_unit,
                headroom,
            );
        }
    }
    // The atlas cannot carry more than its own ceiling however many pools
    // overlap, so the report may not claim more either.
    lamp_peak = lamp_peak.min(LM_LAMP_CEIL);
    RegionExposure {
        lamps: touching.len(),
        lamp_peak,
        sum: daylight + lamp_peak,
        clip_texels,
    }
}

/// Annotate the bake, once per run, at INFO — the permanent record of what
/// the bake is about to do to a picture the player is already looking at.
///
/// A bake is the ONE thing that changes a settled frame seconds after a
/// world appears, so a blowout that "pops in" must be attributable from the
/// log alone: which run, what triggered it, how many regions and lamps, how
/// much of the display's 0..1 the sky had already spent, and — per region
/// that a lamp reaches — the sum that region's brightest texel will read.
/// Any region over [`LM_EXPOSURE_CEILING`] gets its own loud line naming
/// itself and its numbers, so the next regression does not need a
/// screenshot.
///
/// Cost is per REGION, not per texel: a handful of float ops against a
/// light list that is already in hand. The heavy per-region lines are
/// capped so a city of thousands of props stays readable.
fn report_bake_exposure(state: &BakeState, scene: &LmScene, trigger: BakeTrigger, budget: usize) {
    use crate::lightmap::{LM_LAMP_GROUND_PEAK, LM_LAMP_SAT_TEXELS};
    let daylight =
        crate::lightmap::daylight_on_ground(scene.sun_dir, scene.sun_color, scene.sun_sky);
    let scale = crate::lightmap::lamp_daylight_scale(daylight);
    // The ground region's real density, so `clip_texels` is in the same
    // units the collar budget is written in.
    let tpu = state
        .regions
        .iter()
        .find(|r| matches!(r.kind, RegionKind::Ground))
        .map(|r| r.rect.w as f32 / (r.max.x - r.min.x).max(0.0001))
        .unwrap_or(crate::lightmap::LM_LAMP_SAT_DENSITY);
    let exposure = |r: &Region| region_exposure(r, &state.lights, daylight, tpu);
    log!(
        "lm bake: {} — {} regions ({} lamp-lit), {} lamp(s), {}px atlas, {} region(s)/frame, \
         ground {:.2} texels/unit; sun elev {:.0} deg, daylight {:.3} of {:.1} on flat ground, \
         headroom {:.3}, lamp scale {:.2} (pool peak {:.3})",
        trigger.label(),
        state.regions.len(),
        state.regions.iter().filter(|r| exposure(r).lamps > 0).count(),
        state.lights.len(),
        state.size,
        if budget == 0 { state.regions.len() } else { budget },
        tpu,
        scene.sun_dir.y.clamp(-1.0, 1.0).asin().to_degrees(),
        daylight,
        LM_EXPOSURE_CEILING,
        (LM_EXPOSURE_CEILING - daylight).max(0.0),
        scale,
        LM_LAMP_GROUND_PEAK * scale,
    );
    if std::env::var_os("MAKEPAD_GPU_LM_REGIONS").is_some() {
        for (ri, r) in state.regions.iter().enumerate() {
            let kind = if matches!(r.kind, RegionKind::Ground) { "ground" } else { "mesh" };
            let sx = (r.max.x - r.min.x).max(1e-4);
            let sz = (r.max.z - r.min.z).max(1e-4);
            log!(
                "lmreg {ri} {kind} rect {} {} {} {} world ({:.2},{:.2},{:.2})..({:.2},{:.2},{:.2}) dens {:.2}x{:.2}",
                r.rect.x, r.rect.y, r.rect.w, r.rect.h,
                r.min.x, r.min.y, r.min.z, r.max.x, r.max.y, r.max.z,
                r.rect.w as f32 / sx, r.rect.h as f32 / sz,
            );
        }
    }
    /// Per-region detail lines one bake may print before it summarizes: a
    /// city of thousands of props must stay readable.
    const DETAIL_LINES: usize = 8;
    let mut printed = 0usize;
    let mut blown = 0usize;
    let (mut worst, mut worst_at) = (0.0f32, 0usize);
    for (ri, r) in state.regions.iter().enumerate() {
        let e = exposure(r);
        if e.sum > worst {
            worst = e.sum;
            worst_at = ri;
        }
        let kind = if matches!(r.kind, RegionKind::Ground) { "ground" } else { "mesh" };
        // LOUD, and never elided: a pool painting more than the documented
        // collar past the frame\'s clip point IS the blown plaza, and this
        // is it naming itself. Everything the eye would have had to guess
        // from a screenshot is on this line.
        if e.clip_texels > LM_LAMP_SAT_TEXELS {
            blown += 1;
            error!(
                "lm bake: region {ri} ({kind}) BLOWS OUT — {:.0} ground texels past the clip \
                 point ({:.0}x the {} texel collar a fixture is allowed), {} lamp(s), \
                 {}x{} texels over world ({:.1},{:.1})..({:.1},{:.1}); daylight {:.3} + lamp \
                 {:.3} = {:.3} > {:.1}. A texel of albedo {:.2} or brighter reaches white. \
                 The daylight rail (lightmap::lamp_daylight_scale) did not hold.",
                e.clip_texels,
                e.clip_texels / LM_LAMP_SAT_TEXELS,
                LM_LAMP_SAT_TEXELS as u32,
                e.lamps,
                r.rect.w, r.rect.h,
                r.min.x, r.min.z, r.max.x, r.max.z,
                daylight, e.lamp_peak, e.sum, LM_EXPOSURE_CEILING,
                (LM_EXPOSURE_CEILING / e.sum.max(1e-4)).clamp(0.0, 1.0),
            );
        } else if e.lamps > 0 && printed < DETAIL_LINES {
            printed += 1;
            log!(
                "lm bake: region {ri} ({kind}) {}x{} texels, {} lamp(s), daylight {:.3} + lamp \
                 {:.3} = {:.3} ({:.0}% of the clip point{})",
                r.rect.w,
                r.rect.h,
                e.lamps,
                daylight,
                e.lamp_peak,
                e.sum,
                100.0 * e.sum / LM_EXPOSURE_CEILING,
                if e.clip_texels > 0.0 {
                    format!(", {:.0} texels in the fixture\'s own collar", e.clip_texels)
                } else {
                    String::new()
                },
            );
        }
    }
    if blown > 0 {
        error!(
            "lm bake: {blown} region(s) blow out — the picture WILL flood white when this bake lands"
        );
    } else {
        log!(
            "lm bake: clean — no region paints past the collar; brightest is region {} at {:.3} \
             of {:.1} ({} detail line(s) shown of {} lamp-lit)",
            worst_at,
            worst,
            LM_EXPOSURE_CEILING,
            printed,
            state.regions.iter().filter(|r| exposure(r).lamps > 0).count(),
        );
    }
}

fn min3(a: Vec3f, b: Vec3f) -> Vec3f {
    v3(a.x.min(b.x), a.y.min(b.y), a.z.min(b.z))
}

fn max3(a: Vec3f, b: Vec3f) -> Vec3f {
    v3(a.x.max(b.x), a.y.max(b.y), a.z.max(b.z))
}

fn sphere_touches_box(c: Vec3f, r: f32, min: Vec3f, max: Vec3f) -> bool {
    let dx = (min.x - c.x).max(0.0).max(c.x - max.x);
    let dy = (min.y - c.y).max(0.0).max(c.y - max.y);
    let dz = (min.z - c.z).max(0.0).max(c.z - max.z);
    dx * dx + dy * dy + dz * dz < r * r
}

/// Fit an ortho sun camera over a receiver's bounds: xy extents from the
/// REGION (plus a texel pad), z reaching back to the whole SCENE toward the
/// sun so every possible caster is inside the volume. `depth_res` is the
/// scratch edge in texels.
fn fit_sun_cam(
    sun_dir: Vec3f,
    r_min: Vec3f,
    r_max: Vec3f,
    s_min: Vec3f,
    s_max: Vec3f,
    depth_res: f32,
) -> SunCam {
    // fwd = the direction sunlight TRAVELS (away from the sun).
    let fwd = (sun_dir * -1.0).normalize();
    let up_hint = if fwd.y.abs() > 0.99 {
        v3(1.0, 0.0, 0.0)
    } else {
        v3(0.0, 1.0, 0.0)
    };
    let right = Vec3f::cross(up_hint, fwd).normalize();
    let up = Vec3f::cross(fwd, right);
    let c = (r_min + r_max) * 0.5;
    let corner = |min: Vec3f, max: Vec3f, i: usize| {
        v3(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        )
    };
    let (mut ex, mut ey) = (0.0f32, 0.0f32);
    let (mut rz_max, mut sz_min) = (f32::MIN, f32::MAX);
    for i in 0..8 {
        let p = corner(r_min, r_max, i) - c;
        ex = ex.max(right.dot(p).abs());
        ey = ey.max(up.dot(p).abs());
        rz_max = rz_max.max(fwd.dot(p));
        let q = corner(s_min, s_max, i) - c;
        sz_min = sz_min.min(fwd.dot(q));
    }
    // Pad: two depth texels + a hand's width, so rim receivers never sample
    // the clamp border.
    let texel = 2.0 * ex.max(ey).max(0.5) / depth_res;
    let pad = texel * 2.0 + 0.05;
    let (ex, ey) = (ex + pad, ey + pad);
    let z0 = sz_min - 0.5;
    let z1 = rz_max + 0.5;
    let zr = (z1 - z0).max(0.01);
    // Tolerance = raster error only. The CPU rays this replaces forgave
    // nothing beyond their 2cm normal offset, and kit models stack detail
    // sheets 2-5cm apart — a fat constant here read every under-sheet as
    // lit where the CPU shadowed it (the crypt's paver floors).
    let bias_world = texel * 1.5 + 0.005;
    SunCam {
        rx: Vec4f {
            x: right.x / ex,
            y: right.y / ex,
            z: right.z / ex,
            w: -right.dot(c) / ex,
        },
        ry: Vec4f {
            x: up.x / ey,
            y: up.y / ey,
            z: up.z / ey,
            w: -up.dot(c) / ey,
        },
        rz: Vec4f {
            x: fwd.x / zr,
            y: fwd.y / zr,
            z: fwd.z / zr,
            w: (-fwd.dot(c) - z0) / zr,
        },
        zr,
        bias01: bias_world / zr,
    }
}

/// A lamp face's view rows + clip tile mapping, matching the gather
/// shader's `face_v` table exactly.
fn lamp_face(lamp: Vec3f, face: usize) -> (Vec4f, Vec4f, Vec4f, Vec4f) {
    let (r, u, f) = match face {
        0 => (v3(0.0, 0.0, -1.0), v3(0.0, 1.0, 0.0), v3(1.0, 0.0, 0.0)),
        1 => (v3(0.0, 0.0, 1.0), v3(0.0, 1.0, 0.0), v3(-1.0, 0.0, 0.0)),
        2 => (v3(1.0, 0.0, 0.0), v3(0.0, 0.0, -1.0), v3(0.0, 1.0, 0.0)),
        3 => (v3(1.0, 0.0, 0.0), v3(0.0, 0.0, 1.0), v3(0.0, -1.0, 0.0)),
        4 => (v3(1.0, 0.0, 0.0), v3(0.0, 1.0, 0.0), v3(0.0, 0.0, 1.0)),
        _ => (v3(-1.0, 0.0, 0.0), v3(0.0, 1.0, 0.0), v3(0.0, 0.0, -1.0)),
    };
    let row = |a: Vec3f| Vec4f {
        x: a.x,
        y: a.y,
        z: a.z,
        w: -a.dot(lamp),
    };
    let (col, rw) = (face % 3, face / 3);
    let tile = Vec4f {
        x: 1.0 / 3.0,
        y: 0.5,
        z: (2.0 * col as f32 + 1.0) / 3.0 - 1.0,
        w: if rw == 0 { 0.5 } else { -0.5 },
    };
    (row(r), row(u), row(f), tile)
}

fn render_tex(cx: &mut Cx, w: usize, h: usize) -> Texture {
    Texture::new_with_format(
        cx,
        TextureFormat::RenderBGRAu8 {
            size: TextureSize::Fixed {
                width: w,
                height: h,
            },
            initial: true,
        },
    )
}

pub(crate) fn cascade_layout() -> PassLayout {
    PassLayout::offscreen(&[TextureFormat::RenderRf32 { size: TextureSize::Auto, initial: true }],
        Some(&TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true }))
}

fn depth_tex_sampled(cx: &mut Cx, w: usize, h: usize) -> Texture {
    Texture::new_with_format(
        cx,
        TextureFormat::DepthD32Sampled {
            size: TextureSize::Fixed {
                width: w,
                height: h,
            },
            initial: true,
        },
    )
}

fn render_tex_rf32(cx: &mut Cx, w: usize, h: usize) -> Texture {
    Texture::new_with_format(
        cx,
        TextureFormat::RenderRf32 {
            size: TextureSize::Fixed {
                width: w,
                height: h,
            },
            initial: true,
        },
    )
}

fn depth_tex(cx: &mut Cx, w: usize, h: usize) -> Texture {
    Texture::new_with_format(
        cx,
        TextureFormat::DepthD32 {
            size: TextureSize::Fixed {
                width: w,
                height: h,
            },
            initial: true,
        },
    )
}

/// Sun-depth scratch edge, texels.
const SUN_DEPTH_RES: usize = 2048;
/// Lamp cube-face tile edge, texels (3x2 tiles in one scratch).
const LAMP_FACE_RES: usize = 512;
/// Chamfer relaxation steps: covers the 4-texel encode band with a step of
/// slack.
const CHAMFER_STEPS: usize = 5;
/// Depth-shader tile transform for a full-target pass (scale 1, offset 0) —
/// the cascade pass retargets the same shaders at one tile of the strip.
const FULL_TILE: Vec4f = Vec4f {
    x: 1.0,
    y: 1.0,
    z: 0.0,
    w: 0.0,
};

impl GpuLightmapBaker {
    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        for stage in self.pool.iter().chain(&self.csm_pool) {
            stage.pass.set_own_time(cx, time);
        }
    }

    pub fn mode(&self) -> GpuLightmapMode {
        self.mode
    }

    /// Effective Realtime CSM budget for this device. Explicit launch-time
    /// `MAKEPAD_CSM_RES` / `MAKEPAD_CSM_FAR` values have final precedence.
    pub fn csm_config(&self) -> CsmConfig {
        self.csm_policy.effective()
    }

    /// Request a device-tier Realtime CSM budget.
    ///
    /// Values are clamped to safe target sizes/ranges. If the effective tile
    /// resolution changes while a scene is realized, both old targets are
    /// released immediately and recreated together at the next draw. The
    /// last fitted frame is also invalidated, so material bindings can never
    /// combine a new inverse resolution with an old target.
    ///
    /// Returns the effective configuration after environment overrides.
    /// Stretch the far cascade to `metres` (0 = the default reach of
    /// `far_range * FAR_REACH`). The detail cascades are unchanged.
    pub fn set_csm_far_reach(&mut self, metres: f32) {
        let metres = if metres.is_finite() { metres.clamp(0.0, 16384.0) } else { 0.0 };
        if metres != self.csm_far_reach { self.csm_far_reach = metres; self.csm_last = None; self.csm_drawn = None; }
    }

    /// The cascade filter's rotation seed ([`CsmFrame::seed`]).
    pub fn set_csm_seed(&mut self, seed: f32) {
        self.csm_seed = seed;
    }

    /// Fit the near cascade to these world bounds when they are tighter than its slice or ring
    /// ([`crate::shadow_csm::fit_near`]); `None`: the ladder alone.
    pub fn set_csm_near_bounds(&mut self, bounds: Option<(Vec3f, Vec3f)>) {
        if bounds != self.csm_near {
            self.csm_near = bounds;
            if dynamic_shadow_tiers(self.mode).csm {
                self.csm_last = None;
                self.csm_drawn = None;
            }
        }
    }

    pub fn set_csm_config(&mut self, tile_resolution: usize, far_range: f32) -> CsmConfig {
        let old = self.csm_policy.effective();
        let new = self.csm_policy.set_device(tile_resolution, far_range);
        if old == new {
            return new;
        }

        self.csm_last = None;
        self.settled_fit = None;
        let settled_res = self.csm_policy.tile_resolution(GpuLightmapMode::OnChange);
        self.settled_cell = crate::shadow_csm::settled_cell(new.far_range, settled_res as f32);
        if self.csm_res != self.csm_policy.tile_resolution(self.mode) {
            // The strip and depth attachment are one shape-coupled pair.
            // Drop both even if one was unexpectedly absent so the next
            // sync can never assemble a mixed-resolution framebuffer.
            self.csm_spent.extend(self.csm_tex.take());
            self.csm_spent.extend(self.csm_depth.take());
        }
        log!(
            "gpu csm: tile {}px, far {:.0} (requested {}px/{:.0})",
            new.tile_resolution,
            new.far_range,
            tile_resolution,
            far_range
        );
        new
    }

    /// Drop the old realm's queued snapshot, realized atlas, and fitted
    /// cascades. Shader objects and render-pass scratch stay resident: they
    /// are device resources, while `pending`/`state`/`csm_last` contain
    /// geometry and bounds belonging to one particular realm.
    pub(crate) fn enter_realm(&mut self) {
        self.fallback_shaders.clear();
        self.fallback_pass = None;
        self.fallback_checked_at = None;
        self.caster_ready_revision = 0;
        self.caster_ready_kick = false;
        self.caster_bindings = Default::default();
        self.pending = None;
        self.pending_delivery = None;
        self.state = None;
        self.dirty = false;
        // Regions of a realm that no longer exists must never be baked into
        // the next one's atlas.
        self.bake_queue.clear();
        self.bake_total = 0;
        self.bake_frames = 0;
        self.bake_passes = 0;
        self.bake_us = 0;
        self.csm_last = None;
        self.csm_drawn = None;
        self.csm_sun_up = true;
        self.csm_logged = None;
        self.rt_frames = 0;
        self.rt_us = 0;
    }

    /// Re-bake every region of the CURRENT layout into the CURRENT targets --
    /// no re-plan, no fresh textures: the idempotence probe, and a replaced
    /// GPU device (`Renderer::gpu_reset`), whose targets came back empty.
    pub fn debug_redirty(&mut self) {
        self.dirty = true;
        self.csm_drawn = None;
    }

    /// The same casters handed again keep the cascades: their revision says when they change.
    pub(crate) fn set_cascade_casters(&mut self, casters: Option<std::rc::Rc<std::cell::RefCell<dyn CascadeCasters>>>) {
        let same = match (&self.cascade_casters, &casters) {
            (Some(had), Some(new)) => std::rc::Rc::ptr_eq(had, new),
            (had, new) => had.is_none() && new.is_none(),
        };
        self.cascade_casters = casters;
        if !same {
            self.csm_drawn = None;
        }
    }

    /// A caster the cascades draw changed (the static caster lists, a
    /// streamed caster set): the next serving frame draws them again.
    pub(crate) fn csm_casters_changed(&mut self) {
        self.csm_drawn = None;
    }

    /// DEBUG: `(regions, lamps)` of the realized layout — the probe waits
    /// for the streamed-in world before it starts measuring.
    pub fn debug_scene_size(&self) -> (usize, usize) {
        match &self.state {
            Some(s) => (s.regions.len(), s.lights.len()),
            None => (0, 0),
        }
    }

    /// DEBUG: each region's atlas rect + whether a lamp reaches it.
    pub fn debug_region_rects(&self) -> Vec<(LmRect, bool)> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        state
            .regions
            .iter()
            .map(|r| {
                let lit = state
                    .lights
                    .iter()
                    .any(|l| sphere_touches_box(l.pos, l.radius, r.min, r.max));
                (r.rect, lit)
            })
            .collect()
    }

    /// Live mode switch. No re-bake either way: the atlas is static-only
    /// and byte-identical in both modes — the switch only changes which
    /// tier the dynamics cast through and where the materials read sun
    /// visibility (atlas A vs cascades), both applied the same frame.
    pub fn set_mode(&mut self, mode: GpuLightmapMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.csm_last = None;
        self.csm_drawn = None;
        log!("gpu lightmap: mode -> {:?}", mode);
    }

    pub(crate) fn realtime_sun_active(&self) -> bool {
        self.mode == GpuLightmapMode::Realtime && self.csm_sun_up
    }

    pub(crate) fn set_cascade_daylight(&mut self, sun_dir: Vec3f) {
        self.csm_sun_up = sun_dir.y > CSM_MIN_SUN_Y;
    }

    pub(crate) fn realtime_cascade_pass(&self) -> Option<DrawPassId> {
        if self.mode != GpuLightmapMode::Realtime || self.csm_depth.is_none() || self.csm_res != self.csm_policy.tile_resolution(self.mode) {
            return None;
        }
        self.csm_pool.first().map(|stage| stage.pass.draw_pass_id())
    }

    /// Match both attachments to the active tier, even in a world without an atlas.
    /// The real pass can be probed as soon as it has attachments, before it records any casters.
    pub(crate) fn sync_csm_targets(&mut self, cx: &mut Cx) {
        let tiers = dynamic_shadow_tiers(self.mode);
        if tiers.csm || tiers.static_csm {
            let res = self.csm_policy.tile_resolution(self.mode);
            if self.csm_tex.is_none() || self.csm_depth.is_none() || self.csm_res != res {
                self.csm_res = res;
                let edge = res * CSM_GRID;
                let color = render_tex_rf32(cx, edge, edge);
                let depth = depth_tex_sampled(cx, edge, edge);
                if self.csm_pool.is_empty() {
                    ensure_pool(&mut self.csm_pool, cx, 1, self.scene_time);
                    let pass = &self.csm_pool[0].pass;
                    pass.set_pass_name(cx, "csm");
                    pass.set_gpu_timing_enabled(cx, true);
                    pass.set_color_scratch(cx, true);
                }
                let pass = &self.csm_pool[0].pass;
                pass.set_color_texture(cx, &color, DrawPassClearColor::ClearWith(Vec4f::all(1.0)));
                pass.set_depth_texture(cx, &depth, DrawPassClearDepth::ClearWith(1.0));
                self.csm_spent.extend(self.csm_tex.replace(color));
                self.csm_spent.extend(self.csm_depth.replace(depth));
                self.csm_last = None;
                self.csm_drawn = None;
            }
        } else {
            // The recorded pass also owns clones of both attachments.
            for bp in self.csm_pool.drain(..) {
                bp.pass.withdraw(cx);
                bp.pass.clear_color_textures(cx);
                bp.pass.clear_depth_texture(cx);
            }
            self.csm_spent.extend(self.csm_tex.take());
            self.csm_spent.extend(self.csm_depth.take());
            self.csm_last = None;
            self.csm_drawn = None;
            self.csm_gpu_ms = 0.0;
            self.csm_draws = 0;
            self.csm_kept = false;
            self.csm_whole = false;
            self.csm_frame_stats = (0, 0, 0);
        }
        // Receivers rebind this frame's targets before they draw, and a
        // sampled target with no storage reads empty: nothing allocates it again.
        for texture in self.csm_spent.drain(..) {
            texture.release(cx);
        }
    }

    pub(crate) fn set_element_lookup(&mut self, lookup: Option<(Texture, [f32; 4])>, casters: u64) {
        self.element_lookup = lookup;
        self.element_lookup_casters = casters;
    }

    /// The host's key of the casters the element lookup names (`set_element_lookup`).
    pub(crate) fn element_lookup_casters(&self) -> u64 {
        self.element_lookup_casters
    }

    /// While on, receivers take the off binding (an aux draw records).
    pub(crate) fn set_csm_unbound(&mut self, on: bool) {
        self.csm_unbound = on;
    }

    /// A scene draw of `drawing` runs the cascade step.
    pub(crate) fn stamp_csm_drawing(&mut self, drawing: u64) {
        self.csm_drawing = Some(drawing);
    }

    /// Whether the cascades as they stand are the ones a scene draw of
    /// `drawing` fitted (or found off).
    pub(crate) fn csm_fitted_in(&self, drawing: u64) -> bool {
        self.csm_drawing == Some(drawing)
    }

    /// The pass the sun cascades render in, once made.
    pub(crate) fn cascade_pass(&self) -> Option<DrawPassId> {
        self.csm_pool.first().map(|stage| stage.pass.draw_pass_id())
    }

    /// The off-tier `csm_map` binding (1x1 sampled depth), created once.
    pub fn ensure_csm_fallback(&mut self, cx: &mut Cx) {
        if self.csm_fallback.is_none() {
            self.csm_fallback = Some(depth_tex_sampled(cx, 1, 1));
        }
    }

    pub(crate) fn set_caster_keys(&mut self, layout: u64, key: u64) {
        self.caster_bindings.layout = layout;
        self.caster_bindings.key = key;
        if key == 0 {
            self.fallback_shaders.clear();
            self.caster_ready_revision = 0;
            self.caster_ready_kick = false;
        }
    }

    /// Consume each ready answer once. The resulting kick shares the world-edit debounce.
    pub(crate) fn poll_caster_readiness(&mut self, cx: &mut Cx) {
        if self.fallback_shaders.is_empty() || self.fallback_checked_at == Some(cx.redraw_id) { return; }
        self.fallback_checked_at = Some(cx.redraw_id);
        let pass = self.fallback_pass;
        // If the VM was held on first use, acquire the drawer before requesting another
        // bake. A warm pipeline alone would keep re-kicking while the VM was unavailable.
        let Some(draws) = self.draws.as_mut() else { return };
        if draws.material_shadow.is_none() {
            draws.material_shadow = new_material_shadow(cx);
        }
        let has_drawer = draws.material_shadow.is_some();
        let mut ready = false;
        self.fallback_shaders.retain(|&shader| {
            if cx.draw_shader_failed(shader) { return false; }
            let can_draw = match pass {
                Some(pass) => cx.draw_shader_ready_in(shader, pass),
                None => cx.draw_shader_ready(shader, false),
            };
            let usable = has_drawer && can_draw;
            ready |= usable;
            !usable
        });
        if ready {
            self.caster_ready_revision = self.caster_ready_revision.wrapping_add(1);
            self.caster_ready_kick = true;
        }
    }

    /// Queue a new scene snapshot; realized (planned, textures created,
    /// everything dirtied) on the next draw.
    pub fn schedule(&mut self, job: GpuBakeJob) {
        self.pending = Some(job);
    }

    pub fn has_state(&self) -> bool {
        self.state.is_some() || self.pending.is_some()
    }

    /// True when a realized layout exists and nothing is queued: the atlas
    /// content is complete as of the previous frame (debug dumps read here).
    /// A half-drained bake queue is NOT idle — the atlas is correct so far
    /// but not finished, and a dump taken there would show flat props.
    pub fn is_idle(&self) -> bool {
        self.state.is_some()
            && self.pending.is_none()
            && !self.dirty
            && self.bake_queue.is_empty()
    }

    /// How far the static bake has got: `(regions done, regions in the
    /// kick)` while lighting is still filling in, `None` once it has
    /// settled. The app's own status line is the honest place to say
    /// "baking lighting…" — the engine only reports.
    pub fn bake_progress(&self) -> Option<(usize, usize)> {
        let left = self.bake_queue.len();
        if left == 0 {
            return None;
        }
        Some((self.bake_total.saturating_sub(left), self.bake_total))
    }

    /// Last frame's cascade work (static casters, movers, CPU encode us).
    pub fn csm_frame_stats(&self) -> (usize, usize, u64) {
        self.csm_frame_stats
    }

    /// Smoothed GPU time of the cascade pass in ms (0 until a backend that
    /// times command buffers reports one, or while the cascades are off).
    pub fn csm_gpu_ms(&self) -> f32 {
        self.csm_gpu_ms
    }

    /// Caster instances the last cascade pass drew, summed over cascades
    /// (after per-cascade culling; each caster counts once per cascade);
    /// 0 on a frame that kept the drawing before.
    pub fn csm_draws(&self) -> usize {
        self.csm_draws
    }

    /// This frame's cascade fit, sampled depth and inverse tile resolution.
    /// A daylight settled binding is active as soon as the targets exist.
    /// Before its first fit, every receiver projects outside the tiles.
    pub fn csm_binding(&self) -> Option<(CsmFrame, Texture, f32)> {
        let tiers = dynamic_shadow_tiers(self.mode);
        let on = !self.csm_unbound && self.csm_sun_up && (tiers.static_csm || (tiers.csm && self.csm_last.is_some()));
        if let Some(depth) = self.csm_depth.as_ref().filter(|_| on) {
            let mut frame = self.csm_last.unwrap_or_else(|| {
                let mut frame = CsmFrame::default();
                for c in &mut frame.cascades { c.rz.w = -1.0; }
                frame
            });
            frame.on = true;
            frame.settled = tiers.static_csm;
            frame.seed = self.csm_seed;
            return Some((frame, depth.clone(), 1.0 / self.csm_res.max(1) as f32));
        }
        Some((CsmFrame::default(), self.csm_fallback.clone()?, 0.001))
    }

    /// DEBUG: the stage textures worth dumping alongside the atlas. The mask
    /// scratches hold whichever region was processed LAST (see
    /// MAKEPAD_GPU_LM_ONLY_REGION to pin one).
    pub fn debug_stage_textures(&self) -> Vec<(Texture, &'static str)> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        vec![
            (state.tex.cov.clone(), "cov"),
            (state.tex.lamp_a.clone(), "lamp_a"),
            (state.tex.lamp_b.clone(), "lamp_b"),
            (state.tex.dt_a.clone(), "dt_a"),
            (state.tex.dt_b.clone(), "dt_b"),
            (state.tex.mask_a.clone(), "mask_a"),
            (state.tex.mask_b.clone(), "mask_b"),
            (state.tex.sun_depth.clone(), "sun_depth"),
            // The shadow-top plane pair (final content lands in top_a after
            // the two dilate rings) — the data the occ_g/occ rejection reads.
            (state.tex.top_a.clone(), "top_a"),
            (state.tex.top_b.clone(), "top_b"),
        ]
    }

    /// Realize a pending job: plan the atlas (identical layout math to the
    /// CPU bake), create the persistent + scratch targets, pack the
    /// occluder boxes, upload the heightfield, dirty everything.
    fn realize(&mut self, cx: &mut Cx, job: GpuBakeJob) -> Option<GpuLmDelivery> {
        self.pending_delivery = None;
        self.fallback_shaders.clear();
        // the atlas layout's region meshes cast into the cascades too
        self.csm_drawn = None;
        let (size, rects) = plan_atlas(&job.scene);
        let mesh_count = job.scene.meshes.len();
        let mut regions = Vec::new();
        let mut meshes = Vec::new();
        let mut scene_min = v3(f32::MAX, f32::MAX, f32::MAX);
        let mut scene_max = v3(f32::MIN, f32::MIN, f32::MIN);
        let mut materials = job.mesh_materials.into_iter();
        for (i, m) in job.scene.meshes.iter().enumerate() {
            let (lo, hi) = m.world_bounds();
            scene_min = min3(scene_min, lo);
            scene_max = max3(scene_max, hi);
            regions.push(Region {
                rect: rects[i],
                kind: RegionKind::Mesh(i),
                min: lo,
                max: hi,
                tpu: crate::lightmap::chart_density(m, rects[i].w, rects[i].h),
            });
            meshes.push(GpuBakeMesh {
                material: materials.next().flatten(),
                geometry: job.mesh_geometry[i],
                transform: m.transform,
                min: lo,
                max: hi, cutout: None, msdf: None, band: Default::default() });
        }
        // Caster-only statics come AFTER the regioned meshes, so the
        // `RegionKind::Mesh(i)` indices above stay valid; every depth loop
        // walks `state.meshes` whole and so shadows from them.
        for m in job.casters_only {
            scene_min = min3(scene_min, m.min);
            scene_max = max3(scene_max, m.max);
            meshes.push(m);
        }
        let material_meshes = meshes.iter().enumerate()
            .filter_map(|(i, m)| m.material.is_some().then_some(i)).collect();
        for (bmin, bmax) in &job.scene.boxes {
            scene_min = min3(scene_min, *bmin);
            scene_max = max3(scene_max, *bmax);
        }
        // The ground planar region (at most one — the renderer builds one
        // synthetic field for the whole scene).
        let mut ground = None;
        let mut planar_rects = Vec::new();
        for (i, p) in job.scene.planars.iter().enumerate() {
            let rect = rects[mesh_count + i];
            planar_rects.push(rect);
            let Some(f) = &p.field else {
                continue;
            };
            let (mut lo, mut hi) = (f32::MAX, f32::MIN);
            for h in f.heights.iter() {
                lo = lo.min(*h);
                hi = hi.max(*h);
            }
            if lo > hi {
                continue;
            }
            let gmin = v3(p.x0, lo, p.z0);
            let gmax = v3(p.x1, hi, p.z1);
            scene_min = min3(scene_min, gmin);
            scene_max = max3(scene_max, gmax);
            let heights_tex = Texture::new_with_format(
                cx,
                TextureFormat::VecRf32 {
                    width: f.n,
                    height: f.n,
                    data: Some(f.heights.as_ref().clone()),
                    updated: TextureUpdated::Full,
                },
            );
            // The encode window, exactly bake_top_plane's: base a hair under
            // the lowest ground texel, range with 8 units of blocker
            // headroom over the highest.
            let base = lo - 0.25;
            let range = ((hi + 8.0) - base).max(8.0);
            regions.push(Region {
                rect,
                kind: RegionKind::Ground,
                min: gmin,
                max: gmax,
                tpu: rect.w as f32 / (p.x1 - p.x0).max(0.001),
            });
            ground = Some(GroundInfo {
                world: Vec4f {
                    x: p.x0,
                    y: p.z0,
                    z: p.x1 - p.x0,
                    w: p.z1 - p.z0,
                },
                hf: Vec4f {
                    x: f.origin_x,
                    y: f.origin_z,
                    z: f.cell,
                    w: f.n as f32,
                },
                heights_tex,
                top_base: base,
                top_range: range,
            });
        }
        if regions.is_empty() {
            self.state = None;
            self.dirty = false;
            return None;
        }
        if scene_min.x > scene_max.x {
            scene_min = v3(-1.0, -1.0, -1.0);
            scene_max = v3(1.0, 1.0, 1.0);
        }
        // Occluder boxes as one static world-space triangle soup in the
        // packed mesh layout (position lanes only — the depth shader reads
        // nothing else).
        let box_geometry = if job.scene.boxes.is_empty() {
            None
        } else {
            let mut vertices = Vec::with_capacity(job.scene.boxes.len() * 8 * 7);
            let mut indices: Vec<u32> = Vec::with_capacity(job.scene.boxes.len() * 36);
            for (bmin, bmax) in &job.scene.boxes {
                let base = (vertices.len() / 7) as u32;
                for i in 0..8 {
                    vertices.extend_from_slice(&[
                        if i & 1 == 0 { bmin.x } else { bmax.x },
                        if i & 2 == 0 { bmin.y } else { bmax.y },
                        if i & 4 == 0 { bmin.z } else { bmax.z },
                        0.0,
                        0.0,
                        0.0,
                        0.0,
                    ]);
                }
                // 12 triangles over the corner lattice (winding irrelevant:
                // the depth passes are double-sided).
                const QUADS: [[u32; 4]; 6] = [
                    [0, 2, 6, 4], // -y? (lattice faces; orientation unimportant)
                    [1, 3, 7, 5],
                    [0, 1, 5, 4],
                    [2, 3, 7, 6],
                    [0, 1, 3, 2],
                    [4, 5, 7, 6],
                ];
                for q in QUADS {
                    indices.extend_from_slice(&[base + q[0], base + q[1], base + q[2]]);
                    indices.extend_from_slice(&[base + q[0], base + q[2], base + q[3]]);
                }
            }
            let g = Geometry::new(cx);
            g.update(cx, indices, vertices);
            Some(g)
        };
        // Scratch + persistent targets. The mask scratch fits the largest
        // region at 4x.
        let (mut mw, mut mh) = (4, 4);
        for r in &regions {
            mw = mw.max(r.rect.w * 4);
            mh = mh.max(r.rect.h * 4);
        }
        let tex = BakeTextures {
            atlas: render_tex(cx, size, size),
            top_a: render_tex(cx, size, size),
            top_b: render_tex(cx, size, size),
            cov: render_tex(cx, size, size),
            lamp_a: render_tex(cx, size, size),
            lamp_b: render_tex(cx, size, size),
            dt_a: render_tex(cx, size, size),
            dt_b: render_tex(cx, size, size),
            mask_a: render_tex(cx, mw, mh),
            mask_b: render_tex(cx, mw, mh),
            sun_depth: render_tex_rf32(cx, SUN_DEPTH_RES, SUN_DEPTH_RES),
            sun_depth_z: depth_tex(cx, SUN_DEPTH_RES, SUN_DEPTH_RES),
            sun_far: render_tex_rf32(cx, SUN_DEPTH_RES, SUN_DEPTH_RES),
            lamp_depth: render_tex_rf32(cx, LAMP_FACE_RES * 3, LAMP_FACE_RES * 2),
            lamp_depth_z: depth_tex(cx, LAMP_FACE_RES * 3, LAMP_FACE_RES * 2),
            mask_w: mw,
            mask_h: mh,
        };
        let mesh_rects = rects[..mesh_count].to_vec();
        let delivery = GpuLmDelivery {
            world_revision: job.world_revision,
            atlas: tex.atlas.clone(),
            top: (
                tex.top_a.clone(),
                ground.as_ref().map_or(0.0, |g| g.top_base),
                ground.as_ref().map_or(8.0, |g| g.top_range),
            ),
            size,
            mesh_rects: mesh_rects.clone(),
            planar_rects: planar_rects.clone(),
            mesh_map: job.mesh_map.clone(),
            terrain_world: job.terrain_world,
        };
        let state = BakeState {
            size,
            regions,
            meshes,
            region_mesh_count: mesh_count,
            material_meshes,
            box_geometry,
            lights: job.scene.lights.clone(),
            sun_dir: job.scene.sun_dir,
            ground,
            scene_min,
            scene_max,
            tex,
        };
        report_bake_exposure(&state, &job.scene, job.trigger, self.bake_budget);
        self.state = Some(state);
        self.dirty = true;
        Some(delivery)
    }

    pub(crate) fn has_draws(&self) -> bool {
        self.draws.is_some()
    }

    pub(crate) fn ensure_draws(&mut self, cx: &mut Cx) -> bool {
        if self.draws.is_some() {
            return true;
        }
        let draws = cx.try_with_vm(|vm| {
            Box::new(LmDraws {
                zero: DrawLmZero::script_new_with_default(vm),
                sun_depth: DrawLmSunDepth::script_new_with_default(vm),
                sun_depth_cutout: DrawLmSunDepthCutout::script_new_with_default(vm),
                sun_depth_impostor: DrawLmSunDepthImpostor::script_new_with_default(vm),
                sun_depth_inside: DrawLmSunDepthInside::script_new_with_default(vm),
                sun_depth_skinned: DrawLmSunDepthSkinned::script_new_with_default(vm),
                material_shadow: None,
                lamp_depth: DrawLmLampDepth::script_new_with_default(vm),
                gather_mesh: DrawLmSunGatherMesh::script_new_with_default(vm),
                gather_ground: DrawLmSunGatherGround::script_new_with_default(vm),
                despeckle: DrawLmDespeckle::script_new_with_default(vm),
                downsample: DrawLmDownsample::script_new_with_default(vm),
                chamfer: DrawLmChamfer::script_new_with_default(vm),
                lamp_mesh: DrawLmLampGatherMesh::script_new_with_default(vm),
                lamp_ground: DrawLmLampGatherGround::script_new_with_default(vm),
                lamp_dilate: DrawLmLampDilate::script_new_with_default(vm),
                encode: DrawLmEncode::script_new_with_default(vm),
                top: DrawLmTop::script_new_with_default(vm),
                top_dilate: DrawLmTopDilate::script_new_with_default(vm),
            })
        });
        match draws {
            Some(d) => {
                self.draws = Some(d);
                // A settled pass recorded while the VM was busy only cleared depth.
                self.csm_drawn = None;
                true
            }
            None => false, // VM held (script-driven draw); retry next frame
        }
    }

    /// Per-frame entry, called by the renderer inside its 3D pass. Realizes
    /// pending jobs and encodes this frame's passes: the whole atlas once
    /// per dirty kick (camera-blind, statics only), plus the sun cascades.
    /// Settled rings draw only statics. Realtime includes movers.
    /// The chain renders before the scene pass that samples it, so nothing
    /// is ever sampled half-written. Returns a new atlas and its matching
    /// remaps only after every region has completed. `sun_disc`: a still
    /// recording's point of the key's disc and the cosine of its radius; the
    /// cascades are fitted toward it ([`crate::shadow_csm::cascade_light_dir`]).
    #[allow(clippy::too_many_arguments)]
    pub fn run_frame(
        &mut self,
        cx: &mut CxDraw,
        sun_dir: Vec3f,
        sun_disc: Option<([f32; 2], f32)>,
        static_casters: &[CasterSlice],
        movers: &[GpuLmMover],
        csm_view: Option<&CsmView>,
        eye: Vec3f,
        scene_bounds: Option<(Vec3f, Vec3f)>,
    ) -> Option<GpuLmDelivery> {
        self.csm_last = None;
        self.csm_draws = 0;
        self.csm_kept = false;
        self.csm_whole = false;
        self.csm_frame_stats = (0, 0, 0);
        let tiers = dynamic_shadow_tiers(self.mode);
        self.set_cascade_daylight(sun_dir);
        self.sync_csm_targets(cx.cx);
        for bp in &self.csm_pool {
            for ms in bp.pass.gpu_times_ms(cx.cx) {
                self.csm_gpu_ms = ema_ms(self.csm_gpu_ms, ms);
            }
        }
        let draws_ready = self.ensure_draws(cx.cx);
        if !draws_ready && !(tiers.static_csm && self.csm_sun_up) {
            return None;
        }
        // Sun updates may arrive faster than a large atlas finishes. Coalesce
        // them, but finish the current job before starting the next; genuine
        // geometry edits must still supersede an obsolete layout immediately.
        let in_flight = self.dirty || !self.bake_queue.is_empty();
        let can_start = self.pending.as_ref().is_some_and(|job| {
            !in_flight || job.trigger != BakeTrigger::SunChange
        });
        if draws_ready && can_start {
            let job = self.pending.take().unwrap();
            self.pending_delivery = self.realize(cx.cx, job);
        }
        let mut batch: Vec<usize> = match self.state.as_ref() {
            Some(state) if draws_ready => {
                let only_region = std::env::var("MAKEPAD_GPU_LM_ONLY_REGION")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok());
                let kick = self.dirty;
                let batch = schedule_regions(
                    &mut self.dirty,
                    &mut self.bake_queue,
                    state.regions.len(),
                    only_region,
                    self.bake_budget,
                );
                if kick {
                    self.bake_total = batch.len() + self.bake_queue.len();
                    self.bake_frames = 0;
                    self.bake_passes = 0;
                    self.bake_us = 0;
                    if !self.bake_queue.is_empty() {
                        log!(
                            "gpu lightmap: baking {} regions, {} per frame — retaining completed lighting until publication",
                            self.bake_total,
                            self.bake_budget
                        );
                    }
                }
                batch
            }
            _ => Vec::new(),
        };
        let movers = if tiers.csm { movers } else { &[] };
        let live_count = movers.len();
        let csm = (self.csm_sun_up && self.csm_tex.is_some()).then(|| {
            let (csm_view, eye) = crate::shadow_csm::cascade_camera(
                csm_view, eye, tiers.static_csm.then_some(self.settled_cell),
            );
            let last = self.settled_fit.filter(|_| tiers.static_csm && self.csm_drawn.is_some());
            let light_dir = match last {
                Some(f) if f.sun == sun_dir && f.disc == sun_disc => f.light_dir,
                _ => crate::shadow_csm::cascade_light_dir(sun_dir, sun_disc),
            };
            if tiers.static_csm {
                self.settled_fit = Some(SettledFit { eye, sun: sun_dir, disc: sun_disc, light_dir, scene_bounds });
                if last.is_some_and(|f| f.eye == eye && f.light_dir == light_dir && f.scene_bounds == scene_bounds) {
                    return self.csm_tiles;
                }
            }
            let range = self.csm_policy.effective().far_range;
            let pad = v3(range, range, range);
            let (mut scene_min, mut scene_max) = scene_bounds
                .or_else(|| self.state.as_ref().map(|s| (s.scene_min, s.scene_max)))
                .unwrap_or((eye - pad, eye + pad));
            for batch in &self.traced_casters {
                for group in &batch.borrow().groups {
                    scene_min = min3(scene_min, group.min);
                    scene_max = max3(scene_max, group.max);
                }
            }
            if tiers.static_csm && scene_bounds.is_none() {
                // Include uncharted and streamed casters in the sun's depth window.
                // The detail range and far ring reach come from the device and host.
                for slice in static_casters {
                    let loose = if slice.blocks.is_empty() { slice.casters } else { &[] };
                    for (lo, hi) in slice.blocks.iter().map(|b| (b.min, b.max))
                        .chain(loose.iter().map(|m| (m.min, m.max)))
                    {
                        scene_min = min3(scene_min, lo);
                        scene_max = max3(scene_max, hi);
                    }
                }
            }
            let mut frame = crate::shadow_csm::fit_cascades_reach(
                csm_view,
                eye,
                light_dir,
                scene_min,
                scene_max,
                range,
                self.csm_far_reach,
                self.csm_res as f32,
            );
            if let Some((lo, hi)) = self.csm_near.filter(|_| tiers.csm) {
                crate::shadow_csm::fit_near(&mut frame, csm_view, lo, hi, light_dir, scene_min, scene_max, range, self.csm_res as f32);
            }
            frame
        });
        if batch.is_empty() && csm.is_none() {
            return take_completed_delivery(&mut self.pending_delivery, self.dirty, self.bake_queue.len());
        }
        // The ground region must be processed LAST within a batch (its sun
        // depth must survive until the top-plane passes).
        if let Some(state) = self.state.as_ref() {
            batch.sort_by_key(|ri| matches!(state.regions[*ri].kind, RegionKind::Ground));
        }
        let t0 = Cx::monotonic_now();
        let mut passes = 0;
        if !batch.is_empty() {
            passes += self.encode_batch(cx, sun_dir, &batch);
        }
        if let Some(frame) = &csm {
            // The tiles are drawn whole from a clear, or kept whole: a frame
            // whose cascades, casters and element lookup are those of the
            // last drawing keeps it (live movers always draw). Tiles are
            // never kept piecemeal: keeping far tiles while the near ones
            // redrew showed stale, misplaced shadow blocks on Metal while the
            // camera moved.
            let drawn = CsmDrawn {
                frame: frame.cascades,
                res: self.csm_res,
                lookup: self.element_lookup.as_ref().map(|(t, c)| (t.texture_id(), c.map(f32::to_bits), self.element_lookup_casters)),
                casters: self.cascade_casters.as_ref().map_or(0, |c| c.borrow().revision()),
            };
            let reusable = live_count == 0 && self.collect_traced_keep_key(cx.cx);
            let kept = reusable && self.csm_drawn.as_ref().is_some_and(|(d, _)| *d == drawn)
                && self.traced_drawn == self.traced_scratch;
            self.csm_kept = kept;
            self.csm_whole = kept;
            if kept {
                // Not painted whole yet (the GPU is behind, or a draw was left
                // out while its pipeline compiled): the recording stays
                // attached, so the platform paints it again when it can.
                if let (Some((_, repaint)), Some(bp)) = (&self.csm_drawn, self.csm_pool.first()) {
                    // Once is enough: the kept pass paints again every frame, the same cascades each time.
                    if !bp.pass.painted_whole_once_since(cx.cx, *repaint) {
                        cx.make_child_pass(&bp.pass);
                    }
                }
            } else {
                let (encoded, static_material_pending) = self.encode_cascades(cx, static_casters, movers, frame, live_count);
                passes += encoded;
                // Retry a temporary stock caster even when the camera and all copies stand still.
                self.csm_drawn = (reusable && !static_material_pending).then(|| (drawn, cx.cx.repaint_id()));
                if self.csm_drawn.is_some() { std::mem::swap(&mut self.traced_drawn, &mut self.traced_scratch); }
            }
        }
        let us = ((Cx::monotonic_now() - t0) * 1_000_000.0) as u64;
        if let Some(frame) = &csm {
            let c = &frame.cascades[0];
            trace!(
                "csm",
                "run rt={} passes={} tex={:?} rx0w={:.4} ry0w={:.4} rz0w={:.4} bias0={:.6} sun=({:.3},{:.3},{:.3}) statics={} movers={} state={}",
                self.rt_frames,
                passes,
                self.csm_tex.as_ref().map(|t| t.texture_id()),
                c.rx.w, c.ry.w, c.rz.w, c.bias01,
                sun_dir.x, sun_dir.y, sun_dir.z,
                static_casters.iter().map(|s| s.casters.len()).sum::<usize>(), live_count,
                self.state.is_some()
            );
        }
        self.csm_frame_stats = if csm.is_some() {
            (static_casters.iter().map(|s| s.casters.len()).sum::<usize>(), live_count, us)
        } else {
            (0, 0, 0)
        };
        // Receivers compare against each tile's own fit (a kept tile keeps
        // the cascade it was rendered with).
        self.csm_last = csm.map(|_| self.csm_tiles);
        if !batch.is_empty() {
            self.bake_frames += 1;
            self.bake_passes += passes;
            self.bake_us += us;
            // One line per BAKE, not per frame: an amortized city is a
            // hundred frames, and a hundred identical log lines is noise
            // that hides the number that matters.
            if self.bake_queue.is_empty() {
                let state = self.state.as_ref().unwrap();
                log!(
                    "gpu lightmap: {}px atlas, {} regions, {} lamps — {} passes encoded over {} frame(s) in {}us (CPU-side submission; GPU renders in-frame)",
                    state.size,
                    state.regions.len(),
                    state.lights.len(),
                    self.bake_passes,
                    self.bake_frames,
                    self.bake_us
                );
            } else if std::env::var_os("MAKEPAD_GPU_LM_PERF").is_some() {
                log!(
                    "gpu lightmap: {} of {} regions baked ({} passes in {}us this frame)",
                    self.bake_total - self.bake_queue.len(),
                    self.bake_total,
                    passes,
                    us
                );
            }
        } else if std::env::var_os("MAKEPAD_GPU_LM_PERF").is_some() {
            self.rt_frames += 1;
            self.rt_us += us;
            if self.rt_frames % 120 == 0 {
                log!(
                    "gpu csm: avg {:.0}us cascade encode/frame ({} movers)",
                    self.rt_us as f64 / 120.0,
                    live_count
                );
                self.rt_us = 0;
            }
        }
        take_completed_delivery(&mut self.pending_delivery, self.dirty, self.bake_queue.len())
    }

    /// Encode one batch of dirty atlas regions (statics only, both modes) as
    /// one chain of render passes. Returns the number of passes encoded.
    /// Never called with an empty batch; the cascade pass is its own chain
    /// ([`Self::encode_cascades`]) because it must also serve frames — and
    /// whole worlds — where no atlas exists to batch.
    fn encode_batch(&mut self, cx: &mut CxDraw, _sun_dir: Vec3f, batch: &[usize]) -> usize {
        let state = self.state.take().unwrap();
        let sun_dir = state.sun_dir;
        let mut draws = self.draws.take().unwrap();
        let mut create_material_shadow = draws.material_shadow.is_none();
        let sun_up = sun_dir.y > 0.02;
        let inv_size = 1.0 / state.size as f32;

        // Lamps that touch any batch region.
        let lamps: Vec<usize> = state
            .lights
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                batch.iter().any(|ri| {
                    let r = &state.regions[*ri];
                    sphere_touches_box(l.pos, l.radius, r.min, r.max)
                })
            })
            .map(|(i, _)| i)
            .collect();
        let ground_in_batch = batch
            .iter()
            .any(|ri| matches!(state.regions[*ri].kind, RegionKind::Ground));

        // Atlas pass count: lamp coverage + 4/region + 2/lamp + 3 lamp
        // dilate + (1 + CHAMFER_STEPS) DT + encode + 4 top passes (far
        // depth, convert, two dilate rings).
        let n_passes = 1
            + batch.len() * 4
            + lamps.len() * 2
            + 3
            + 1
            + CHAMFER_STEPS
            + 1
            + if ground_in_batch && state.ground.is_some() {
                4
            } else {
                0
            };
        let lamp_dilate_passes = 3;
        let dt_passes = 1 + CHAMFER_STEPS;
        ensure_pool(&mut self.pool, cx.cx, n_passes, self.scene_time);
        // Execution order = DESCENDING pass id (see BakePass::probe).
        let order = pass_order(&self.pool, n_passes);
        self.atlas_batch = self.atlas_batch.wrapping_add(1);
        let mut seq = PassSeq {
            pool: &mut self.pool,
            sun_targets: Some(([state.tex.sun_depth.texture_id(), state.tex.sun_far.texture_id()], state.tex.sun_depth_z.texture_id(), self.atlas_batch)),
            order,
            cursor: 0,
        };

        let clear0 = DrawPassClearColor::ClearWith(Vec4f::default());
        let load = |c: Vec4f| DrawPassClearColor::InitWith(c);

        // ---- 1. Lamp accumulator zero + coverage prepass. The accumulator
        // LOADS (a batch owns only its own regions, and an amortized kick
        // spreads the atlas over frames), so this batch's regions are hard-
        // zeroed over their full write footprint FIRST — rect plus pad ring.
        // Only then does the chart rasterize (0,0,0,1) over the texels that
        // hold light. Zeroing by coverage alone leaves every rim texel the
        // chart misses holding the PREVIOUS bake's light, and the dilate
        // spreads it one ring further out on every re-bake (measured: 13142
        // -> 31775 texels, all brighter, over five re-bakes of one settled
        // town).
        if !batch.is_empty() {
            let idx = seq.open(
                cx,
                state.size,
                state.size,
                &state.tex.lamp_a,
                load(Vec4f::default()),
                None
            );
            for rect in batch_zero_rects(&state.regions, batch, state.size) {
                zero_rect(cx, &mut draws.zero, rect, state.size, Vec4f::default());
            }
            for ri in batch {
                let r = &state.regions[*ri];
                match r.kind {
                    RegionKind::Mesh(mi) => {
                        let m = &state.meshes[mi];
                        let d = &mut draws.lamp_mesh;
                        d.transform = m.transform;
                        d.target_a = r.rect.uv_remap(state.size);
                        d.lamp_c = Vec4f {
                            x: 0.0,
                            y: -1.0,
                            z: 0.0,
                            w: 0.0, // coverage mode
                        };
                        d.draw_vars.set_texture(0, &state.tex.lamp_depth);
                        d.draw_vars.geometry_id = Some(m.geometry);
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                    RegionKind::Ground => {
                        let Some(g) = &state.ground else { continue };
                        let d = &mut draws.lamp_ground;
                        d.quad_a = r.rect.uv_remap(state.size);
                        d.ground_a = g.world;
                        d.hf_a = g.hf;
                        d.lamp_c = Vec4f {
                            x: 0.0,
                            y: -1.0,
                            z: 0.0,
                            w: 0.0,
                        };
                        d.draw_vars.set_texture(0, &state.tex.lamp_depth);
                        d.draw_vars.set_texture(1, &g.heights_tex);
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                }
            }
            seq.close(cx, idx);
        }

        // ---- 2. Per region: sun depth + 4x gather + despeckle + coverage
        // downsample. Ground is last in the batch, so its depth scratch
        // content survives for the top-plane passes.
        let mut ground_cam: Option<SunCam> = None;
        for ri in batch {
            let r = &state.regions[*ri];
            let cam = fit_sun_cam(
                sun_dir,
                r.min,
                r.max,
                state.scene_min,
                state.scene_max,
                SUN_DEPTH_RES as f32,
            );
            if matches!(r.kind, RegionKind::Ground) {
                ground_cam = Some(cam);
            }
            // 2a. depth
            {
                let idx = seq.open(
                    cx,
                    SUN_DEPTH_RES,
                    SUN_DEPTH_RES,
                    &state.tex.sun_depth,
                    DrawPassClearColor::ClearWith(Vec4f {
                        x: 1.0,
                        y: 1.0,
                        z: 1.0,
                        w: 1.0
                    }),
                    Some(&state.tex.sun_depth_z)
                );
                // Statics only: the atlas is the STATIC bake in both modes
                // (Realtime dynamics live in the cascades, section 8).
                draw_atlas_sun_depth(cx, &mut draws, &state, cam, Vec4f::default(),
                    &mut create_material_shadow, &mut self.fallback_shaders);
                seq.close(cx, idx);
            }
            // 2b. gather at 4x into the mask scratch
            let (aw, ah) = (r.rect.w * 4, r.rect.h * 4);
            let target_a = Vec4f {
                x: 0.0,
                y: 0.0,
                z: aw as f32 / state.tex.mask_w as f32,
                w: ah as f32 / state.tex.mask_h as f32,
            };
            {
                let idx = seq.open(
                    cx,
                    state.tex.mask_w,
                    state.tex.mask_h,
                    &state.tex.mask_a,
                    clear0.clone(),
                    None
                );
                match r.kind {
                    RegionKind::Mesh(mi) => {
                        let m = &state.meshes[mi];
                        let d = &mut draws.gather_mesh;
                        d.transform = m.transform;
                        d.sun_rx = cam.rx;
                        d.sun_ry = cam.ry;
                        d.sun_rz = cam.rz;
                        d.target_a = target_a;
                        d.sun_dir_p = Vec4f {
                            x: sun_dir.x,
                            y: sun_dir.y,
                            z: sun_dir.z,
                            w: RAY_OFFSET,
                        };
                        d.params_a = Vec4f {
                            x: cam.bias01,
                            y: if sun_up { 1.0 } else { 0.0 },
                            z: 0.0,
                            w: 0.0,
                        };
                        d.draw_vars.set_texture(0, &state.tex.sun_depth);
                        d.draw_vars.geometry_id = Some(m.geometry);
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                    RegionKind::Ground => {
                        let Some(g) = &state.ground else { continue };
                        let d = &mut draws.gather_ground;
                        d.quad_a = target_a;
                        d.sun_rx = cam.rx;
                        d.sun_ry = cam.ry;
                        d.sun_rz = cam.rz;
                        d.sun_dir_p = Vec4f {
                            x: sun_dir.x,
                            y: sun_dir.y,
                            z: sun_dir.z,
                            w: RAY_OFFSET,
                        };
                        d.params_a = Vec4f {
                            x: cam.bias01,
                            y: if sun_up { 1.0 } else { 0.0 },
                            z: 0.0,
                            w: 0.0,
                        };
                        d.ground_a = g.world;
                        d.hf_a = g.hf;
                        d.draw_vars.set_texture(0, &state.tex.sun_depth);
                        d.draw_vars.set_texture(1, &g.heights_tex);
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                }
                seq.close(cx, idx);
            }
            // 2c. despeckle mask_a -> mask_b
            {
                let idx = seq.open(
                    cx,
                    state.tex.mask_w,
                    state.tex.mask_h,
                    &state.tex.mask_b,
                    clear0.clone(),
                    None
                );
                let d = &mut draws.despeckle;
                d.quad_a = target_a;
                d.src_a = Vec4f {
                    x: 1.0 / state.tex.mask_w as f32,
                    y: 1.0 / state.tex.mask_h as f32,
                    z: aw as f32,
                    w: ah as f32,
                };
                d.draw_vars.set_texture(0, &state.tex.mask_a);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
                seq.close(cx, idx);
            }
            // 2d. downsample mask_b -> coverage atlas (persistent, loads).
            // The downsample covers the rect; the pad ring around it is read
            // by the encode and the dilate's `covf`, so it is zeroed here
            // rather than left holding whatever the last bake wrote.
            {
                let idx = seq.open(
                    cx,
                    state.size,
                    state.size,
                    &state.tex.cov,
                    load(Vec4f::default()),
                    None
                );
                for rect in batch_zero_rects(&state.regions, &[*ri], state.size) {
                    zero_rect(cx, &mut draws.zero, rect, state.size, Vec4f::default());
                }
                let d = &mut draws.downsample;
                d.quad_a = r.rect.uv_remap(state.size);
                d.src_a = Vec4f {
                    x: 1.0 / state.tex.mask_w as f32,
                    y: 1.0 / state.tex.mask_h as f32,
                    z: 0.0,
                    w: 0.0,
                };
                d.rect_a = Vec4f {
                    x: r.rect.x as f32,
                    y: r.rect.y as f32,
                    z: r.rect.w as f32,
                    w: r.rect.h as f32,
                };
                d.draw_vars.set_texture(0, &state.tex.mask_b);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
                seq.close(cx, idx);
            }
        }

        // ---- 3. Lamps: per lamp a 6-face depth render + one additive
        // gather over every batch region in radius.
        for li in &lamps {
            let light = &state.lights[*li];
            // A fixture must not shadow its own bulb, at any placed scale
            // (lightmap::lamp_clearance).
            let clearance = crate::lightmap::lamp_clearance(light);
            {
                let idx = seq.open(
                    cx,
                    LAMP_FACE_RES * 3,
                    LAMP_FACE_RES * 2,
                    &state.tex.lamp_depth,
                    DrawPassClearColor::ClearWith(Vec4f {
                        x: 1.0,
                        y: 1.0,
                        z: 1.0,
                        w: 1.0
                    }),
                    Some(&state.tex.lamp_depth_z)
                );
                let lamp_range = Vec4f {
                    x: clearance,
                    y: light.radius,
                    z: 0.0,
                    w: 0.0,
                };
                for face in 0..6 {
                    let (rx, ry, rz, tile) = lamp_face(light.pos, face);
                    let d = &mut draws.lamp_depth;
                    d.set_morph(cx.cx,None);
                    d.lamp_range = lamp_range;
                    d.face_rx = rx;
                    d.face_ry = ry;
                    d.face_rz = rz;
                    d.tile_a = tile;
                    for m in &state.meshes {
                        if !sphere_touches_box(light.pos, light.radius, m.min, m.max) {
                            continue;
                        }
                        d.transform = m.transform;
                        d.draw_vars.geometry_id = Some(m.geometry);
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                    if let Some(g) = &state.box_geometry {
                        d.transform = Mat4f::identity();
                        d.draw_vars.geometry_id = Some(g.geometry_id());
                        if d.draw_vars.can_instance() {
                            cx.add_instance(&mut d.draw_vars);
                        }
                    }
                }
                seq.close(cx, idx);
            }
            {
                let idx = seq.open(
                    cx,
                    state.size,
                    state.size,
                    &state.tex.lamp_a,
                    load(Vec4f::default()),
                    None
                );
                let lamp_a = Vec4f {
                    x: light.pos.x,
                    y: light.pos.y,
                    z: light.pos.z,
                    w: light.radius,
                };
                let lamp_b = Vec4f {
                    x: light.color.x,
                    y: light.color.y,
                    z: light.color.z,
                    w: light.spot,
                };
                let lamp_c = Vec4f {
                    x: light.dir.x,
                    y: light.dir.y,
                    z: light.dir.z,
                    w: 1.0, // lamp mode
                };
                let lamp_d = Vec4f {
                    x: clearance,
                    y: light.radius,
                    z: 0.06,
                    w: RAY_OFFSET,
                };
                for ri in batch {
                    let r = &state.regions[*ri];
                    if !sphere_touches_box(light.pos, light.radius, r.min, r.max) {
                        continue;
                    }
                    match r.kind {
                        RegionKind::Mesh(mi) => {
                            let m = &state.meshes[mi];
                            let d = &mut draws.lamp_mesh;
                            d.transform = m.transform;
                            d.target_a = r.rect.uv_remap(state.size);
                            d.lamp_a = lamp_a;
                            d.lamp_b = lamp_b;
                            d.lamp_c = lamp_c;
                            d.lamp_d = lamp_d;
                            d.draw_vars.set_texture(0, &state.tex.lamp_depth);
                            d.draw_vars.geometry_id = Some(m.geometry);
                            if d.draw_vars.can_instance() {
                                cx.add_instance(&mut d.draw_vars);
                            }
                        }
                        RegionKind::Ground => {
                            let Some(g) = &state.ground else { continue };
                            let d = &mut draws.lamp_ground;
                            d.quad_a = r.rect.uv_remap(state.size);
                            d.ground_a = g.world;
                            d.hf_a = g.hf;
                            d.lamp_a = lamp_a;
                            d.lamp_b = lamp_b;
                            d.lamp_c = lamp_c;
                            d.lamp_d = lamp_d;
                            d.draw_vars.set_texture(0, &state.tex.lamp_depth);
                            d.draw_vars.set_texture(1, &g.heights_tex);
                            if d.draw_vars.can_instance() {
                                cx.add_instance(&mut d.draw_vars);
                            }
                        }
                    }
                }
                seq.close(cx, idx);
            }
        }

        // ---- 4. Lamp dilate x2 + smooth: lamp_a -> lamp_b -> lamp_a ->
        // lamp_b; encode reads lamp_b. Each destination is zeroed over this
        // batch's footprint first: the dilate itself writes the rect, while
        // the encode reads the rect PLUS the pad ring, and a loading target
        // would hand that ring the previous bake's light.
        for mode in 0..lamp_dilate_passes {
            let (src, dst) = match mode {
                0 => (&state.tex.lamp_a, &state.tex.lamp_b),
                1 => (&state.tex.lamp_b, &state.tex.lamp_a),
                _ => (&state.tex.lamp_a, &state.tex.lamp_b),
            };
            let idx = seq.open(cx, state.size, state.size, dst, load(Vec4f::default()), None);
            for rect in batch_zero_rects(&state.regions, batch, state.size) {
                zero_rect(cx, &mut draws.zero, rect, state.size, Vec4f::default());
            }
            for ri in batch {
                let r = &state.regions[*ri];
                let d = &mut draws.lamp_dilate;
                d.quad_a = r.rect.uv_remap(state.size);
                d.rect_px = Vec4f {
                    x: r.rect.x as f32,
                    y: r.rect.y as f32,
                    z: r.rect.w as f32,
                    w: r.rect.h as f32,
                };
                d.misc_a = Vec4f {
                    x: inv_size,
                    y: mode as f32,
                    z: 0.0,
                    w: 0.0,
                };
                d.draw_vars.set_texture(0, src);
                // Chart coverage (written by this batch's downsample passes,
                // which run earlier in the sequence): the dilate distrusts
                // partially-covered chart-edge texels and rebuilds them from
                // the interior — see DrawLmLampDilate.
                d.draw_vars.set_texture(1, &state.tex.cov);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
            }
            seq.close(cx, idx);
        }

        // ---- 5. Distance transform: seed + CHAMFER_STEPS relaxations,
        // ping-ponging dt_a/dt_b. Scratch — cleared to FAR every pass, so
        // pad texels around each rect decode to "fully lit".
        let far_clear = DrawPassClearColor::ClearWith(Vec4f {
            x: 1.0,
            y: 1.0,
            z: 0.0,
            w: 1.0,
        });
        for step in 0..dt_passes {
            let (src, dst) = if step % 2 == 0 {
                (&state.tex.dt_b, &state.tex.dt_a)
            } else {
                (&state.tex.dt_a, &state.tex.dt_b)
            };
            let idx = seq.open(cx, state.size, state.size, dst, far_clear.clone(), None);
            for ri in batch {
                let r = &state.regions[*ri];
                let d = &mut draws.chamfer;
                d.quad_a = r.rect.uv_remap(state.size);
                d.rect_px = Vec4f {
                    x: r.rect.x as f32,
                    y: r.rect.y as f32,
                    z: r.rect.w as f32,
                    w: r.rect.h as f32,
                };
                d.misc_a = Vec4f {
                    x: inv_size,
                    y: if step == 0 { 0.0 } else { 1.0 },
                    z: 0.0,
                    w: 0.0,
                };
                d.draw_vars.set_texture(0, &state.tex.cov);
                d.draw_vars.set_texture(1, src);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
            }
            seq.close(cx, idx);
        }
        // 1 + CHAMFER_STEPS passes: final result lands in dt_a when the
        // count is odd, dt_b when even.
        let dt_final = if (1 + CHAMFER_STEPS) % 2 == 1 {
            &state.tex.dt_a
        } else {
            &state.tex.dt_b
        };

        // ---- 6. Encode into the atlas (persistent; loads). Quads expanded
        // one texel to stamp the pad ring's default.
        if !batch.is_empty() {
            let idx = seq.open(
                cx,
                state.size,
                state.size,
                &state.tex.atlas,
                load(Vec4f {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0
                }),
                None
            );
            for ri in batch {
                let r = &state.regions[*ri];
                // The same footprint the accumulator was zeroed over — the
                // encode's pad ring may only ever read texels this bake
                // itself defined.
                let ex = r.rect.padded(state.size);
                let d = &mut draws.encode;
                d.quad_a = ex.uv_remap(state.size);
                d.rect_px = Vec4f {
                    x: ex.x as f32,
                    y: ex.y as f32,
                    z: ex.w as f32,
                    w: ex.h as f32,
                };
                let show = std::env::var("MAKEPAD_GPU_LM_SHOW")
                    .ok()
                    .and_then(|v| v.parse::<f32>().ok())
                    .unwrap_or(0.0);
                // The world-space sun band in THIS region's texels: the
                // penumbra is a world width, not a texel count, so a shadow
                // edge keeps one softness crossing regions of different
                // density. Floored at 1 texel (a chart cannot resolve
                // narrower) and capped inside the DT's 6-texel reach.
                let band = (crate::lightmap::LM_SUN_BAND_WORLD * r.tpu).clamp(1.0, 5.0);
                d.misc_a = Vec4f {
                    x: inv_size,
                    y: show,
                    z: band,
                    w: 0.0,
                };
                d.draw_vars.set_texture(0, dt_final);
                d.draw_vars.set_texture(1, &state.tex.cov);
                d.draw_vars.set_texture(2, &state.tex.lamp_b);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
            }
            seq.close(cx, idx);
        }

        // ---- 7. Shadow-top plane: convert + two min-dilate rings, only
        // when the ground region was in this batch (its sun depth is still
        // in the scratch — it was processed last).
        if ground_in_batch {
            if let (Some(g), Some(cam)) = (&state.ground, ground_cam) {
                let gr = state
                    .regions
                    .iter()
                    .find(|r| matches!(r.kind, RegionKind::Ground))
                    .unwrap();
                let rect_px = Vec4f {
                    x: gr.rect.x as f32,
                    y: gr.rect.y as f32,
                    z: gr.rect.w as f32,
                    w: gr.rect.h as f32,
                };
                let quad_a = gr.rect.uv_remap(state.size);
                // 7a. FAR sun depth from the ground camera: flipped z01 test
                // keeps the surface nearest the ground along the ray — the
                // CPU top plane's `scene_nearest_block` (a slab records its
                // UNDERSIDE, so the slab's own top escapes its shadow).
                {
                    let idx = seq.open(
                        cx,
                        SUN_DEPTH_RES,
                        SUN_DEPTH_RES,
                        &state.tex.sun_far,
                        DrawPassClearColor::ClearWith(Vec4f {
                            x: 1.0,
                            y: 1.0,
                            z: 1.0,
                            w: 1.0
                        }),
                        Some(&state.tex.sun_depth_z)
                    );
                    let flip = Vec4f {
                        x: 1.0,
                        y: 0.0,
                        z: 0.0,
                        w: 0.0,
                    };
                    // Statics only, like every atlas pass: the top plane
                    // serves the OnChange ground-projection path, and its
                    // blockers are the baked scene's.
                    draw_atlas_sun_depth(cx, &mut draws, &state, cam, flip,
                        &mut create_material_shadow, &mut self.fallback_shaders);
                    seq.close(cx, idx);
                }
                {
                    let idx = seq.open(
                        cx,
                        state.size,
                        state.size,
                        &state.tex.top_a,
                        load(Vec4f {
                            x: 1.0,
                            y: 1.0,
                            z: 1.0,
                            w: 1.0
                        }),
                        None
                    );
                    let d = &mut draws.top;
                    d.quad_a = quad_a;
                    d.sun_rx = cam.rx;
                    d.sun_ry = cam.ry;
                    d.sun_rz = cam.rz;
                    d.top_a = Vec4f {
                        x: cam.zr,
                        y: sun_dir.y,
                        z: g.top_base,
                        w: g.top_range,
                    };
                    d.params_a = Vec4f {
                        x: if sun_up { 1.0 } else { 0.0 },
                        y: cam.bias01,
                        z: RAY_OFFSET,
                        w: 0.0,
                    };
                    d.ground_a = g.world;
                    d.hf_a = g.hf;
                    d.draw_vars.set_texture(0, &state.tex.atlas);
                    d.draw_vars.set_texture(1, &state.tex.sun_far);
                    d.draw_vars.set_texture(2, &g.heights_tex);
                    if d.draw_vars.can_instance() {
                        cx.add_instance(&mut d.draw_vars);
                    }
                    seq.close(cx, idx);
                }
                for ring in 0..2 {
                    let (src, dst) = if ring == 0 {
                        (&state.tex.top_a, &state.tex.top_b)
                    } else {
                        (&state.tex.top_b, &state.tex.top_a)
                    };
                    let idx = seq.open(
                        cx,
                        state.size,
                        state.size,
                        dst,
                        load(Vec4f {
                            x: 1.0,
                            y: 1.0,
                            z: 1.0,
                            w: 1.0
                        }),
                        None
                    );
                    let d = &mut draws.top_dilate;
                    d.quad_a = quad_a;
                    d.rect_px = rect_px;
                    d.misc_a = Vec4f {
                        x: inv_size,
                        y: 0.0,
                        z: 0.0,
                        w: 0.0,
                    };
                    d.draw_vars.set_texture(0, src);
                    if d.draw_vars.can_instance() {
                        cx.add_instance(&mut d.draw_vars);
                    }
                    seq.close(cx, idx);
                }
            }
        }

        let encoded = seq.cursor;
        if !self.fallback_shaders.is_empty() {
            // Pool entries can be rebound even across batches of the same bake.
            self.fallback_pass = self.pool.iter().filter_map(|p| {
                p.sun_depth_binding.map(|when| (when, p.pass.draw_pass_id()))
            }).max_by_key(|(when, _)| *when).map(|(_, pass)| pass);
        }
        assert!(encoded <= n_passes, "gpu lightmap pass budget mismatch");
        self.draws = Some(draws);
        self.state = Some(state);
        encoded
    }

    /// Render all sun cascades into the tiles of one cleared pass. Both
    /// modes draw the registered statics and any realized atlas casters.
    /// Realtime additionally draws rigid movers, posed characters and traced layers.
    /// Returns the pass count and whether a static caster is waiting for its material.
    fn encode_cascades(
        &mut self,
        cx: &mut CxDraw,
        static_casters: &[CasterSlice],
        movers: &[GpuLmMover],
        frame: &CsmFrame,
        live_count: usize,
    ) -> (usize, bool) {
        let res = self.csm_res;
        let (Some(csm_tex), Some(csm_z)) = (self.csm_tex.clone(), self.csm_depth.clone()) else {
            return (0, false);
        };
        let order = pass_order(&self.csm_pool, 1);
        let mut seq = PassSeq {
            pool: &mut self.csm_pool,
            sun_targets: None,
            order,
            cursor: 0,
        };
        let idx = seq.open(
            cx,
            res * CSM_GRID,
            res * CSM_GRID,
            &csm_tex,
            DrawPassClearColor::ClearWith(Vec4f {
                x: 1.0,
                y: 1.0,
                z: 1.0,
                w: 1.0,
            }),
            Some(&csm_z),
        );
        self.csm_tiles = *frame;
        let Some(mut draws) = self.draws.take() else {
            // The first settled frame can arrive while script holds the VM.
            // Publish a lit target now. Acquiring the drawers invalidates this keep.
            seq.close(cx, idx);
            self.csm_draws = 0;
            return (seq.cursor, false);
        };
        let state = self.state.take();
        // Rigid movers in geometry order: the batcher only appends to the
        // previous draw of the same geometry, and a town's cars interleave
        // body, glass and wheels copy by copy: every part of every car was
        // its own draw in every cascade. Grouped, each car model's part is
        // one instanced draw. (Morphed movers keep their own draws.)
        {
            use std::hash::{Hash, Hasher};
            let key = |m: &GpuLmMover| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                m.geometry.hash(&mut h);
                (m.morph.is_some(), h.finish())
            };
            self.csm_mover_order.clear();
            self.csm_mover_order.extend((0..movers.len()).filter(|i| movers[*i].skin.is_none()));
            self.csm_mover_order.sort_by_cached_key(|i| key(&movers[*i]));
        }
        // Posed world bounds, once per frame for all cascades (scratch
        // retained across frames: no per-frame allocation once warm).
        self.csm_mover_bounds.clear();
        self.csm_mover_bounds.extend(
            movers.iter().map(|m| crate::lightmap::world_bounds(&m.transform, (m.min, m.max))),
        );
        let host_casters = self.cascade_casters.clone();
        let mut draws_n = 0usize;
        // Casters that reach past their cascade's tile (drawn after the rest
        // through the discarding pipeline), by index.
        let mut straddle: Vec<&GpuBakeMesh> = Vec::new();
        // Where the backend applies the tile scissor, nothing reaches past
        // the tile at all and every caster takes the discard-free pipeline.
        let scissored = cx.cx.gpu_backend().honors_scissor();
        let material_shadow = &mut draws.material_shadow;
        let mut create_material_shadow = material_shadow.is_none();
        let mut static_material_pending = false;
        // The GPU profiler names each cascade's draws (fixed names: no formatting per frame).
        const CASCADE_NAMES: [&str; 8] = ["shadow csm cascade 0", "shadow csm cascade 1", "shadow csm cascade 2", "shadow csm cascade 3",
            "shadow csm cascade 4", "shadow csm cascade 5", "shadow csm cascade 6", "shadow csm cascade 7"];
        let outer_owner = cx.enter_draw_name(CASCADE_NAMES[0]);
        // The casters take the table the picture takes, bound by name in each pipeline.
        let elem_ctl = self.element_lookup.as_ref().map_or(Vec4f::default(), |(_, c)| vec4(c[0], c[1], c[2], c[3]));
        if let Some((map, _)) = &self.element_lookup {
            for vars in [&mut draws.sun_depth.draw_vars, &mut draws.sun_depth_inside.depth.draw_vars, &mut draws.sun_depth_cutout.depth.draw_vars, &mut draws.sun_depth_impostor.cutout.depth.draw_vars] {
                let shader = vars.draw_shader_id;
                let slot = shader.and_then(|s| cx.cx.draw_shaders[s.index].mapping.textures.iter().position(|t| t.id == live_id!(elem_map)));
                if let Some(slot) = slot {
                    vars.set_texture(slot, map);
                }
            }
        }
        draws.sun_depth.elem_ctl = elem_ctl;
        draws.sun_depth_inside.depth.elem_ctl = elem_ctl;
        draws.sun_depth_cutout.depth.elem_ctl = elem_ctl;
        draws.sun_depth_impostor.cutout.depth.elem_ctl = elem_ctl;
        for (ci, casc) in frame.cascades.iter().enumerate() {
            cx.exit_draw_label(outer_owner);
            cx.enter_draw_name(CASCADE_NAMES[ci.min(CASCADE_NAMES.len() - 1)]);
            let tile = csm_tile_clip(ci);
            // The tile in target pixels: every draw into this cascade is
            // scissored to it, so a caster larger than the tile (a city block
            // in the 13 m near cascade) rasterizes only its tile's texels
            // instead of up to the whole 2x2 target, every fragment of which
            // the tile clip then discarded.
            let scissor = Some([(ci % CSM_GRID) as u32 * res as u32, (ci / CSM_GRID) as u32 * res as u32, res as u32, res as u32]);
            // The tile's depth window: z_clip = z01 * (1 - y) + z.
            let (gs, go) = CSM_DEPTH_WINDOW;
            let gen = vec4(0.0, 1.0 - gs, go, 0.0);
            let d = &mut draws.sun_depth;
            d.set_morph(cx.cx, None);
            d.flip_a = gen;
            d.tile_a = tile;
            d.draw_vars.options.scissor = scissor;
            d.sun_rx = casc.rx;
            d.sun_ry = casc.ry;
            d.sun_rz = casc.rz;
            if let Some(state) = state.as_ref() {
                // Regioned meshes already live in the realized atlas state.
                // Its caster-only suffix is deliberately skipped here: the
                // upload-time registry below owns that lane in Realtime and
                // carries every material layer.
                for m in state.meshes.iter().take(state.region_mesh_count).filter(|m| m.material.is_none()) {
                    if !cascade_overlaps(casc, m.min, m.max) || !crate::shadow_csm::cascade_sees(casc, m.min, m.max) {
                        continue;
                    }
                    draws_n += 1;
                    draw_sun_caster(cx, d, material_shadow, &mut create_material_shadow, None,
                        m.geometry, m.transform, None);
                }
                if let Some(g) = &state.box_geometry {
                    d.transform = Mat4f::identity();
                    d.draw_vars.geometry_id = Some(g.geometry_id());
                    if d.draw_vars.can_instance() {
                        cx.add_instance(&mut d.draw_vars);
                    }
                }
            }
            // MAKEPAD_FOLIAGE_SHADOWS, the A/B switch for foliage casters:
            // far (no leaf cards in cascade 0), none (no cut-out casters),
            // near (stand-ins in cascade 1 only: the old cut-in at ~27 m).
            thread_local! { static MODE: u8 = match std::env::var("MAKEPAD_FOLIAGE_SHADOWS").as_deref() { Ok("far") => 1, Ok("none") => 2, Ok("near") => 3, _ => 0 }; }
            let mode = MODE.with(|m| *m);
            let band_in = |band: CasterBand, c: usize| if mode == 3 && band == CasterBand::Far { c == 1 } else { band.draws_in(c) };
            let draws_in = |band: CasterBand| band_in(band, ci);
            // Shadow LOD: a caster whose whole shadow the next finer cascade
            // serves (it draws there, and no receiver of that shadow reads
            // or cross-fades into this cascade) is left out of this one. Its
            // shadow is followed onto ground up to 2 m below its base.
            let finer = (ci > 0).then(|| &frame.cascades[ci - 1]);
            let held = |band: CasterBand, lo: Vec3f, hi: Vec3f| {
                finer.is_some_and(|f| band_in(band, ci - 1) && crate::shadow_csm::cascade_holds_shadow(f, lo, hi, 2.0))
            };
            // A caster that cannot rasterize past its tile (the scissor stops
            // it, or it lies wholly inside) draws through the pipeline without
            // the tile clip's discard: one with discard loses the GPU's
            // hidden-surface removal. Only casters reaching past the tile's
            // edge on a backend without the scissor pay for the clip.
            let di = &mut draws.sun_depth_inside.depth;
            di.flip_a = gen;
            di.tile_a = tile;
            di.draw_vars.options.scissor = scissor;
            di.sun_rx = casc.rx;
            di.sun_ry = casc.ry;
            di.sun_rz = casc.rz;
            straddle.clear();
            for m in casters_reaching(static_casters, casc).filter(|m| m.cutout.is_none() && m.material.is_none() && draws_in(m.band)) {
                if !cascade_overlaps(casc, m.min, m.max) || !crate::shadow_csm::cascade_sees(casc, m.min, m.max) || held(m.band, m.min, m.max) {
                    continue;
                }
                draws_n += 1;
                if !scissored && !crate::shadow_csm::cascade_contains_xy(casc, m.min, m.max) {
                    straddle.push(m);
                    continue;
                }
                di.transform = m.transform;
                di.draw_vars.geometry_id = Some(m.geometry);
                if di.draw_vars.can_instance() {
                    cx.add_instance(&mut di.draw_vars);
                }
            }
            let d = &mut draws.sun_depth;
            for m in &straddle {
                d.transform = m.transform;
                d.draw_vars.geometry_id = Some(m.geometry);
                if d.draw_vars.can_instance() {
                    cx.add_instance(&mut d.draw_vars);
                }
            }
            if let Some(state) = state.as_ref() {
                // Charted cut-outs follow the opaque prefix, boxes and layer casters.
                for &i in state.material_meshes.iter().take_while(|&&i| i < state.region_mesh_count) {
                    let m = &state.meshes[i];
                    if !cascade_overlaps(casc, m.min, m.max) || !crate::shadow_csm::cascade_sees(casc, m.min, m.max) {
                        continue;
                    }
                    draws_n += 1;
                    if let SunCasterDraw::Fallback(shader) = draw_sun_caster(cx, d, material_shadow,
                        &mut create_material_shadow, m.material.as_ref(), m.geometry, m.transform, None)
                    {
                        static_material_pending = static_material_pending || !cx.cx.draw_shader_failed(shader);
                    }
                }
            }
            // Cut-out layers after every opaque caster: their pipeline
            // discards, the opaque one above never does. A tree's leaf cards
            // in the first cascade, its stand-in's cards in the next (CasterBand);
            // a masked model without a stand-in in every one.
            // A stand-in (band Far) draws through the sun-facing impostor
            // caster: its quad is not the shape it casts.
            let dc = &mut draws.sun_depth_cutout;
            let dimp = &mut draws.sun_depth_impostor.cutout;
            let cut_slot = cutout_slot(cx.cx, &dc.depth.draw_vars);
            let imp_slot = cutout_slot(cx.cx, &dimp.depth.draw_vars);
            for d in [&mut *dc, &mut *dimp] {
                d.depth.flip_a = gen;
                d.depth.tile_a = tile;
                d.depth.draw_vars.options.scissor = scissor;
                d.depth.sun_rx = casc.rx;
                d.depth.sun_ry = casc.ry;
                d.depth.sun_rz = casc.rz;
            }
            for m in casters_reaching(static_casters, casc).filter(|m| {
                let selected = if m.cutout.is_some() {
                    mode != 2 && !(mode == 1 && m.band == CasterBand::Near)
                } else {
                    m.material.is_some()
                };
                selected && draws_in(m.band)
            }) {
                if !cascade_overlaps(casc, m.min, m.max) || !crate::shadow_csm::cascade_sees(casc, m.min, m.max) || held(m.band, m.min, m.max) {
                    continue;
                }
                draws_n += 1;
                if m.material.is_some() {
                    let stock = if scissored || crate::shadow_csm::cascade_contains_xy(casc, m.min, m.max) {
                        &mut *di
                    } else {
                        &mut *d
                    };
                    if let SunCasterDraw::Fallback(shader) = draw_sun_caster(cx, stock, material_shadow,
                        &mut create_material_shadow, m.material.as_ref(), m.geometry, m.transform, None)
                    {
                        static_material_pending = static_material_pending || !cx.cx.draw_shader_failed(shader);
                    }
                    continue;
                }
                let (d, slot) = if m.band == CasterBand::Far { (&mut *dimp, imp_slot) } else { (&mut *dc, cut_slot) };
                d.depth.transform = m.transform;
                d.depth.draw_vars.geometry_id = Some(m.geometry);
                if let (Some(t), Some(slot)) = (&m.cutout, slot) { d.depth.draw_vars.set_texture(slot, t); }
                let vars = &mut d.depth.draw_vars;
                if let Some((text, ink_alpha, number)) = m.msdf {
                    vars.set_uniform(cx.cx, live_id!(msdf_fill), &text.fill);
                    vars.set_uniform(cx.cx, live_id!(msdf_border), &text.border);
                    vars.set_uniform(cx.cx, live_id!(msdf_ctl), &[text.border_width, text.range, 0.0, 0.0]);
                    vars.set_uniform(cx.cx, live_id!(msdf_plate_cells), &text.plate_cells.unwrap_or([0.0;4]));
                    vars.set_uniform(cx.cx, live_id!(msdf_ink_alpha), &[ink_alpha]);
                    vars.set_uniform(cx.cx, live_id!(msdf_number), &[number]);
                } else { vars.set_uniform(cx.cx, live_id!(msdf_ctl), &[0.0;4]); }
                if d.depth.draw_vars.can_instance() {
                    cx.add_instance(&mut d.depth.draw_vars);
                }
            }
            let d = &mut draws.sun_depth;
            let di = &mut draws.sun_depth_inside.depth;
            for &i in &self.csm_mover_order {
                let (mv, (lo, hi)) = (&movers[i], &self.csm_mover_bounds[i]);
                // Rigid movers cull by their posed AABB. Morphed casters are
                // never culled by a rest AABB (a posed limb can leave it);
                // the GPU clips them.
                if mv.morph.is_none() && (!cascade_overlaps(casc, *lo, *hi) || !crate::shadow_csm::cascade_sees(casc, *lo, *hi) || held(CasterBand::All, *lo, *hi)) {
                    continue;
                }
                draws_n += 1;
                let stock = if mv.morph.is_none() && (scissored || crate::shadow_csm::cascade_contains_xy(casc, *lo, *hi)) {
                    &mut *di
                } else {
                    &mut *d
                };
                draw_sun_caster(cx, stock, material_shadow, &mut create_material_shadow,
                    mv.material.as_ref(), mv.geometry, mv.transform, mv.morph.as_ref());
            }
            for (mv, (lo, hi)) in movers.iter().zip(&self.csm_mover_bounds) {
                let Some(skin) = &mv.skin else { continue };
                // A posed limb can leave the rest bounds, but not by more
                // than the body's own size: cull by the bounds grown that
                // much, so a character far outside this cascade (across the
                // island, off-screen, parked out of sight) costs nothing.
                let half = (*hi - *lo) * 0.5;
                let grow = half.x.max(half.y).max(half.z) + 0.25;
                let grow = vec3f(grow, grow, grow);
                if !cascade_overlaps(casc, *lo - grow, *hi + grow) || !crate::shadow_csm::cascade_sees(casc, *lo - grow, *hi + grow) {
                    continue;
                }
                if held(CasterBand::All, *lo - grow, *hi + grow) {
                    continue;
                }
                draws_n += 1;
                let ds = &mut draws.sun_depth_skinned;
                ds.set_morph(cx.cx,mv.morph.as_ref());
                ds.sun_rx = casc.rx;
                ds.sun_ry = casc.ry;
                ds.sun_rz = casc.rz;
                ds.flip_a = gen;
                ds.tile_a = tile;
                ds.draw_vars.options.scissor = scissor;
                ds.transform = mv.transform;
                ds.skin_a.x = skin.joint_base;
                ds.draw_vars.set_texture(0, &skin.joint_tex);
                ds.draw_vars.geometry_id = Some(mv.geometry);
                if ds.draw_vars.can_instance() {
                    cx.add_instance(&mut ds.draw_vars);
                }
            }
            if let Some(casters) = &host_casters {
                draws_n += casters.borrow_mut().draw_cascade(cx, &CascadeTile { cascade: casc, finer, tile, depth: CSM_DEPTH_WINDOW, scissor });
            }
            if self.mode == GpuLightmapMode::Realtime {
                for batch in &self.traced_casters {
                    let mut batch = batch.borrow_mut();
                    let TracedSunBatch { groups, draw, .. } = &mut *batch;
                    let draw = draw.as_mut().expect("admitted Sun draw");
                    debug_assert_eq!(gen.x, 0.0, "traced rays require the unflipped cascade");
                    let pitch = traced_batch_pitch(cx.cx, draw);
                    let coarse_only = traced_cascade_coarse_only(casc.texel_world, pitch);
                    draw.draw_vars.set_uniform(cx.cx, live_id!(trace_coarse_only), &[coarse_only]);
                    draw.sun_rx = casc.rx;
                    draw.sun_ry = casc.ry;
                    draw.sun_rz = casc.rz;
                    draw.tile_a = tile;
                    draw.flip_a = gen;
                    draw.draw_vars.options.scissor = scissor;
                    for group in groups {
                        if !cascade_overlaps(casc, group.min, group.max) || !crate::shadow_csm::cascade_sees(casc, group.min, group.max)
                            || held(CasterBand::All, group.min, group.max) { continue; }
                        draw.transform = group.transform;
                        draw.draw_vars.geometry_id = Some(group.geometry);
                        if draw.draw_vars.can_instance() {
                            cx.add_instance(&mut draw.draw_vars);
                            draws_n += 1;
                        }
                    }
                }
            }
        }
        cx.exit_draw_label(outer_owner);
        seq.close(cx, idx);
        // The depth drawers are shared with the atlas passes (whole target, no lookup).
        draws.sun_depth.elem_ctl = Vec4f::default();
        draws.sun_depth.draw_vars.options.scissor = None;
        draws.sun_depth_cutout.depth.draw_vars.options.scissor = None;
        draws.sun_depth_impostor.cutout.depth.draw_vars.options.scissor = None;
        draws.sun_depth_inside.depth.draw_vars.options.scissor = None;
        draws.sun_depth_skinned.draw_vars.options.scissor = None;
        self.csm_draws = draws_n;
        self.csm_whole = true;
        let encoded = seq.cursor;
        let caster_counts = csm_caster_counts(
            state.as_ref(),
            static_casters.iter().map(|s| s.casters.len()).sum::<usize>(),
            live_count,
        );
        let statics = caster_counts.0;
        if encoded > 0 && self.csm_logged != Some(caster_counts) {
            log!(
                "gpu csm: {} cascades at {}px, {} static + {} live caster(s)",
                CSM_CASCADES,
                res,
                statics,
                live_count
            );
            self.csm_logged = Some(caster_counts);
        }
        self.draws = Some(draws);
        self.state = state;
        (encoded, static_material_pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csm_device_policy_clamps_and_explicit_environment_wins() {
        let mut policy = CsmPolicy {
            device: CsmConfig::default(),
            env_resolution: None,
            env_far_range: None,
        };
        assert_eq!(policy.effective(), DEFAULT_CSM_CONFIG);
        assert_eq!(policy.tile_resolution(GpuLightmapMode::OnChange), 1024);
        assert_eq!(policy.tile_resolution(GpuLightmapMode::Realtime), DEFAULT_CSM_CONFIG.tile_resolution);
        assert_eq!(
            policy.set_device(1, 100_000.0),
            CsmConfig {
                tile_resolution: MIN_CSM_TILE_RESOLUTION,
                far_range: MAX_CSM_FAR_RANGE,
            }
        );

        assert_eq!(policy.tile_resolution(GpuLightmapMode::OnChange), MIN_CSM_TILE_RESOLUTION);
        policy.env_resolution = Some(1536);
        policy.env_far_range = Some(120.0);
        assert_eq!(
            policy.set_device(1024, 48.0),
            CsmConfig {
                tile_resolution: 1536,
                far_range: 120.0,
            },
            "explicit launch overrides must not be silently replaced by XR policy"
        );
        assert_eq!(policy.tile_resolution(GpuLightmapMode::OnChange), 1536);
    }

    #[test]
    fn the_same_cascade_casters_handed_again_keep_the_drawn_cascades() {
        struct Casters;
        impl CascadeCasters for Casters {
            fn revision(&self) -> u64 { 1 }
            fn draw_cascade(&mut self, _cx: &mut CxDraw, _at: &CascadeTile) -> usize { 0 }
        }
        let drawn = CsmDrawn { frame: [crate::shadow_csm::CsmCascade::default(); CSM_CASCADES], res: 1024, lookup: None, casters: 1 };
        let casters: std::rc::Rc<std::cell::RefCell<dyn CascadeCasters>> = std::rc::Rc::new(std::cell::RefCell::new(Casters));
        let mut baker = GpuLightmapBaker::default();
        baker.set_cascade_casters(Some(casters.clone()));
        baker.csm_drawn = Some((drawn, 1));
        // a second camera hands its fork the shared casters on every draw
        baker.set_cascade_casters(Some(casters));
        assert!(baker.csm_drawn.is_some(), "the same casters handed again keep the cascades drawn from them");
        baker.set_cascade_casters(Some(std::rc::Rc::new(std::cell::RefCell::new(Casters))));
        assert!(baker.csm_drawn.is_none(), "other casters draw the cascades again");
        baker.csm_drawn = Some((drawn, 1));
        baker.set_cascade_casters(None);
        assert!(baker.csm_drawn.is_none(), "taking the casters away draws the cascades again");
    }

    #[test]
    fn changing_csm_budget_invalidates_the_last_fitted_frame() {
        let mut baker = GpuLightmapBaker::default();
        // Do not let a developer's shell override make this unit test depend
        // on its process environment.
        baker.csm_policy.env_resolution = None;
        baker.csm_policy.env_far_range = None;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let texture = Texture::new(&mut cx);
        baker.csm_tex = Some(texture.clone());
        baker.csm_depth = Some(texture);
        baker.csm_last = Some(CsmFrame::default());

        assert_eq!(
            baker.set_csm_config(1024, 48.0),
            CsmConfig {
                tile_resolution: 1024,
                far_range: 48.0,
            }
        );
        assert!(baker.csm_last.is_none());
        assert_eq!(baker.csm_config().tile_resolution, 1024);
        // The shape-coupled pair is released together, so the next sync
        // cannot assemble a mixed-resolution framebuffer.
        assert!(baker.csm_tex.is_none());
        assert!(baker.csm_depth.is_none());
        assert_eq!(baker.csm_spent.len(), 2, "the dropped pair waits for the next sync to release its storage");
        assert!(
            baker.csm_binding().is_none(),
            "no target means no binding, whatever the last fitted frame was"
        );
    }

    /// The regression this file exists to pin: the cascade tier is NOT a
    /// passenger of the atlas layout. A world with no static lightmap at
    /// all — flat starter terrain, no props, so the renderer never
    /// schedules a bake job — must still allocate cascade targets and hand
    /// the materials a binding in Realtime. When these were fields of
    /// `BakeState`, pressing F8 in such a world produced no cascades, no
    /// binding, and every dynamic shadow vanished instead of upgrading.
    #[test]
    fn the_cascade_tier_serves_a_world_with_no_atlas_layout() {
        let mut baker = GpuLightmapBaker::default();
        baker.csm_policy.env_resolution = None;
        baker.csm_policy.env_far_range = None;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        assert!(baker.state.is_none() && baker.pending.is_none());
        assert!(
            !baker.has_state(),
            "the scenario under test is a world the atlas never realized"
        );

        // At a common tile resolution the live switch reuses both attachments.
        baker.set_csm_config(1024, 40.0);
        baker.set_mode(GpuLightmapMode::Realtime);
        baker.sync_csm_targets(&mut cx);
        assert!(
            baker.csm_tex.is_some() && baker.csm_depth.is_some(),
            "Realtime must allocate its cascade targets without an atlas"
        );
        baker.csm_last = Some(CsmFrame::default());
        let (frame, depth, inv_res) = baker
            .csm_binding()
            .expect("a fitted frame plus a target is a complete binding");
        assert!(frame.on && !frame.settled);
        assert!(
            (inv_res - 1.0 / baker.csm_res as f32).abs() < 1.0e-9,
            "the binding's inverse resolution must match the allocated tile"
        );

        // A live switch keeps both targets, with an active daylight binding
        // even before the first settled fit. Off releases the pair.
        let color = baker.csm_tex.as_ref().unwrap().texture_id();
        baker.set_mode(GpuLightmapMode::OnChange);
        baker.sync_csm_targets(&mut cx);
        assert_eq!(baker.csm_tex.as_ref().unwrap().texture_id(), color);
        assert!(baker.csm_last.is_none());
        let (frame, settled_depth, settled_inv_res) = baker.csm_binding().unwrap();
        assert!(frame.on && frame.settled);
        assert!(frame.cascades.iter().all(|c| c.rz.w < 0.0), "unfitted rings must read lit");
        assert_eq!(settled_depth.texture_id(), depth.texture_id());
        assert_eq!(settled_inv_res, inv_res);
        // With no caster drawers yet, the recording itself must still clear
        // the sampled depth. Off must release the pass's texture handles too.
        let parent = DrawPass::new(&mut cx);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&parent, Some(1.0));
            assert_eq!(baker.encode_cascades(&mut draw, &[], &[], &frame, 0), (1, false));
            draw.end_pass(&parent);
        }
        let pass = baker.csm_pool[0].pass.draw_pass_id();
        assert!(matches!(cx.passes[pass].clear_depth, DrawPassClearDepth::ClearWith(d) if d == 1.0));
        assert_eq!(cx.passes[pass].depth_texture.as_ref().unwrap().texture_id(), depth.texture_id());
        baker.csm_sun_up = false;
        assert!(baker.csm_binding().is_none(), "sun down disables the cascade binding");
        baker.set_mode(GpuLightmapMode::Off);
        baker.sync_csm_targets(&mut cx);
        assert!(baker.csm_tex.is_none() && baker.csm_depth.is_none());
        assert!(cx.passes[pass].depth_texture.is_none() && cx.passes[pass].color_textures.is_empty());
        assert!(baker.csm_binding().is_none());

        baker.enter_realm();
        baker.set_mode(GpuLightmapMode::OnChange);
        baker.sync_csm_targets(&mut cx);
        assert!(baker.csm_binding().unwrap().0.settled, "a cold settled world needs no atlas or prior Realtime frame");

        baker.set_csm_config(2048, 40.0);
        for (mode, edge) in [(GpuLightmapMode::Realtime, 2048), (GpuLightmapMode::OnChange, 1024)] {
            // A receiver bound this depth; one that does not draw in the next tier keeps it.
            let held = baker.csm_depth.clone();
            baker.set_mode(mode);
            baker.sync_csm_targets(&mut cx);
            assert_eq!(baker.csm_res, edge, "the allocated tile follows the active tier");
            assert!(baker.csm_spent.is_empty(), "the sync releases the storage of the targets it replaced");
            assert!(
                held.is_some_and(|h| Some(h.texture_id()) != baker.csm_depth.as_ref().map(|d| d.texture_id())),
                "a new tile edge gets a new pair, the receiver's old one released under it"
            );
        }
        assert_eq!(baker.csm_binding().unwrap().2, 1.0 / 1024.0);
        assert_eq!(baker.settled_cell, crate::shadow_csm::settled_cell(40.0, 1024.0));
    }

    /// Imported editor geometry has no renderer lightmap chart, but its
    /// upload-time static registry is still the complete static half of the
    /// Realtime CSM pass. This is the CPU-side form of the zero-caster
    /// regression: no `BakeState` must not erase registered model layers.
    #[test]
    fn registered_static_layers_do_not_need_an_atlas_state() {
        assert_eq!(csm_caster_counts(None, 9, 0), (9, 0));
        assert_eq!(csm_caster_counts(None, 9, 3), (9, 3));
    }

    /// The boot tier rule: desktop-class HDR GPUs get cascades, mobile and
    /// XR parts (and anything without float16 blend) keep the baked tier.
    #[test]
    fn boot_tier_follows_the_gpu() {
        use GpuLightmapMode::*;
        assert_eq!(GpuLightmapMode::for_gpu(true, "apple", "apple m-series"), Realtime);
        assert_eq!(GpuLightmapMode::for_gpu(true, "nvidia", "nvidia geforce gpu-a"), Realtime);
        assert_eq!(GpuLightmapMode::for_gpu(true, "intel", "intel(r) arc(tm) graphics"), Realtime);
        assert_eq!(GpuLightmapMode::for_gpu(false, "intel", "intel(r) uhd graphics 620"), OnChange);
        assert_eq!(GpuLightmapMode::for_gpu(true, "qualcomm", "adreno (tm) 740"), OnChange);
        assert_eq!(GpuLightmapMode::for_gpu(true, "arm", "mali-g78"), OnChange);
    }

    /// The mode split is airtight by construction: exactly ONE tier serves
    /// the dynamic casters in each mode. OnChange = prebaked SDF quads only;
    /// Realtime = everything through the per-frame cascades and the SDF
    /// tier draws nothing (both at once would double every shadow, neither
    /// would lose them).
    #[test]
    fn each_mode_serves_dynamics_through_exactly_one_tier() {
        let on_change = dynamic_shadow_tiers(GpuLightmapMode::OnChange);
        assert!(on_change.sdf_quads && !on_change.csm);
        assert!(on_change.static_csm);
        let realtime = dynamic_shadow_tiers(GpuLightmapMode::Realtime);
        assert!(!realtime.sdf_quads && realtime.csm);
        assert!(!realtime.static_csm);
        let off = dynamic_shadow_tiers(GpuLightmapMode::Off);
        assert!(!off.sdf_quads && !off.csm);
        assert!(!off.static_csm);
        for mode in [GpuLightmapMode::OnChange, GpuLightmapMode::Realtime] {
            let t = dynamic_shadow_tiers(mode);
            assert!(
                t.sdf_quads ^ t.csm,
                "{mode:?} must use exactly one dynamic shadow tier"
            );
        }
    }

    /// THE atlas invariant (user directive), BOTH modes: one dirty kick
    /// bakes the whole atlas ONCE, camera-blind; every following frame with
    /// no world edit encodes ZERO atlas passes — Realtime's per-frame work
    /// is the cascades, never the atlas. A regression that re-dirties the
    /// atlas routinely fails here, it doesn't just feel slow.
    #[test]
    fn steady_state_encodes_zero_atlas_passes() {
        let mut dirty = true;
        let mut queue = std::collections::VecDeque::new();
        // The kick: all regions, and a world smaller than the budget still
        // bakes in ONE frame (the small-scene picture is unchanged).
        let first = schedule_regions(&mut dirty, &mut queue, 4, None, DEFAULT_BAKE_BUDGET);
        assert_eq!(first, vec![0, 1, 2, 3]);
        assert!(!dirty, "the kick must consume the dirty bit");
        assert!(queue.is_empty());
        // Steady state: N frames, nothing edits the world — nothing bakes.
        // The scheduler is mode-blind by construction, so this covers
        // Realtime's "zero lightmap sun passes" mirror too.
        for frame in 0..600 {
            let batch = schedule_regions(&mut dirty, &mut queue, 4, None, DEFAULT_BAKE_BUDGET);
            assert!(
                batch.is_empty(),
                "atlas re-baked at steady-state frame {frame}: {batch:?}"
            );
        }
        // The debug pin narrows a kick to one region without unconsuming
        // the bit.
        dirty = true;
        assert_eq!(
            schedule_regions(&mut dirty, &mut queue, 4, Some(2), DEFAULT_BAKE_BUDGET),
            vec![2]
        );
        assert!(
            schedule_regions(&mut dirty, &mut queue, 4, Some(2), DEFAULT_BAKE_BUDGET).is_empty()
        );
    }

    /// The amortization contract: one kick still bakes every region exactly
    /// once, in order, but spread over frames — a city of thousands of lit
    /// props must not encode thousands of passes in the frame the player is
    /// waiting on. And it still ENDS: after the queue drains, steady state
    /// is zero passes forever, budget or no budget.
    #[test]
    fn a_big_kick_is_spread_over_frames_and_still_bakes_everything_once() {
        let mut dirty = true;
        let mut queue = std::collections::VecDeque::new();
        let regions = 3285; // the city that froze for four seconds
        let budget = 24;
        let mut baked = Vec::new();
        let mut frames = 0;
        loop {
            let batch = schedule_regions(&mut dirty, &mut queue, regions, None, budget);
            if batch.is_empty() {
                break;
            }
            assert!(
                batch.len() <= budget,
                "frame {frames} encoded {} regions, over the {budget} budget",
                batch.len()
            );
            frames += 1;
            baked.extend(batch);
        }
        assert_eq!(baked, (0..regions).collect::<Vec<_>>());
        assert_eq!(frames, regions.div_ceil(budget));
        for _ in 0..600 {
            assert!(schedule_regions(&mut dirty, &mut queue, regions, None, budget).is_empty());
        }

        // Budget 0 is the offline escape hatch: the whole kick at once.
        dirty = true;
        assert_eq!(
            schedule_regions(&mut dirty, &mut queue, regions, None, 0).len(),
            regions
        );

        // A NEW kick supersedes a half-drained queue: the layout the old
        // regions indexed is gone, and baking them into the new atlas would
        // light the wrong rects.
        dirty = true;
        let _ = schedule_regions(&mut dirty, &mut queue, 100, None, 10);
        assert_eq!(queue.len(), 90);
        dirty = true;
        let batch = schedule_regions(&mut dirty, &mut queue, 5, None, 10);
        assert_eq!(batch, vec![0, 1, 2, 3, 4]);
        assert!(queue.is_empty());
    }

    /// Progress is what an app puts in front of a player who is looking at a
    /// flat-lit world: it counts up, and it stops existing the moment the
    /// lighting has settled.
    #[test]
    fn bake_progress_reports_only_while_the_lighting_is_filling_in() {
        let mut baker = GpuLightmapBaker::default();
        baker.bake_budget = 10;
        assert!(baker.bake_progress().is_none(), "nothing scheduled, nothing to report");

        baker.dirty = true;
        let batch = schedule_regions(
            &mut baker.dirty,
            &mut baker.bake_queue,
            25,
            None,
            baker.bake_budget,
        );
        baker.bake_total = batch.len() + baker.bake_queue.len();
        assert_eq!(baker.bake_progress(), Some((10, 25)));
        assert!(!baker.is_idle(), "a half-baked atlas is not settled content");

        let _ = schedule_regions(
            &mut baker.dirty,
            &mut baker.bake_queue,
            25,
            None,
            baker.bake_budget,
        );
        assert_eq!(baker.bake_progress(), Some((20, 25)));
        let _ = schedule_regions(
            &mut baker.dirty,
            &mut baker.bake_queue,
            25,
            None,
            baker.bake_budget,
        );
        assert!(baker.bake_progress().is_none());
    }

    #[test]
    fn atlas_delivery_is_atomic_across_a_multiframe_bake() {
        let mut delivery = Some("new atlas and matching remaps");
        assert!(take_completed_delivery(&mut delivery, true, 0).is_none());
        assert!(take_completed_delivery(&mut delivery, false, 133).is_none());
        assert!(take_completed_delivery(&mut delivery, false, 13).is_none());
        assert_eq!(take_completed_delivery(&mut delivery, false, 0), Some("new atlas and matching remaps"));
        assert!(take_completed_delivery(&mut delivery, false, 0).is_none());
    }

    fn ground_region(min: Vec3f, max: Vec3f, px: usize) -> Region {
        Region {
            rect: LmRect { x: 1, y: 1, w: px, h: px },
            kind: RegionKind::Ground,
            min,
            max,
            tpu: px as f32 / (max.x - min.x).max(0.001),
        }
    }

    /// RE-BAKE IDEMPOTENCE, at the layer a CPU test can hold: a batch zeroes
    /// exactly what it writes — every region it bakes, over the full
    /// footprint (chart rect + pad ring) the splat, the dilate and the
    /// encode reach — and NOTHING a region outside the batch owns.
    ///
    /// Both halves are load-bearing and both were violated in one direction
    /// or the other:
    /// * too little zero (the shipped bug): the accumulator loads, so a rim
    ///   texel the coverage rasterization missed kept the previous bake's
    ///   light and the dilate carried it one ring further out on every
    ///   re-bake. Measured on a settled 98-region town re-baked into its own
    ///   targets: 13142 -> 20777 -> 25669 -> 29019 -> 31775 texels changed,
    ///   all brighter, none dimmer.
    /// * too much zero: an amortized kick bakes 24 regions a frame, so
    ///   zeroing a region this batch is not baking would blank light that is
    ///   already correct.
    ///
    /// The end-to-end counterpart is MAKEPAD_GPU_LM_REBAKE (renderer.rs),
    /// which re-bakes a live world and diffs the atlas bytes.
    #[test]
    fn a_batch_zeroes_exactly_the_regions_it_bakes() {
        // A packed strip: 10px regions on the pack's 1-texel gutter.
        let size = 64;
        let regions: Vec<Region> = [(1, 1), (13, 1), (1, 13), (13, 13)]
            .iter()
            .map(|(x, y)| Region {
                rect: LmRect { x: *x, y: *y, w: 10, h: 10 },
                kind: RegionKind::Ground,
                min: v3(0.0, 0.0, 0.0),
                max: v3(1.0, 1.0, 1.0),
                tpu: 10.0,
            })
            .collect();
        let batch = vec![0usize, 2];
        let zeros = batch_zero_rects(&regions, &batch, size);

        assert_eq!(zeros.len(), batch.len(), "one footprint per region baked");
        for (slot, ri) in batch.iter().enumerate() {
            let r = regions[*ri].rect;
            let z = zeros[slot];
            // Covers the chart rect...
            assert!(
                z.x <= r.x && z.y <= r.y && z.x + z.w >= r.x + r.w && z.y + z.h >= r.y + r.h,
                "region {ri}: zero {z:?} does not cover its chart {r:?}"
            );
            // ...and exactly the ring the encode stamps around it.
            assert_eq!(z, r.padded(size), "region {ri}: zero is not the write footprint");
        }
        // Regions this batch does not bake keep every texel they own.
        for (ri, region) in regions.iter().enumerate() {
            if batch.contains(&ri) {
                continue;
            }
            for z in &zeros {
                assert!(
                    !z.intersects(&region.rect),
                    "a batch zero {z:?} blanks region {ri} {:?}, which it never re-bakes",
                    region.rect
                );
            }
        }
    }

    /// The bake's own alarm, both ways. A blowout that "pops in" seconds
    /// after a world appears must be attributable from the LOG — so the
    /// region that will flood has to name itself, and a region running
    /// inside its headroom has to stay quiet. (A report that cries wolf is
    /// worse than no report: this is the test that keeps it honest.)
    #[test]
    fn the_bake_reports_the_region_that_will_flood_and_stays_quiet_otherwise() {
        use crate::lightmap::{
            lamp_daylight_scale, lamp_photometry, LM_LAMP_SAT_TEXELS,
        };
        // The reported world: noon over a town-sized ground region, one ×2
        // Kenney lantern in the middle of it.
        let daylight = 0.861; // measured, and what the bake logs at 12.5
        let mount = 1.369 * 2.0;
        let (radius, strength) = lamp_photometry(mount);
        let tint = Vec3f { x: 1.0, y: 0.775, z: 0.475 };
        let region = ground_region(
            v3(-50.0, -1.0, -50.0),
            v3(37.0, 2.0, 37.0),
            1024,
        );
        let tpu = 11.77;

        // WITHOUT the rail: a 0.30 pool against 0.139 of headroom paints
        // far more than the collar a fixture is allowed.
        let blown = vec![LmLight {
            pos: v3(14.0, mount, -5.0),
            color: tint * strength,
            radius,
            dir: v3(0.0, -1.0, 0.0),
            spot: 1.0,
            ..Default::default()
        }];
        let e = region_exposure(&region, &blown, daylight, tpu);
        assert_eq!(e.lamps, 1);
        assert!(e.sum > 1.0, "the reported blowout did not reproduce: {}", e.sum);
        assert!(
            e.clip_texels > LM_LAMP_SAT_TEXELS,
            "the blown street was inside the collar budget: {} texels",
            e.clip_texels
        );

        // WITH it: same lamp, same sun, nothing over the ceiling and
        // nothing to shout about.
        let scale = lamp_daylight_scale(daylight);
        let railed = vec![LmLight {
            color: tint * (strength * scale),
            ..blown[0].clone()
        }];
        let e = region_exposure(&region, &railed, daylight, tpu);
        assert!(e.sum <= 1.0, "the rail did not hold: {}", e.sum);
        assert_eq!(e.clip_texels, 0.0, "a railed pool still clipped the frame");

        // Two lamps 26 m apart do not ADD into a brightness neither of them
        // delivers — the loose bound that made the first cut of this report
        // cry wolf on the ground region.
        let pair = vec![
            railed[0].clone(),
            LmLight { pos: v3(-12.0, mount, 5.0), ..railed[0].clone() },
        ];
        let e2 = region_exposure(&region, &pair, daylight, tpu);
        assert_eq!(e2.lamps, 2);
        assert!(
            (e2.lamp_peak - e.lamp_peak).abs() < 1e-3,
            "distant pools summed: one {} vs two {}",
            e.lamp_peak,
            e2.lamp_peak
        );

        // And a region no lamp reaches is not lamp-lit at all.
        let far = ground_region(v3(400.0, 0.0, 400.0), v3(500.0, 1.0, 500.0), 64);
        let e3 = region_exposure(&far, &pair, daylight, tpu);
        assert_eq!(e3.lamps, 0);
        assert_eq!(e3.lamp_peak, 0.0);
        assert_eq!(e3.sum, daylight);
    }

    #[test]
    fn entering_a_realm_clears_scene_state_but_preserves_mode_and_device_pool() {
        let mut baker = GpuLightmapBaker::default();
        baker.csm_policy.env_resolution = None;
        baker.csm_policy.env_far_range = None;
        baker.set_mode(GpuLightmapMode::Realtime);
        baker.set_csm_config(1024, 48.0);
        baker.dirty = true;
        baker.bake_queue.extend([0, 1, 2]);
        baker.bake_total = 3;
        baker.rt_frames = 9;
        baker.rt_us = 42;
        // A pass cannot be constructed without a draw context, but an empty
        // pool still pins the important ownership rule: enter_realm does not
        // replace the pool allocation or the lazily-created draw shaders.
        let pool_capacity = baker.pool.capacity();

        baker.enter_realm();

        assert_eq!(baker.mode(), GpuLightmapMode::Realtime);
        assert_eq!(
            baker.csm_config(),
            CsmConfig {
                tile_resolution: 1024,
                far_range: 48.0,
            }
        );
        assert!(baker.pending.is_none());
        assert!(baker.state.is_none());
        assert!(baker.csm_last.is_none());
        assert!(!baker.dirty);
        assert!(
            baker.bake_queue.is_empty() && baker.bake_progress().is_none(),
            "regions of the realm we just left must never bake into the next one"
        );
        assert_eq!(baker.rt_frames, 0);
        assert_eq!(baker.rt_us, 0);
        assert_eq!(baker.pool.capacity(), pool_capacity);
    }

    #[test]
    fn far_cascade_sets_trace_coarse_only_at_1_5x_pitch() {
        use crate::custom_material::{TracedProgram, TracedSurfacePasses, TracedSurfaceRecipe};
        use makepad_draw::makepad_platform::{Geometry, Texture, TextureFormat};

        assert_eq!(traced_cascade_coarse_only(0.149, Some(0.10)), 0.0);
        assert_eq!(traced_cascade_coarse_only(0.15, Some(0.10)), 1.0);
        assert_eq!(traced_cascade_coarse_only(0.50, Some(0.10)), 1.0);
        assert_eq!(traced_cascade_coarse_only(0.50, None), 0.0);
        assert_eq!(traced_cascade_coarse_only(0.50, Some(0.0)), 0.0);

        let mut cx = crate::renderer::variants::tests::shader_cx();
        let vol = Texture::new_with_format(&mut cx, TextureFormat::Unknown);
        let coarse = Texture::new_with_format(&mut cx, TextureFormat::Unknown);
        let palette = Texture::new_with_format(&mut cx, TextureFormat::Unknown);
        let mut recipe = TracedSurfaceRecipe::volume(0.10, 32);
        recipe.textures = [
            (live_id!(trace_volume), vol),
            (live_id!(trace_coarse), coarse),
            (live_id!(trace_palette), palette),
        ].into();
        let mut program = TracedProgram::new(
            recipe,
            TracedSurfacePasses { sun: true, ..TracedSurfacePasses::OUTSIDE },
            false,
        );
        program.prepare_sun(&mut cx, |_| Ok(true)).expect("sun volume shader compiles");
        let batch = program.sun_batch.expect("sun batch");
        let geom = Geometry::new(&mut cx);
        let (sun_shader_id, coarse_offset) = {
            let mut b = batch.borrow_mut();
            let draw = b.draw.as_ref().expect("compiled DrawTracedSun");
            let pitch = traced_batch_pitch(&cx, draw).expect("pitch uniform populated");
            assert!((pitch - 0.10).abs() < 1e-6, "expected 0.10 m pitch, got {pitch}");
            let (off, slots) = draw
                .draw_vars
                .uniform_range(&cx, live_id!(trace_coarse_only))
                .expect("trace_coarse_only uniform");
            assert_eq!(slots, 1);
            let shader_id = draw.draw_vars.draw_shader_id.expect("sun shader id");
            // Four casters placed in successive cascade rings so shadow-LOD `held()`
            // admits one into each of cascades 0..4 without suppressing outer rings.
            for x in [0.0f32, 12.0, 30.0, 70.0] {
                b.groups.push(TracedGroup {
                    geometry: geom.geometry_id(),
                    transform: Mat4f::translation(vec3f(x, 0.0, 0.0)),
                    min: vec3f(x - 1.0, 0.0, -1.0),
                    max: vec3f(x + 1.0, 2.0, 1.0),
                });
            }
            (shader_id, off)
        };

        let mut baker = GpuLightmapBaker::default();
        baker.csm_policy.env_resolution = None;
        baker.csm_policy.env_far_range = None;
        baker.set_mode(GpuLightmapMode::Realtime);
        baker.set_csm_config(1024, 40.0);
        baker.sync_csm_targets(&mut cx);
        assert!(baker.ensure_draws(&mut cx), "cascade draws must initialize");
        baker.traced_casters.push(batch);

        let mut frame = CsmFrame::default();
        frame.on = true;
        for (i, (half_extent, texel)) in [
            (8.0f32, 0.05f32),
            (20.0, 0.14),
            (45.0, 0.15),
            (100.0, 0.40),
        ]
        .into_iter()
        .enumerate()
        {
            let inv = 1.0 / half_extent;
            let c = &mut frame.cascades[i];
            c.texel_world = texel;
            c.rx = vec4(inv, 0.0, 0.0, 0.0);
            c.ry = vec4(0.0, inv, 0.0, 0.0);
            c.rz = vec4(0.0, 0.0, inv, 0.5);
            c.view_hull_n = 0;
        }

        let parent = DrawPass::new(&mut cx);
        {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&parent, Some(1.0));
            let (encoded, _) = baker.encode_cascades(&mut draw, &[], &[], &frame, 0);
            assert_eq!(encoded, 1);
            draw.end_pass(&parent);
        }

        let pass = baker.csm_pool[0].pass.draw_pass_id();
        let dl_id = cx.passes[pass].main_draw_list_id.expect("cascade draw list");
        let items = &cx.draw_lists[dl_id].draw_items;
        let mut recorded = Vec::new();
        for i in 0..items.len() {
            if let Some(call) = items[i].draw_call() {
                if call.draw_shader_id == sun_shader_id {
                    if let Some(&val) = call.dyn_uniforms.get(coarse_offset) {
                        recorded.push(val);
                    }
                }
            }
        }
        assert_eq!(
            recorded,
            vec![0.0, 0.0, 1.0, 1.0],
            "cascades with texel_world >= 1.5 * pitch must record trace_coarse_only = 1.0"
        );
    }
}
