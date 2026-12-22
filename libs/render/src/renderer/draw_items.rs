//! Per-frame draw payloads: GPU-skinned characters, SDF shadow quads, layer materials.

use super::*;
use makepad_scene::Blend;
use std::sync::Arc;

/// An owned draw value or a shared immutable snapshot of the same data.
pub enum SkinnedDrawData<T: ?Sized + ToOwned> {
    Owned(T::Owned),
    Shared(Arc<T>),
}

impl<T: ?Sized + ToOwned> Clone for SkinnedDrawData<T>
where
    T::Owned: Clone,
{
    fn clone(&self) -> Self {
        match self {
            Self::Owned(value) => Self::Owned(value.clone()),
            Self::Shared(value) => Self::Shared(value.clone()),
        }
    }
}

impl<T: ?Sized + ToOwned> std::ops::Deref for SkinnedDrawData<T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Self::Owned(value) => std::borrow::Borrow::borrow(value),
            Self::Shared(value) => value,
        }
    }
}

/// One GPU-skinned character instance for [`Renderer::draw_scene_full`].
/// The per-frame payload is the joint `palette`; the rig's rest mesh is
/// resident on the GPU ([`Renderer::upload_skin_rig`]).
#[derive(Clone)]
pub struct SkinnedDraw {
    /// Stable per-character id — the rotational-shadow keyframe cache key.
    pub key: u64,
    /// Which resident rest mesh this character wears. Characters of one rig
    /// share the geometry and batch into one draw item.
    pub rig: u64,
    pub transform: Mat4f,
    /// Per-character wash over the model's own colours, so one rig can furnish
    /// a village without every villager being the same figure.
    pub tint: Vec4f,
    /// Hue degrees, saturation multiplier, value multiplier, reserved.
    pub color_adjust: Vec4f,
    /// Index into [`SkinnedBatch::textures`]. Characters from different packs
    /// carry different atlases, and binding one character's atlas to another
    /// does not fail — it renders, wrongly, looking like a shading bug.
    pub texture: usize,
    /// This frame's joint palette ([`crate::skin::SkinnedModel::palette`]).
    pub palette: SkinnedDrawData<[Mat4f]>,
    /// Posed model-space bounds for frustum culling
    /// ([`crate::skin::SkinnedModel::posed_bounds`]) — no posed vertices
    /// exist on the CPU to measure any more.
    pub bounds: Option<(Vec3f, Vec3f)>,
    /// Walk-cycle phase, 0..1 through the clip — picks the pose-phase atlas
    /// row pair so the shadow breathes with the stride.
    pub gait_phase: f32,
    pub morph_clip: Option<SkinnedDrawData<str>>,
    pub morph_time:f32,
    pub morph_looping:bool,
    /// Host-resolved crossfades shared by every draw of this pose.
    pub morph_pose: Option<Arc<[f32; 32]>>,
    /// 0 = idle stance, 1 = full walk; mixes the idle row toward the
    /// phase rows exactly the way the pose blend does.
    pub gait_blend: f32,
    /// Where this rig's offline `.shadowsdf` sidecar lives: the rig's
    /// source GLB path plus its [`crate::skin::SkinnedModel::rest_hash`]
    /// (the `.skinao` keying scheme). The ONLY source of a rig's SDF
    /// shadow atlas — tools/ao_bake writes `<glb>.shadowsdf`, the runtime
    /// loads it or the rig's characters blob.
    pub sdf_sidecar: Option<(String, u64)>,
}

impl SkinnedDraw {
    /// Untinted: the model's own colours, unchanged.
    pub fn new(key: u64, rig: u64, transform: Mat4f) -> Self {
        Self {
            key,
            rig,
            transform,
            tint: vec4(1.0, 1.0, 1.0, 1.0),
            color_adjust: vec4(0.0, 1.0, 1.0, 0.0),
            texture: 0,
            palette: SkinnedDrawData::Owned(Vec::new()),
            bounds: None,
            gait_phase: 0.0,
            morph_clip:None,morph_time:0.0,morph_looping:true,morph_pose:None,
            gait_blend: 0.0,
            sdf_sidecar: None,
        }
    }

    pub fn with_morph_time(mut self, clip: Option<String>, time: f32, looping: bool) -> Self {
        self.morph_pose = None;
        self.morph_clip = clip.map(SkinnedDrawData::Owned);
        self.morph_time = time;
        self.morph_looping = looping;
        self
    }

    pub fn with_tint(mut self, tint: Vec4f) -> Self {
        self.tint = tint;
        self
    }

    pub fn with_color_adjust(mut self, color_adjust: Vec4f) -> Self {
        self.color_adjust = color_adjust;
        self
    }

    /// Which atlas this character samples.
    pub fn with_texture(mut self, texture: usize) -> Self {
        self.texture = texture;
        self
    }

    pub fn with_palette(mut self, palette: Vec<Mat4f>) -> Self {
        self.palette = SkinnedDrawData::Owned(palette);
        self
    }

    /// Submit a retained palette and clip name, including to additional camera views.
    pub fn with_shared_pose(
        mut self, palette: Arc<[Mat4f]>, clip: Arc<str>, time: f32, looping: bool,
    ) -> Self {
        self.palette = SkinnedDrawData::Shared(palette);
        self.morph_pose = None;
        self.morph_clip = Some(SkinnedDrawData::Shared(clip));
        self.morph_time = time;
        self.morph_looping = looping;
        self
    }

    /// Submit both halves of a sampled pose without resampling in each pass.
    pub fn with_sampled_pose(mut self, palette: Arc<[Mat4f]>, morph: Option<Arc<[f32; 32]>>) -> Self {
        self.palette = SkinnedDrawData::Shared(palette);
        self.morph_pose = morph;
        self
    }

    pub(super) fn morph_weights(&self, source: &crate::asset_morph::AssetMorph) -> [f32; 32] {
        self.morph_pose.as_deref().copied().unwrap_or_else(||
            source.sample_playback(self.morph_clip.as_deref(), self.morph_time, self.morph_looping))
    }

    pub fn with_bounds(mut self, bounds: Option<(Vec3f, Vec3f)>) -> Self {
        self.bounds = bounds;
        self
    }

    /// Where the rig's offline `.shadowsdf` sidecar lives (see
    /// [`Self::sdf_sidecar`]): the source GLB path — the sidecar is
    /// `<glb>.shadowsdf` beside it — and the rig's rest hash to key it.
    pub fn with_sdf_sidecar(mut self, glb_path: &str, source_hash: u64) -> Self {
        self.sdf_sidecar = Some((glb_path.to_string(), source_hash));
        self
    }

    /// This frame's walk-cycle phase (0..1) and idle-to-walk blend, driving
    /// the pose-phase shadow atlas rows.
    pub fn with_gait(mut self, phase: f32, blend: f32) -> Self {
        self.gait_phase = phase;
        self.gait_blend = blend;
        self
    }
}

/// The skinned characters for one frame, drawn between the opaque and alpha
/// passes (so blob shadows and sensor ghosts blend over them correctly).
pub struct SkinnedBatch<'a> {
    pub skinned: &'a mut DrawSceneSkinnedGpu,
    /// One atlas per distinct character pack; items index into it. A village
    /// of Kenney civilians shares a single entry (one `colormap.png` per
    /// pack), so the common case stays one texture and one bind.
    pub textures: Vec<&'a Texture>,
    pub items: Vec<SkinnedDraw>,
}

/// One caster's SDF-silhouette shadow record, mirroring
/// [`crate::shaders::DrawSceneShadowSdf`]'s instance fields. `atlas` picks
/// the texture at draw: a rig id for characters, a model index for cars —
/// both mapped through [`SdfAtlasKey`].
pub(super) struct SdfInstance {
    pub(super) atlas: SdfAtlasKey,
    pub(super) a: Vec4f,
    pub(super) b: Vec4f,
    pub(super) c: Vec4f,
    pub(super) d: Vec4f,
    pub(super) e: Vec4f,
}

/// Which uploaded atlas an [`SdfInstance`] draws with. Ord so the draw loop
/// can sort the frame's instances and share one draw item per atlas.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SdfAtlasKey {
    Rig(u64),
    Model(String),
}

/// What the runtime needs to address a rig's uploaded SDF atlas: the shared
/// window every cell maps (shadow_sdf.rs `rect`), the pose rows, and the
/// encode band for converting edge softness into encoded-d units.
#[derive(Clone, Copy)]
pub(super) struct SdfMeta {
    pub(super) rect: Vec4f,
    pub(super) rows: usize,
    pub(super) band_world: f32,
    pub(super) len_per_unit: f32,
}

/// SDF shadow edge softness, sprite units: the base half-width at the feet
/// and the extra per unit of source height (contact hardening — the tip of
/// a shadow is cast by the head and blurs wider than the feet's contact).
/// The paint lane's map slot: a terrain tile's weight map, or a worn road
/// part's band map (material_surface.rs `SplatBand`). It is the PBR lane's
/// cookie atlas slot, which the paint lane never reads as cookies (it keeps
/// the no-cookie hooks); shaders/splat.rs reads it only through the weight
/// lookup and `splat_band_texel`.
const SPLAT_MAP_SLOT: LiveId = live_id!(cookie_atlas);

pub(super) const SDF_SOFT_BASE: f32 = 0.05;
pub(super) const SDF_SOFT_HARDEN: f32 = 0.10;

/// Car-tilt gate for the SDF quad: the atlas bakes the car FLAT, and the
/// quad follows the local ground plane, which reads fine up to moderate
/// tilt. Beyond this cosine of body-up vs world-up (~37 degrees) the flat
/// sprite lies — a rolled or launched car falls back to the plain blob.
pub(super) const SDF_CAR_TILT_MIN_UP: f32 = 0.8;

/// Airborne gate: above this many units of clear air under the wheels the
/// flat silhouette stops being the car's shadow (mid-jump, off a ramp
/// lip) — blob until it lands. Characters keep their sprite when jumping
/// (limbs read even in the air); a car's roof-line does not.
pub(super) const SDF_CAR_AIR_MAX: f32 = 1.5;

/// May a car draw its flat SDF sprite, or must it fall back to the blob?
/// `up_y` = cosine of body-up against world-up (the transform's normalised
/// y basis), `air` = clear units between the wheels and the receiver.
pub(super) fn car_sprite_allowed(up_y: f32, air: f32) -> bool {
    up_y >= SDF_CAR_TILT_MIN_UP && air <= SDF_CAR_AIR_MAX
}

/// A character shadow's resolved landing (see
/// [`Renderer::character_shadow_anchor`]).
pub(super) struct ShadowAnchor {
    /// FOOT-END landing point, y at the receiver surface: the caster's
    /// ground contact, moved only by the HEIGHT-driven part of the offset
    /// policy (a jump slides the whole shadow off the feet — that is the
    /// point of a jump shadow). A lamp lean NEVER moves this end: a shadow
    /// roots at the feet and its body sweeps away from the light, so a
    /// grounded caster's root is always their own contact point. The
    /// silhouette quad pins its window origin (the bake's ground anchor)
    /// here.
    pub(super) root: Vec3f,
    /// The owning light's full lean, world xz: the direction the
    /// silhouette POINTS (away from the light), magnitude the light's
    /// mid-body projection. Supplies the quad's long-axis direction and
    /// nothing else — leaning translates the BODY of the shadow, not its
    /// contact.
    pub(super) lean: Vec2f,
    /// Normal + slope bias to clear the receiver.
    pub(super) lift: f32,
    /// Final shadow alpha: drop fade × height fade × lamp boost.
    pub(super) alpha: f32,
    /// Sprite scale multiplier (swells with height).
    pub(super) size_mul: f32,
    /// 0..1 — how much the dominant lamp owns this shadow.
    pub(super) lamp_w: f32,
}

/// The whole character-shadow anchor policy as a free function, so the GPU
/// fan, the CPU fallback AND the unit tests all read the same numbers —
/// see [`Renderer::character_shadow_anchor`] for the policy prose.
pub(super) fn character_shadow_anchor(
    feet: Vec3f,
    receiver: &Receiver,
    sun: &SunLight,
    lights: &[crate::lightmap::LmLight],
) -> Option<ShadowAnchor> {
    let (g0, _) = receiver.sample(feet.x, feet.z);
    let h = (feet.y - g0).max(0.0);
    let sy = sun.dir.y.max(0.2);
    // Strongest lamp at the feet — same attenuation/cone math as the
    // shader term, so what lights the character is what owns its shadow.
    let sun_i = sun.color.x.max(sun.color.y).max(sun.color.z)
        * (sun.dir.y * 4.0).clamp(0.0, 1.0);
    let mut best: Option<(f32, &crate::lightmap::LmLight)> = None;
    for l in lights {
        if l.radius <= 0.0 {
            continue;
        }
        let (dx, dy, dz) = (feet.x - l.pos.x, feet.y - l.pos.y, feet.z - l.pos.z);
        let d2 = dx * dx + dy * dy + dz * dz;
        if d2 >= l.radius * l.radius {
            continue;
        }
        let d = d2.sqrt().max(1.0e-4);
        let att = 1.0 - d / l.radius;
        let cone = (((l.pos.y - feet.y) / d + 0.35) / 1.35).clamp(0.0, 1.0);
        let s = light_intensity(l) * att * att * (cone * cone * l.spot + (1.0 - l.spot));
        if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
            best = Some((s, l));
        }
    }
    let mut lamp_w = 0.0;
    if let Some((lamp_i, _)) = best {
        let ratio = (lamp_i * 2.0) / (lamp_i * 2.0 + sun_i + 1.0e-4);
        lamp_w = ((ratio - 0.35) / 0.4).clamp(0.0, 1.0);
    }
    // The lean policy, as a function of caster height `hh`: sun projection
    // blended toward the dominant lamp's true mid-body projection.
    let lean_at = |hh: f32| -> Vec2f {
        let mut off = vec2f(-sun.dir.x / sy * hh, -sun.dir.z / sy * hh);
        if lamp_w > 0.0 {
            let (_, l) = best.expect("lamp_w > 0 implies a best lamp");
            let (hx, hz) = (feet.x - l.pos.x, feet.z - l.pos.z);
            let rho = (hx * hx + hz * hz).sqrt();
            // The LEAN saturates faster than the dominance itself: sqrt
            // eases the blend toward the lamp's TRUE projection while a
            // meaningful share of the light is the lamp's. Linear was
            // measured too timid in the day village — dominance ~0.7 beside
            // a lamp halved a ~0.7-unit true offset into a sub-half-unit
            // nudge that read as nothing. Darkening keeps the LINEAR weight:
            // alpha is about energy, the lean is about where the silhouette
            // POINTS, and only the second one was invisible.
            let off_w = lamp_w.sqrt();
            if rho > 0.15 {
                // Shadow of a mid-body occluder thrown by the bulb.
                const MID: f32 = 0.9;
                let denom = (l.pos.y - g0 - MID).max(0.5);
                let m = (rho * (MID + hh) / denom).min(2.5);
                let (lx, lz) = (hx / rho * m, hz / rho * m);
                off = vec2f(off.x + (lx - off.x) * off_w, off.y + (lz - off.y) * off_w);
            } else {
                // Dead under the bulb: no direction — it only darkens.
                off = vec2f(off.x * (1.0 - off_w), off.y * (1.0 - off_w));
            }
        }
        off
    };
    let lean = lean_at(h);
    // The ROOT moves only with the height-driven part of the lean: the
    // full lean minus what the policy would say for the same caster
    // standing on the ground. Grounded (h = 0) the two cancel exactly and
    // the root IS the contact point — a lamp lean redirects the body of
    // the shadow but never detaches it from the boots (the floating-
    // sideways-silhouette report this parameterisation replaces). Airborne
    // the difference is the true projection growth with height, sun and
    // lamp alike, so a jump still slides the whole shadow.
    let ground_lean = lean_at(0.0);
    let root_x = feet.x + lean.x - ground_lean.x;
    let root_z = feet.z + lean.y - ground_lean.y;
    let probe = vec3f(root_x, feet.y, root_z);
    let (ground, normal, alpha, _) = shadow_drop_params(probe, receiver, sun)?;
    let slope = (1.0 - normal.y.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    Some(ShadowAnchor {
        root: vec3f(root_x, ground, root_z),
        lean,
        lift: SHADOW_NORMAL_BIAS + SHADOW_SLOPE_BIAS * slope,
        alpha: (alpha * (1.0 + 0.7 * lamp_w)).min(0.6)
            * (1.0 - h / 4.0).clamp(0.0, 1.0),
        // Height swells the sprite (occluder distance); a dominant lamp
        // COMPRESSES it toward the root instead. The silhouette is baked
        // against the SUN, so under a bulb it still carries the sun's
        // elongation — at dusk a whole body-length of it — and a near-
        // vertical light must pin the shadow small and dark at the feet.
        // The quad scales about its window origin — the pinned foot end —
        // (the SDF quad's sdf_b.z is this same number), so scaling shortens
        // the FAR end toward the feet, which is exactly "compressed toward
        // the feet". 0.4x at full dominance.
        size_mul: (1.0 + 0.25 * h) * (1.0 - 0.6 * lamp_w),
        lamp_w,
    })
}

/// The plane an SDF shadow quad should lie on: the anchor's own landing
/// height, RAISED to the highest receiver surface under the silhouette's
/// down-sun run. The quad is one flat plane; when the silhouette crosses
/// onto a HIGHER receiver top — a road slab 8 cm proud of the grass its
/// caster stands on — a plane anchored at the caster's ground sits UNDER
/// that top and the whole silhouette depth-buries: the shadow vanishes
/// entirely at exactly the headings that lay it across the slab (and
/// flickers with camera angle at the slab's silhouette edge). A shadow
/// floating a few centimetres above the lower surface is invisible; a
/// buried one is a missing shadow, so raising is always the right trade.
/// `(gx, gz)` is the unit axis TOWARD the light, `len` the silhouette's
/// world-unit reach away from it (the atlas window's down-sun extent x
/// the sprite scale).
pub(super) fn sdf_quad_ground(anchor: Vec3f, receiver: &Receiver, gx: f32, gz: f32, len: f32) -> f32 {
    let mut y = anchor.y;
    for f in [0.5f32, 1.0] {
        let (sy, _) = receiver.sample(anchor.x - gx * len * f, anchor.z - gz * len * f);
        if sy > y {
            y = sy;
        }
    }
    y
}

/// A layer's glass, sheet and coat terms as the PBR shader's three uniforms.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MaterialOptics {
    /// transmission, ior, thickness (mesh units), coat roughness.
    pub(super) optics: [f32; 4],
    /// attenuation colour, 1 / attenuation distance (0: none).
    pub(super) retention: [f32; 4],
    /// sheet transmission colour, sheet share.
    pub(super) sheet: [f32; 4],
    /// The weather's grip: porosity, wear (`weather_mat`, shaders/weathering.rs).
    pub(super) weathering: [f32; 4],
}

impl Default for MaterialOptics {
    fn default() -> Self {
        Self { optics: [0.0, 1.5, 0.0, 0.03], retention: [1.0, 1.0, 1.0, 0.0], sheet: [1.0, 1.0, 1.0, 0.0], weathering: [-1.0, -1.0, 0.0, 0.0] }
    }
}

impl MaterialOptics {
    /// Light passes through the surface (glass, water in a vessel).
    pub(super) fn transmits(&self) -> bool {
        self.optics[0] > 0.0
    }

    pub(super) fn of(pbr: &crate::model::PbrMaterial) -> Self {
        let d = pbr.attenuation_distance;
        let (a, s) = (pbr.attenuation_color, pbr.subsurface_color);
        Self {
            optics: [pbr.transmission, pbr.ior, pbr.thickness, pbr.clearcoat_roughness],
            retention: [a.x, a.y, a.z, if d.is_finite() && d > 0.0 { 1.0 / d } else { 0.0 }],
            sheet: [s.x, s.y, s.z, pbr.subsurface],
            weathering: pbr.weathering,
        }
    }
}

/// One draw layer's metallic-roughness material, resident.
///
/// Neutral (`metallic 0, roughness 1, orm_on false`) is exactly the shading
/// the diffuse lane gives, which is what a layer gets when its own material
/// carries no shininess — including inside a model that IS on the PBR lane
/// because some OTHER layer is shiny. That matters: the glTF default is
/// `metallic 1`, and a layer taken literally at that would lose its whole
/// diffuse lobe and render black.
#[derive(Clone)]
pub(super) struct LayerMaterial {
    pub(super) cluster_bounds: Option<(Vec3f, Vec3f)>,
    pub(super) name: std::sync::Arc<str>,
    pub(super) traced_required: Option<(std::sync::Arc<str>, TracedLayerRole)>,
    pub(super) surface: Option<crate::material_surface::UploadedSurface>,
    pub(super) metallic: f32,
    pub(super) roughness: f32,
    /// The metallicRoughness map, or a white 1x1 when the material is
    /// factors-only (`orm_on` false folds it out of both products anyway).
    pub(super) orm: Texture,
    pub(super) orm_on: bool,
    /// Magnified texels draw nearest (the glTF sampler's `magFilter`).
    pub(super) mag_nearest: bool,
    /// The layer's base texture can fail the alpha test, so the layer
    /// needs the shader that can discard (opaque.rs).
    pub(super) cutout: bool,
    pub(super) optics: MaterialOptics,
}

impl LayerMaterial {
    /// A directional atlas card is a replacement for the body, not
    /// another opaque surface or a source of indirect light.
    pub(super) fn is_impostor(&self) -> bool {
        self.surface.as_ref().is_some_and(|s| s.definition.impostor > 0.0)
    }
}

/// Which shader a model pass drives.
///
/// The two lanes share every line of [`Renderer::draw_models_inner`]:
/// [`DrawScenePbr`] derefs [`DrawSceneSkinned`], so all the per-instance
/// state — transform, lightmap window, dynamic-light gate, AO binding — is
/// written through one type, and the lanes differ only in the material the
/// PBR shader additionally reads. A model picks its lane at LOAD time
/// (`LoadedModel::wants_pbr`), so a frame is at most two passes over the
/// instance list regardless of how the scene is mixed.
pub(super) enum ModelDraw<'a> {
    Diffuse(&'a mut DrawSceneSkinned),
    Pbr(&'a mut DrawScenePbr),
    Traced(&'a str, &'a mut DrawScenePbr, bool),
    TracedInside(&'a str, &'a mut DrawScenePbr, bool),
    Custom(&'a str, &'a mut crate::custom_material::CustomMaterial),
    /// The streamed world's surfaces (stream_draw.rs).
    City(&'a mut crate::shaders::DrawSceneCity),
    /// Grass blades (grass_draw.rs): the lane binding only.
    Grass(&'a mut crate::shaders::DrawSceneGrass),
    /// Swaying trees and bushes (shaders/foliage.rs).
    Foliage(&'a mut crate::shaders::DrawSceneFoliageLit),
    /// Generated terrain tiles, their paint blended per pixel (shaders/splat.rs).
    Splat(&'a mut crate::shaders::DrawSceneSplat),
}

impl ModelDraw<'_> {
    pub(super) fn base(&mut self) -> &mut DrawSceneSkinned {
        match self {
            ModelDraw::Diffuse(d) => d,
            ModelDraw::Pbr(d) | ModelDraw::Traced(_, d, _) | ModelDraw::TracedInside(_, d, _) => &mut d.skinned,
            ModelDraw::Custom(_, d) => &mut d.draw.pbr.skinned,
            ModelDraw::City(d) => &mut d.pbr.skinned,
            ModelDraw::Grass(d) => &mut d.pbr.skinned,
            ModelDraw::Foliage(d) => &mut d.pbr.skinned,
            ModelDraw::Splat(d) => &mut d.pbr.skinned,
        }
    }

    /// The PBR shader and its game.material variant: both bind the eye and
    /// each layer's metallic-roughness.
    pub(super) fn is_pbr(&self) -> bool {
        !matches!(self, ModelDraw::Diffuse(_))
    }

    fn pbr(&mut self) -> Option<&mut DrawScenePbr> {
        match self {
            ModelDraw::Diffuse(_) => None,
            ModelDraw::Pbr(d) | ModelDraw::Traced(_, d, _) | ModelDraw::TracedInside(_, d, _) => Some(d),
            ModelDraw::Custom(_, d) => Some(&mut d.draw.pbr),
            ModelDraw::City(d) => Some(&mut d.pbr),
            ModelDraw::Grass(d) => Some(&mut d.pbr),
            ModelDraw::Foliage(d) => Some(&mut d.pbr),
            ModelDraw::Splat(d) => Some(&mut d.pbr),
        }
    }

    /// Add light a copy gives off to the layer's emission (the PBR lane's;
    /// the diffuse lane has none). Emission is a uniform, so a glowing copy
    /// draws as an item of its own.
    pub(super) fn add_emission(&mut self, cx: &Cx, e: Vec3f) {
        if let Some(d) = self.pbr() {
            let was = d.skinned.uniform_value(cx, live_id!(emissive));
            d.skinned.draw_vars.set_uniform(cx, live_id!(emissive), &[was[0] + e.x, was[1] + e.y, was[2] + e.z]);
        }
    }

    /// Light a signal lamp layer (a material with a lamp role) from the
    /// copy's vehicle signals: `set_material` bound the lamp fully lit, and
    /// this scales it to what the lamp shows now. Other layers keep theirs.
    pub(super) fn light_lamp(&mut self, cx: &Cx, m: &LayerMaterial, lamps: makepad_scene::light::LampSignals, lamp_level: f32) {
        let Some(surface) = m.surface.as_ref() else { return };
        let Some(role) = surface.definition.lamp else { return };
        if let Some(d) = self.pbr() {
            let gain = crate::material_surface::lamp_gain(role, lamps, lamp_level);
            let e = surface.definition.emissive;
            d.skinned.draw_vars.set_uniform(cx, live_id!(emissive), &[e[0] * gain, e[1] * gain, e[2] * gain]);
        }
    }

    /// Bind one layer's metallic-roughness. A no-op on the diffuse lane,
    /// which has no such lanes to bind — that is the whole reason the two
    /// shaders are siblings.
    ///
    /// The material values, the fur recipe and the morph source are the
    /// shader's UNIFORMS, not instance lanes: the vertex stage ran out of
    /// D3D11 input registers (`vs_5_0` allows 32), and a layer is exactly one
    /// draw item -- its geometry and its textures are bound in the same
    /// breath -- so a uniform states what they always were.
    pub(super) fn set_material(&mut self, cx: &Cx, m: &LayerMaterial) {
        let mut fur = Vec4f::default();
        self.base().fur_layer.x = 0.0;
        // Wind rides the morph lanes (morph_ctl.w = -1, draw_models sets it
        // after this call for foliage layers); every other draw sways nothing.
        if self.base().uniform_value(cx, live_id!(morph_ctl))[3] < 0.0 {
            self.base().draw_vars.set_uniform(cx, live_id!(morph_ctl), &[0.0, 0.0, 0.0, 0.0]);
        }
        self.base().tex_mag = vec2f(if m.mag_nearest { 1.0 } else { 0.0 }, 0.0);
        let msdf = m.surface.as_ref().and_then(|s| s.definition.msdf);
        let base = self.base();
        // Read the bound texture when it has an allocation; on the first
        // upload the shader obtains the same dimensions with texture.size().
        let size = base.draw_vars.texture_slots[0].as_ref().and_then(|t|t.allocated_size(cx)).unwrap_or((0, 0));
        let (fill, border, ctl, cells, ink_alpha) = if let Some(text) = msdf {
            base.tex_mag.x = if text.plate_cells.is_some() { 4.0 } else { 3.0 };
            (text.fill, text.border, [text.border_width, text.range, size.0 as f32, size.1 as f32], text.plate_cells.unwrap_or([0.0; 4]), m.surface.as_ref().unwrap().definition.base_alpha)
        } else { ([0.0; 4], [0.0; 4], [0.0; 4], [0.0; 4], 1.0) };
        base.draw_vars.set_uniform(cx, live_id!(msdf_fill), &fill);
        base.draw_vars.set_uniform(cx, live_id!(msdf_border), &border);
        base.draw_vars.set_uniform(cx, live_id!(msdf_ctl), &ctl);
        base.draw_vars.set_uniform(cx, live_id!(msdf_plate_cells), &cells);
        base.draw_vars.set_uniform(cx, live_id!(msdf_ink_alpha), &[ink_alpha]);
        let program_blend = match self {
            ModelDraw::Custom(_, material) => material.blend,
            _ => Blend::Opaque,
        };
        if let Some(d) = self.pbr() {
            let surface_on = if m.surface.is_some() { 1.0 } else { 0.0 };
            let (mut material_alpha, mut alpha_mode, mut alpha_cutoff) = (1.0f32, 0.0f32, 0.5f32);
            let (mut normal_scale, mut occlusion_strength) = (0.0f32, 0.0f32);
            let (mut emissive, mut double_sided, mut triplanar) = (vec3f(0.0, 0.0, 0.0), 0.0f32, 0.0f32);
            let mut crown = 0.0f32;
            d.skinned.draw_vars.options.alpha_blend=false;d.skinned.draw_vars.options.depth_write=true;
            d.skinned.draw_vars.options.cull_mode = CullMode::Back;
            if let Some(surface)=&m.surface {
                let definition=&surface.definition;
                fur = crate::material_surface::fur_params(definition.fur);
                material_alpha=if definition.msdf.is_some(){1.0}else{definition.base_alpha};alpha_mode=definition.alpha_mode as f32;alpha_cutoff=definition.alpha_cutoff;
                triplanar=definition.triplanar;
                crown=if definition.crown{1.0}else{0.0};
                // Race paint in the spare tex_mag lane (shaders.rs DrawSceneSkinned).
                d.skinned.tex_mag.y=definition.packed_shading();
                normal_scale=definition.normal_scale;occlusion_strength=definition.occlusion_strength;
                emissive=vec3f(definition.emissive[0],definition.emissive[1],definition.emissive[2]);double_sided=if definition.double_sided{1.0}else{0.0};
                d.skinned.draw_vars.options.alpha_blend=definition.alpha_mode==2;d.skinned.draw_vars.options.depth_write=definition.alpha_mode!=2;
                d.skinned.draw_vars.options.cull_mode = if definition.double_sided { CullMode::None } else { CullMode::Back };
            }
            // An opaque layer's texture alpha is not coverage: a program that
            // masks or blends over it starts from alpha 1, not from that data.
            let tex_alpha = if m.surface.as_ref().is_some_and(|s| s.definition.alpha_mode == 0) { 0.0 } else { 1.0 };
            let vars = &mut d.skinned.draw_vars;
            // An opaque layer leaves the program's mask or blending in effect.
            if alpha_mode == 0.0 {
                match program_blend {
                    Blend::Mask { cutoff } => {
                        alpha_mode = 1.0;
                        alpha_cutoff = cutoff;
                    }
                    Blend::Over => {
                        alpha_mode = 2.0;
                        vars.options.alpha_blend = true;
                        vars.options.depth_write = false;
                    }
                    _ => {}
                }
            }
            vars.set_uniform(cx, live_id!(optics), &m.optics.optics);
            vars.set_uniform(cx, live_id!(retention), &m.optics.retention);
            vars.set_uniform(cx, live_id!(sheet), &m.optics.sheet);
            vars.set_uniform(cx, live_id!(weather_mat), &m.optics.weathering);
            vars.set_uniform(cx, live_id!(metallic), &[m.metallic]);
            vars.set_uniform(cx, live_id!(roughness), &[m.roughness]);
            vars.set_uniform(cx, live_id!(orm_on), &[if m.orm_on { 1.0 } else { 0.0 }]);
            vars.set_uniform(cx, live_id!(surface_on), &[surface_on]);
            vars.set_uniform(cx, live_id!(material_alpha), &[material_alpha]);
            vars.set_uniform(cx, live_id!(alpha_mode), &[alpha_mode]);
            vars.set_uniform(cx, live_id!(alpha_cutoff), &[alpha_cutoff]);
            vars.set_uniform(cx, live_id!(tex_alpha), &[tex_alpha]);
            vars.set_uniform(cx, live_id!(normal_scale), &[normal_scale]);
            vars.set_uniform(cx, live_id!(occlusion_strength), &[occlusion_strength]);
            vars.set_uniform(cx, live_id!(emissive), &[emissive.x, emissive.y, emissive.z]);
            vars.set_uniform(cx, live_id!(double_sided), &[double_sided]);
            vars.set_uniform(cx, live_id!(triplanar), &[triplanar]);
            // A crown layer keeps its normals and reads its vertex colour as
            // occlusion (shaders/foliage.rs); the other lanes have no `crown`.
            vars.set_uniform(cx, live_id!(crown), &[crown]);
            if let Some(id)=d.skinned.draw_vars.draw_shader_id {
                for (name,texture) in [(live_id!(normal_map),m.surface.as_ref().map(|s|&s.normal)),(live_id!(emissive_map),m.surface.as_ref().map(|s|&s.emissive))] {
                    if let Some(slot)=cx.draw_shaders[id.index].mapping.textures.iter().position(|t|t.id==name).filter(|slot|*slot<d.skinned.draw_vars.texture_slots.len()){d.skinned.draw_vars.set_texture(slot,texture.unwrap_or(&m.orm));}
                }
                // The occlusion rides the ORM's red, so this slot holds the
                // frame's cookie atlas (clustered.rs binds it with the lane),
                // or a stand-in's depth atlas (shaders/impostor.rs); the ORM
                // only stands in while no atlas is bound yet.
                if let Some(slot)=cx.draw_shaders[id.index].mapping.textures.iter().position(|t|t.id==live_id!(cookie_atlas)).filter(|slot|*slot<d.skinned.draw_vars.texture_slots.len()){
                    match m.surface.as_ref().filter(|s|s.definition.impostor>0.0) {
                        Some(s)=>d.skinned.draw_vars.set_texture(slot,&s.occlusion),
                        None=>if d.skinned.draw_vars.texture_slots[slot].is_none(){d.skinned.draw_vars.set_texture(slot,&m.orm);}
                    }
                }
            }

            // Derived materials follow the shared lighting texture set.
            // Resolve their own binding by name, not a fragile slot number.
            if let Some(id) = d.skinned.draw_vars.draw_shader_id {
                // A shader past the draw-call slot budget degrades (the map
                // stays unbound) instead of panicking the whole scene draw.
                if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == live_id!(orm_map)).filter(|slot| *slot < d.skinned.draw_vars.texture_slots.len()) {
                    d.skinned.draw_vars.set_texture(slot, &m.orm);
                }
            }
        }
        // One recipe per layer: only the shell FRACTION differs between the
        // instances a layer emits, and that stays on the instance stream.
        self.base().draw_vars.set_uniform(cx, live_id!(fur), &[fur.x, fur.y, fur.z, fur.w]);
        // A hooked program's own pictures and the layer's paint terms, which it
        // composes over the layer's plain maps (custom_material.rs SceneLayerPaint).
        if let ModelDraw::Custom(_, d) = &mut *self {
            let vars = &mut d.draw.pbr.skinned.draw_vars;
            if let (Some(id), Some(pictures)) = (vars.draw_shader_id, &d.pictures) {
                if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == live_id!(emissive_map)).filter(|slot| *slot < vars.texture_slots.len()) {
                    vars.set_texture(slot, pictures);
                }
            }
            let paint = m.surface.as_ref().and_then(|s| s.splat.as_ref());
            let hex = paint.map_or(0.0, |p| p.stochastic[0][0]);
            vars.set_uniform(cx, live_id!(layer_on), &[if paint.is_some() { 1.0 } else { 0.0 }, hex, 0.0, 0.0]);
            if let Some(p) = paint {
                vars.set_uniform(cx, live_id!(layer_surface), &p.surface[0]);
                vars.set_uniform(cx, live_id!(layer_macro), &p.macro_variation[0]);
            }
        }
        // A terrain tile's paint: the layer arrays, the weight map (on the
        // cookie atlas slot: the lane reads no cookie) and the per-layer
        // terms. Slot 0 (the albedo array) is bound per draw by the lane.
        if let (ModelDraw::Splat(d), Some(p)) = (&mut *self, m.surface.as_ref().and_then(|s| s.splat.as_ref())) {
            let vars = &mut d.pbr.skinned.draw_vars;
            vars.set_uniform(cx, live_id!(occlusion_strength), &[0.0]);
            vars.set_uniform(cx, live_id!(splat_map), &p.map);
            vars.set_uniform(cx, live_id!(splat_size), &p.size);
            for (i, id) in [live_id!(splat_l0), live_id!(splat_l1), live_id!(splat_l2), live_id!(splat_l3), live_id!(splat_l4), live_id!(splat_l5), live_id!(splat_l6), live_id!(splat_l7)].into_iter().enumerate() {
                vars.set_uniform(cx, id, &p.params[i]);
            }
            // One uniform branch skips relief work for the entire draw.
            vars.set_uniform(cx, live_id!(splat_relief_on), &[if p.surface.iter().any(|p| p[0] > 0.0) { 1.0 } else { 0.0 }]);
            for (i, id) in [live_id!(splat_s0), live_id!(splat_s1), live_id!(splat_s2), live_id!(splat_s3), live_id!(splat_s4), live_id!(splat_s5), live_id!(splat_s6), live_id!(splat_s7)].into_iter().enumerate() {
                vars.set_uniform(cx, id, &p.surface[i]);
            }
            for (i, id) in [live_id!(splat_m0), live_id!(splat_m1), live_id!(splat_m2), live_id!(splat_m3), live_id!(splat_m4), live_id!(splat_m5), live_id!(splat_m6), live_id!(splat_m7)].into_iter().enumerate() {
                vars.set_uniform(cx, id, &p.macro_variation[i]);
            }
            vars.set_uniform(cx, live_id!(splat_hex_a), &p.stochastic[0]);
            vars.set_uniform(cx, live_id!(splat_hex_b), &p.stochastic[1]);
            // A worn road part's band (zero: none, the masks are skipped).
            vars.set_uniform(cx, live_id!(splat_band), &p.band[0]);
            vars.set_uniform(cx, live_id!(splat_band_map), &p.band[1]);
            vars.set_uniform(cx, live_id!(splat_wear), &p.band[2]);
            if let Some(id) = vars.draw_shader_id {
                for (name, texture) in [(live_id!(normal_map), &p.normal), (SPLAT_MAP_SLOT, &p.weights)] {
                    if let Some(slot) = cx.draw_shaders[id.index].mapping.textures.iter().position(|t| t.id == name).filter(|slot| *slot < vars.texture_slots.len()) {
                        vars.set_texture(slot, texture);
                    }
                }
            }
        }
    }

    pub(super) fn submit(&mut self, cx: &mut Cx3d, distance: f32, fur_budget: &mut usize) -> usize {
        self.submit_as(cx, distance, fur_budget, None)
    }

    /// `submit`, with the base layer drawn through `opaque` (the lane's
    /// no-discard variant, opaque.rs) when the caller knows it cuts no pixel.
    /// Fur shells always keep the stock shader: they discard by design.
    pub(super) fn submit_as(&mut self, cx: &mut Cx3d, distance: f32, fur_budget: &mut usize, opaque: Option<DrawShaderId>) -> usize {
        let draw = self.base();
        if !draw.draw_vars.can_instance() { return 0; }
        let triangles = draw.draw_vars.geometry_id.map_or(0, |id| cx.cx.geometries[id].indices.len() / 3);
        let fur_length = draw.uniform_value(cx.cx, live_id!(fur))[0];
        let shells = crate::material_surface::fur_shell_count(fur_length, &draw.transform, distance, triangles, fur_budget);
        let stock = draw.draw_vars.draw_shader_id;
        for layer in 0..=shells {
            draw.fur_layer.x = layer as f32 / shells.max(1) as f32;
            draw.draw_vars.draw_shader_id = if layer == 0 { opaque.or(stock) } else { stock };
            let area = cx.add_instance(&mut draw.draw_vars);
            draw.draw_vars.area = cx.update_area_refs(draw.draw_vars.area, area);
        }
        draw.draw_vars.draw_shader_id = stock;
        draw.fur_layer.x = 0.0;
        shells * triangles
    }
}
