//! The game draw shaders, moved verbatim from gamemaker's game_view.rs.
//! The composite into the host pane (DrawSceneTexture) is makepad-render-graph's; the
//! cube/alpha/sky/terrain family renders the world itself.

use makepad_draw::*;

mod mixins;
pub(crate) mod weathering;
mod brdf;
#[cfg(test)]
mod brdf_tests;
mod csm;
mod cube;
mod effects;
mod sky_dome;
mod skinned;
mod pbr;
mod traced;
mod traced_volume;
mod city;
mod grass;
mod foliage;
mod splat;
mod impostor;
mod skinned_gpu;
mod world;
pub(crate) mod water;
mod lm_depth;
mod lm_gather;
mod lm_encode;

/// Every scene shader block, in the order the single block used to declare
/// them (later blocks spread earlier `mod.draw` objects): `script_mod` runs
/// them all, `crate::script_mod_steps` one at a time.
pub(crate) const SCRIPT_MOD_STEPS: &[crate::ScriptModStep] = &[
    ("shaders: mixins", mixins::script_mod),
    ("shaders: weathering", weathering::script_mod),
    ("shaders: brdf", brdf::script_mod),
    ("shaders: csm", csm::script_mod),
    ("shaders: cube", cube::script_mod),
    ("shaders: effects", effects::script_mod),
    ("shaders: sky_dome", sky_dome::script_mod),
    ("shaders: skinned", skinned::script_mod),
    ("shaders: pbr", pbr::script_mod),
    // Both traced and skinned shaders use render-material's named IBL lookups.
    ("shaders: material builtins", material_builtins),
    ("shaders: traced", traced::script_mod),
    ("shaders: traced volume", traced_volume::script_mod),
    ("shaders: city", city::script_mod),
    ("shaders: grass", grass::script_mod),
    ("shaders: foliage", foliage::script_mod),
    ("shaders: splat", splat::script_mod),
    ("shaders: impostor", impostor::script_mod),
    ("shaders: skinned_gpu", skinned_gpu::script_mod),
    ("shaders: world", world::script_mod),
    // The planar mirror's sampling, which the water and the reflections' apply spread.
    ("shaders: planar mirror", crate::planar_mirror::script_mod),
    ("shaders: scene captures", crate::scene_captures::script_mod),
    ("shaders: water", water::script_mod),
    ("shaders: lm_depth", lm_depth::script_mod),
    ("shaders: lm_gather", lm_gather::script_mod),
    ("shaders: lm_encode", lm_encode::script_mod),
];

fn material_builtins(vm: &mut ScriptVm) -> ScriptValue {
    makepad_render_material::builtin::register(vm);
    NIL
}

/// Register every scene shader block (`SCRIPT_MOD_STEPS`).
pub fn script_mod(vm: &mut ScriptVm) -> ScriptValue {
    for (_, step) in SCRIPT_MOD_STEPS {
        step(vm);
    }
    NIL
}

/// The concatenated shader source, for the tests that pin shader text.
#[cfg(test)]
pub(crate) const SHADER_SOURCE: &str = concat!(
    include_str!("shaders/mixins.rs"),
    include_str!("shaders/weathering.rs"),
    include_str!("shaders/brdf.rs"),
    include_str!("shaders/csm.rs"),
    include_str!("shaders/cube.rs"),
    include_str!("shaders/effects.rs"),
    include_str!("shaders/sky_dome.rs"),
    include_str!("shaders/skinned.rs"),
    include_str!("shaders/pbr.rs"),
    include_str!("shaders/skinned_gpu.rs"),
    include_str!("shaders/world.rs"),
    include_str!("shaders/water.rs"),
    include_str!("shaders/lm_depth.rs"),
    include_str!("shaders/lm_gather.rs"),
    include_str!("shaders/lm_encode.rs"),
);

/// DrawCube + per-instance emission (`glow`) and per-instance fog density.
///
/// Instance-field rule: only #[live] instance fields after the deref chain —
/// `DrawVars::as_slice` reads them contiguously. The sun terms and fog colour
/// are deliberately NOT here: they are shader uniforms (see the script block
/// above) set once per frame through [`crate::sun::SunLight::write_uniforms`],
/// which keeps 48 bytes of identical data out of every instance.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneCube {
    #[deref]
    pub cube: DrawCube,
    #[live(0.0)]
    pub glow: f32,
    #[live(0.0)]
    pub fog_density: f32,
    /// x = hue degrees, y = saturation, z = value, w reserved.
    #[live(vec4(0.0, 1.0, 1.0, 0.0))]
    pub color_adjust_ctl: Vec4f,
}

/// Alpha-blended variant: water, sensor ghosts, blob shadows.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneAlpha {
    #[deref]
    pub cube: DrawSceneCube,
}

/// One firework shell. Every field is an instance: the GPU derives all
/// `SPARKS_PER_SHELL` sparks from these numbers alone.
///
/// Packed into `vec4`s ON PURPOSE. A `Vec3f` instance is tightly packed on the
/// Rust side but a `vec3` obeys 16-byte alignment in the shader ABI, so the
/// three floats are read back misaligned and every field after them shifts —
/// which presents as the whole burst rendering at the world origin, on the
/// ground, instead of where it was placed. The other shaders here get away
/// with `Vec3f` because theirs are declared `uniform`, not instance.
///
/// Four floats at a time is the shape the hardware wants anyway; the packing
/// costs nothing and removes the class of bug entirely.
///
/// # Why this derefs DrawVars and not DrawCube
///
/// It used to deref `DrawCube`, and every instance field read back garbage —
/// the burst rendered at the world origin and the spark size ignored whatever
/// Rust wrote. Encoding the instance values as colour on a fixed clip-space
/// quad settled it: the decoded numbers CHANGED WHEN THE CAMERA ROTATED.
/// Instance data cannot depend on the view, so the shader was reading view
/// memory — the fields were bound at the wrong offsets, not merely wrong.
///
/// Inheriting `DrawCube` brings its own instance fields along, and appending
/// more after them puts these at offsets the script-side layout does not
/// account for. `DrawSceneShadow` — the one shader here that instances
/// correctly — derefs `DrawVars` and declares its uniform buffers, vertex
/// buffer and varyings explicitly, so its instance fields are the only ones
/// and the layout is unambiguous. This now follows that pattern.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneFirework {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz = burst point, w = seconds since the burst (negative = climbing).
    #[live(vec4(0.0, 30.0, 0.0, 0.0))]
    pub origin_age: Vec4f,
    /// xyz = launch point, w = spark lifetime.
    #[live(vec4(0.0, 0.0, 0.0, 2.0))]
    pub launch_life: Vec4f,
    /// x = spark speed, y = seed, z = spark size, w unused.
    #[live(vec4(12.0, 0.0, 0.6, 0.0))]
    pub params: Vec4f,
    #[live(vec4(1.0, 0.8, 0.4, 1.0))]
    pub color: Vec4f,
    #[live(vec4(1.0, 0.3, 0.1, 1.0))]
    pub color_tail: Vec4f,
}

/// Sky dome, authored-gradient mode: scripts that set their own sky
/// colours keep this four-colour dome. Default-sky worlds draw
/// [`DrawSceneSkyAnalytic`] instead (the split is deliberate — one combined
/// pixel fn sat exactly at a script-shader capacity limit).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSky {
    #[deref]
    pub cube: DrawCube,
    #[live(vec3(0.32, 0.58, 0.9))]
    pub sky_top: Vec3f,
    #[live(vec3(0.75, 0.87, 0.96))]
    pub sky_horizon: Vec3f,
    #[live(vec3(0.68, 0.75, 0.66))]
    pub sky_ground: Vec3f,
    #[live(vec3(0.3, 0.4, 0.3))]
    pub sky_bottom: Vec3f,
}

/// Sky dome, analytic mode: the Preetham daylight model whose
/// sun-dependent halves arrive from [`crate::sky`], plus the setting sun
/// disc and the rotating night star dome. Drawn for worlds that keep the
/// DEFAULT sky colours; authored gradients use [`DrawSceneSky`].
///
/// The Perez terms, the zenith, the two suns, the star rotation and the
/// shared-model lanes are uniforms declared in the script block
/// (`shaders/sky_dome.rs`): one dome draws per view, and on its instance
/// stream they made a 99-float (396-byte) record, past WebGL2's 255-byte
/// attribute stride, so the browser read the record from the instance data
/// texture and gave its slab a mirror upload. The record is the cube's.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSkyAnalytic {
    #[deref]
    pub cube: DrawCube,
}

/// A map's own sky surfaces, shaded by view direction
/// ([`crate::model::SkyPart`]). Packed model vertex stream, no lighting.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSkyMap {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(1.0)]
    pub depth_clip: f32,
    /// TRUE world camera position (w unused). The ray each fragment samples
    /// by is `world_position - eye`, so this must be the physical camera,
    /// not a stage-transformed one.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub eye: Vec4f,
    /// x = projection code ([`crate::model::SkyProjection::code`]),
    /// y = horizontal repeats per 360 degrees, z = layer-0 scroll offset,
    /// w = layer-1 scroll offset (both in texture units).
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub sky_p: Vec4f,
    /// x = vertical span as a fraction of a half turn (Doom's sky stretch),
    /// y = second-layer alpha gain, zw spare.
    #[live(vec4(0.5, 1.0, 0.0, 0.0))]
    pub sky_q: Vec4f,
    /// Flat multiplier on the sampled colour. 1.0 is the image as authored,
    /// which is what "unlit, full brightness" means.
    #[live(1.0)]
    pub brightness: f32,
}

/// Skinned character mesh (PbrVertex layout, uv in ny_nz_uv.zw, textured).
///
/// The instance payload below is deliberately short. D3D11's `vs_5_0` accepts
/// 32 vertex inputs and no more, two of them the system values, and this
/// family spends two more on its geometry, so everything that is CONSTANT
/// across one draw item -- the sun, the fog, the debug switches, the fur
/// recipe and morph source, the layer's material and detail lanes -- is a
/// uniform declared in the script block (`shaders/skinned.rs`,
/// `shaders/pbr.rs`) instead. What is left here is what genuinely differs
/// between two instances that share geometry and textures; a uniform
/// difference opens a new draw item, so moving any of it off the stream
/// would silently split batches or hand one instance another's value.
///
/// The morph weight lanes (`morph_weights0..7`, shared with foliage wind and
/// the grass field) are uniforms too. On the stream they took the record to
/// 17 vec4s, past WebGL2's 16 attributes and 255-byte stride, and every
/// vertex of every model then read its whole record from the instance data
/// texture. A morphing copy with its own weights draws as its own item;
/// wind and the grass field are the same for every copy of a layer.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSkinned {
    #[deref]
    pub draw_vars: DrawVars,
    // Keep this base's instance payload a multiple of eight bytes so
    // derived material fields follow it without Rust tail padding.
    #[live(vec2(0.0,0.0))] pub fur_layer: Vec2f,
    #[live]
    pub transform: Mat4f,
    /// Per-character wash over the vertex tint. One rig serves a whole village,
    /// so without this every passer-by is the same knight in the same colours —
    /// the identical-clones failure the prop variety work just fixed. Costs one
    /// vec4 on an instance stream that carries a handful of characters, and one
    /// multiply in the vertex stage.
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub tint: Vec4f,
    /// x = hue degrees, y = saturation, z = value, w reserved.
    #[live(vec4(0.0, 1.0, 1.0, 0.0))]
    pub color_adjust_ctl: Vec4f,
    /// This instance's window into the baked light atlas (offset uv, scale
    /// uv). Zero scale = no lightmap: full analytic sun, no lamp light —
    /// dynamics and unbaked models render exactly as before.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub lm_rect: Vec4f,
    /// Dynamic-light gate: 1.0 for dynamic instances (sum every light slot),
    /// 0.0 for statics (sum only the transient prefix — their lamp light is
    /// already baked into the atlas, and statics and dynamics of one model
    /// share a draw item, so this must ride the instance stream).
    #[live(0.0)]
    pub dl_apply: f32,
    /// Ground height under a DYNAMIC instance: the baked-shadow sample is
    /// projected along the sun ray down to this plane. Unused by statics.
    #[live(0.0)]
    pub ground_y: f32,
    /// Depth-tie breaker for coplanar stacked statics. The vertex stage
    /// scales the view-space position by (1 - depth_bias), which the
    /// perspective divide cancels — the on-screen image is EXACTLY the
    /// flush geometry, only the depth-buffer value moves toward the
    /// camera. Placement order feeds it (renderer: depth_order * 1e-3),
    /// so a prop resting on a floor plate wins the z-tie against it
    /// deterministically instead of being physically lifted off it.
    #[live(0.0)]
    pub depth_bias: f32,
    /// 1 = vertex COLOR_0 is baked lighting (do not multiply the sun).
    #[live(0.0)]
    pub prelit: f32,
    /// x = 1: the base-colour texture's glTF sampler asks for NEAREST
    /// magnification, so a texel larger than a pixel draws as a hard square
    /// (the classic games' look); minified texels stay filtered.
    /// x = 3: MSDF text; x = 4: MSDF text with per-copy plate digits.
    /// Set per draw from the layer's material; 0 draws exactly as before.
    /// y = the PBR lane's shading terms (`makepadShading`), packed as
    /// rim * 255 * 65536 + clearcoat * 255 * 256 + flake * 255 (0 = plain;
    /// `MaterialSurface::packed_shading`).
    #[live(vec2(0.0, 0.0))]
    pub tex_mag: Vec2f,
}

impl DrawSceneSkinned {
    /// Up to four lanes of one of this draw's uniforms as last written (the
    /// declared default before that); zeros for a uniform its shader lacks.
    /// The values that left the instance stream are read back through this.
    pub fn uniform_value(&self, cx: &Cx, id: LiveId) -> [f32; 4] {
        let mut out = [0.0; 4];
        if let Some((offset, slots)) = self.draw_vars.uniform_range(cx, id) {
            for (lane, value) in out.iter_mut().enumerate().take(slots) {
                *value = self.draw_vars.dyn_uniforms.get(offset + lane).copied().unwrap_or(0.0);
            }
        }
        out
    }

    /// Writes the morph weight lanes `0..lanes.len()`: four targets' weights
    /// each, or the wind and grass-field values that share them.
    pub fn set_morph_lanes(&mut self, cx: &Cx, lanes: &[[f32; 4]]) {
        let ids = [
            live_id!(morph_weights0), live_id!(morph_weights1), live_id!(morph_weights2), live_id!(morph_weights3),
            live_id!(morph_weights4), live_id!(morph_weights5), live_id!(morph_weights6), live_id!(morph_weights7),
        ];
        for (id, lane) in ids.into_iter().zip(lanes) {
            self.draw_vars.set_uniform(cx, id, lane);
        }
    }

    /// [`Self::set_morph_lanes`] with all 32 target weights.
    pub fn set_morph_weights(&mut self, cx: &Cx, weights: &[f32; 32]) {
        let lanes: [[f32; 4]; 8] = std::array::from_fn(|i| [weights[i * 4], weights[i * 4 + 1], weights[i * 4 + 2], weights[i * 4 + 3]]);
        self.set_morph_lanes(cx, &lanes);
    }
}

/// [`DrawSceneSkinned`] plus a Cook-Torrance specular lobe, for static props
/// whose glTF material carries real shininess
/// ([`crate::model::PbrMaterial::is_shiny`]).
///
/// The deref chain is what makes the two lanes one code path: everything the
/// renderer sets on a model draw — transform, lightmap window, dynamic-light
/// gate, sun terms — is set through the inherited [`DrawSceneSkinned`], and
/// the material values the lobe adds are uniforms in its script block
/// (`shaders/pbr.rs`). Nothing is appended to the instance stream here: the
/// base already fills most of what `vs_5_0` allows a vertex stage, and every
/// material value is fixed for the one layer a draw item covers.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawScenePbr {
    #[deref]
    pub skinned: DrawSceneSkinned,
}

// DrawVars reads inherited instance fields as one contiguous float slice.
// Tail padding in the base would shift any field a lane appended after it
// (AO became red emission once). No lane built on it appends one now: what
// they add is uniforms.
const _: () = {
    let end = std::mem::offset_of!(DrawSceneSkinned, tex_mag) + std::mem::size_of::<Vec2f>();
    assert!(std::mem::size_of::<DrawSceneSkinned>() == end);
    assert!(std::mem::size_of::<DrawScenePbr>() == end);
    assert!(std::mem::size_of::<DrawSceneCity>() == end);
};

/// The streamed world's surface shader (`renderer/stream_draw.rs`):
/// [`DrawScenePbr`]'s lighting with the city's materials — curtain-wall and
/// window glass with a sky-and-skyline reflection and a room behind each
/// pane, clear-coated paint, emissive lamps, and the lit-window hours. A
/// layer's `metallic` slot carries its [`crate::stream::StreamSurface`]
/// code; the ORM map's channels are read per that kind.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneCity {
    #[deref]
    pub pbr: DrawScenePbr,
}

/// GPU grass blades (`crate::grass`): DrawScenePbr's lane with its own
/// vertex stage (blades placed on the grass field) and pixel. One instance
/// per patch. The blades never morph, so the field (the same for every
/// patch) rides the morph weight uniforms, see `renderer/grass_draw.rs` for
/// the layout; the patch itself is the one lane this adds to the stream.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneGrass {
    #[deref]
    pub pbr: DrawScenePbr,
    /// This patch's corner (x, z) and its side in metres (w).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub grass_patch: Vec4f,
}

/// The swaying-foliage lane (`shaders/foliage.rs`): DrawScenePbr's vertex
/// stage and binding with a pixel made for leaves. No instance lanes of its
/// own (the PBR stream is at the vertex-attribute limit).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneFoliageLit {
    #[deref]
    pub pbr: DrawScenePbr,
}

/// A generated terrain tile's paint lane (`shaders/splat.rs`): DrawScenePbr's
/// vertex stage, binding and lighting with a pixel that blends the tile's
/// layers. No instance lanes of its own.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSplat {
    #[deref]
    pub pbr: DrawScenePbr,
}

/// A model's far stand-in (`shaders/impostor.rs`, `crate::impostor`): the
/// foliage lane's layout (the lane switches only the shader id for the
/// stand-in layer) with a vertex stage that turns one quad toward the camera
/// and a pixel that blends the three nearest baked views.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneImpostor {
    #[deref]
    pub pbr: DrawScenePbr,
}

/// Camera-space held-model shader: per-pixel PBR (normal map, metallic-
/// roughness, sun lobe, sky reflection) without any world-lighting state.
/// The transform and the layer material are the instance lanes; daylight is
/// uniform per view.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneViewModel {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec3(0.35, 0.8, 0.45))]
    pub light_dir: Vec3f,
    #[live(vec3(0.72, 0.72, 0.72))]
    pub sun_color: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_sky: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_ground: Vec3f,
    /// 1 in the HDR lane: texels and vertex colours are sRGB-encoded and
    /// must be linearised like every world shader does (`to_scene`), or
    /// the held model renders washed out next to the world.
    #[live(0.0)]
    pub lin: f32,
    /// Sun reaching the camera (0 in shadow): the held model has no shadow
    /// map, so the host tells it whether the eye stands in shade.
    #[live(1.0)]
    pub sun_vis: f32,
    /// The horizon radiance the sky reflection fades to (the world's fog).
    #[live(vec3(0.6, 0.65, 0.7))]
    pub fog_color: Vec3f,
    /// Per layer: the glTF metallic/roughness factors (x the ORM map when
    /// `orm_on`), normal-map strength (0 = none), mask cutout, emission.
    #[live(0.0)]
    pub metallic: f32,
    #[live(1.0)]
    pub roughness: f32,
    #[live(0.0)]
    pub orm_on: f32,
    #[live(0.0)]
    pub normal_scale: f32,
    #[live(0.0)]
    pub alpha_mode: f32,
    #[live(0.5)]
    pub alpha_cutoff: f32,
    #[live(vec3(0.0, 0.0, 0.0))]
    pub emissive: Vec3f,
}

/// Old-school lamp lens flare: one additive billboard per visible light.
/// Instance fields are vec4-packed for the same shader-ABI reason as
/// [`DrawSceneFirework`] (a vec3 instance reads back misaligned).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneFlare {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz = world position of the glow, w = billboard size in world units.
    #[live(vec4(0.0, 0.0, 0.0, 1.0))]
    pub flare_pos: Vec4f,
    /// rgb = glow colour, w = intensity multiplier.
    #[live(vec4(1.0, 0.9, 0.6, 1.0))]
    pub flare_col: Vec4f,
}

/// Surface-aligned procedural bullet-hole plane. Both instance payloads are
/// vec4-packed to keep the shader ABI aligned.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneDecal {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz = lifted world centre, w = full diameter.
    #[live(vec4(0.0, 0.0, 0.0, 0.08))]
    pub decal_pos: Vec4f,
    /// xyz = surface normal, w = in-plane rotation.
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub decal_normal: Vec4f,
    /// rgb = energy tint, w = procedural family (bullet/scorch/energy).
    #[live(vec4(0.105, 0.075, 0.045, 0.0))]
    pub decal_color: Vec4f,
}

/// In-world video screen: one upright textured quad, texture updated per
/// frame by the host. Instance fields are vec4-packed for the same
/// shader-ABI reason as [`DrawSceneFlare`].
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneScreen {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// xyz = world position of the screen centre, w = yaw in radians
    /// (yaw == camera orbit yaw faces that camera squarely).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub screen_pos: Vec4f,
    /// x = width, y = height in world units; zw may carry source sheet size.
    /// A NEGATIVE `w` asks for a floor-aligned card and a NEGATIVE `z` for a
    /// ground-anchored, depth-flattened billboard (see the vertex shader).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub screen_size: Vec4f,
    /// 1 = alpha-cut-out sprite artwork (transparent pixels discard), 0 = an
    /// opaque screen. Sprite billboards are cut-outs by nature; a video
    /// frame is not, and must never depend on what its decoder wrote into
    /// the alpha byte.
    #[live(0.0)]
    pub cutout: f32,
    /// 1 = exact level-0 nearest sampling for pixel-art sheets, 0 = ordinary
    /// smooth sampling for the in-world video lane sharing this shader.
    #[live(0.0)]
    pub pixelated: f32,
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub tint: Vec4f,
    /// x = hue degrees, y = saturation, z = value, w reserved.
    #[live(vec4(0.0, 1.0, 1.0, 0.0))]
    pub color_adjust_ctl: Vec4f,
    /// Sub-rectangle of the texture this quad shows, `(u0, v0, u1, v1)`.
    /// A packed sprite sheet is ONE texture with many windows into it, which
    /// is what keeps a level's actor set at a dozen textures instead of five
    /// hundred. `u0 > u1` draws the X-mirrored pair the source stores once.
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub uv_rect: Vec4f,
}

/// GPU-skinned character mesh: rest geometry + joint-palette texture.
///
/// A sibling of [`DrawSceneSkinned`] (the DrawSceneFoliage pattern): props keep
/// the cheap fetch-free path, characters opt in to the palette blend. Field
/// order mirrors DrawSceneSkinned — every `#[live]` after the deref is an
/// instance field read contiguously by `DrawVars::as_slice`, and characters
/// of one rig batch into a single draw item, so the whole crowd's state
/// rides this stream. `joint_base` is the instance's first texel in the
/// frame's palette texture.
///
/// "The whole crowd's state" is the point and also the limit: `vs_5_0` gives
/// a vertex stage 32 inputs, and the sun, the fog and the per-part material
/// lanes took it past that, so the shader did not compile on D3D11 and the
/// characters disappeared. Those values are uniforms in the script block
/// (`shaders/skinned_gpu.rs`). They are written per CALL (sun, fog, eye) or
/// per material PART, beside that part's own geometry and textures, so
/// nothing that varies between two batched characters left the stream.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneSkinnedGpu {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0,0.0,0.0,0.0))] pub fur: Vec4f,
    // Keep this base's instance payload a multiple of eight bytes so
    // derived material fields follow it without Rust tail padding.
    #[live(vec2(0.0,0.0))] pub fur_layer: Vec2f,
    #[live(vec4(0.0,0.0,0.0,0.0))] pub morph_ctl:Vec4f,
    #[live]
    pub transform: Mat4f,
    /// Per-character wash over the atlas colours (see DrawSceneSkinned::tint).
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub tint: Vec4f,
    /// x = hue degrees, y = saturation, z = value, w reserved.
    #[live(vec4(0.0, 1.0, 1.0, 0.0))]
    pub color_adjust_ctl: Vec4f,
    /// First texel of this character's palette in the joint texture.
    #[live(0.0)]
    pub joint_base: f32,
    /// First of this character's eight morph weight texels in the same
    /// texture (`Renderer::pack_skin_palettes`), -1 without a morph source.
    /// A weight per target on the stream took the record past WebGL2's 16
    /// attributes and 255-byte stride.
    #[live(-1.0)]
    pub morph_base: f32,
    /// Ground height under this character: the baked-shadow sample is
    /// projected along the sun ray down to this plane (OnChange only — the
    /// Realtime cascades need no ground plane).
    #[live(0.0)]
    pub ground_y: f32,
}

/// Generated foliage: vertex-coloured mesh with growth reveal and wind sway.
///
/// A sibling of [`DrawSceneSkinned`] rather than a mode inside it — the shared
/// shaders draw most of the world and must not carry wind ALU they never use.
/// Both animation weights ride in the packed vertex's existing alpha lane, so
/// opting in costs vertex instructions but zero extra vertex bytes.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneFoliage {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(vec3(0.35, 0.8, 0.45))]
    pub light_dir: Vec3f,
    #[live(vec3(0.75, 0.87, 0.96))]
    pub fog_color: Vec3f,
    #[live(0.0)]
    pub fog_density: f32,
    #[live(vec3(0.72, 0.72, 0.72))]
    pub sun_color: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_sky: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_ground: Vec3f,
    /// Reveal threshold in [0, 1]. 1 = fully grown; defaults so a plant that
    /// nobody animates is simply present.
    #[live(1.0)]
    pub growth: f32,
    /// Width of the smoothstep band that hides growth_t's 16-level
    /// quantisation and makes tips unfurl instead of popping.
    #[live(0.12)]
    pub growth_band: f32,
    #[live(vec3(1.0, 0.0, 0.0))]
    pub wind_dir: Vec3f,
    #[live(0.0)]
    pub wind_strength: f32,
    #[live(0.0)]
    pub wind_gust: f32,
    #[live(0.0)]
    pub wind_time: f32,
}

/// Silhouette shadow mesh: all casters' hulls in one geometry, one draw call.
/// Position and per-vertex alpha only — no lighting, no fog (a shadow lies on
/// ground that is already fogged; fogging it again mixes it toward the bright
/// horizon and a distant shadow comes out lighter than what it darkens).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneShadow {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// Global dimmer, so a device can soften shadows without a rebuild.
    #[live(1.0)]
    pub shadow_scale: f32,
    /// Debug overlay: magenta at boosted alpha (the host's shadow debug setting).
    #[live(0.0)]
    pub shadow_debug: f32,
}

/// SDF silhouette shadow — the dynamic shadow quad every character and
/// driven car draws, shaded in the pixel stage from the caster's baked
/// silhouette-SDF atlas (shadow_sdf.rs,
/// [`crate::shadow_sdf::SDF_CELL`]-square cells — the shader's cell math
/// hardcodes 32 to match). Instance fields are vec4-packed for the
/// shader-ABI reason documented on [`DrawSceneFirework`], and the layout is
/// asserted below.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneShadowSdf {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(1.0)]
    pub depth_clip: f32,
    /// Global dimmer, mirroring [`DrawSceneShadow::shadow_scale`].
    #[live(1.0)]
    pub shadow_scale: f32,
    /// Magenta debug overlay (the host's shadow debug setting).
    #[live(0.0)]
    pub shadow_debug: f32,
    /// xyz = quad anchor (y at the receiver), w = receiver lift.
    #[live(vec4(0.0, 0.0, 0.0, 0.012))]
    pub sdf_a: Vec4f,
    /// xy = the owning light's horizontal direction (unit, toward the
    /// light — the sprite's local +x axis in world), z = sprite scale
    /// (footprint x anchor compression), w = final alpha.
    #[live(vec4(1.0, 0.0, 1.0, 0.3))]
    pub sdf_b: Vec4f,
    /// x = relative yaw (character yaw - light azimuth, radians), y = gait
    /// phase 0..1, z = idle-to-walk blend, w = atlas pose rows.
    #[live(vec4(0.0, 0.0, 0.0, 1.0))]
    pub sdf_c: Vec4f,
    /// The atlas window in sprite units: xy = (min_along, min_across),
    /// zw = (size_along, size_across) — every cell shares it.
    #[live(vec4(-1.0, -1.0, 2.0, 2.0))]
    pub sdf_d: Vec4f,
    /// x = base edge half-width in encoded-d units, y = widening per sprite
    /// unit toward the shadow tip (contact hardening), zw unused.
    #[live(vec4(0.06, 0.05, 0.0, 0.0))]
    pub sdf_e: Vec4f,
}

/// The firework ABI lesson, enforced at compile time: everything after
/// `DrawVars` must be exactly the instance lanes the script shader reads —
/// 3 floats + 5 vec4s, contiguous. Any accidental field among them (a bool,
/// an Option, a #[rust]) shifts these offsets and corrupts the GPU instance
/// stream, which presents as shadows at garbage positions. (The struct's
/// total size is NOT asserted: DrawVars aligns to 8, so tail padding could
/// hide a stray trailing f32 — the offsets can't.)
const _: () = {
    let base = std::mem::size_of::<DrawVars>();
    assert!(std::mem::offset_of!(DrawSceneShadowSdf, depth_clip) == base);
    assert!(std::mem::offset_of!(DrawSceneShadowSdf, sdf_a) == base + 3 * 4);
    assert!(std::mem::offset_of!(DrawSceneShadowSdf, sdf_c) == base + 3 * 4 + 2 * 16);
    assert!(std::mem::offset_of!(DrawSceneShadowSdf, sdf_e) == base + 3 * 4 + 4 * 16);
};

/// The smooth terrain mesh (PbrVertex layout: per-vertex color).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneTerrain {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(vec3(0.35, 0.8, 0.45))]
    pub light_dir: Vec3f,
    #[live(vec3(0.75, 0.87, 0.96))]
    pub fog_color: Vec3f,
    #[live(0.0)]
    pub fog_density: f32,
    /// Sun terms, written every frame from one [`crate::sun::SunLight`].
    #[live(vec3(0.72, 0.72, 0.72))]
    pub sun_color: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_sky: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_ground: Vec3f,
    /// The terrain's window into the baked light atlas; zero = none.
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub lm_rect: Vec4f,
    /// World xz rect that window covers: (x0, z0, width, depth).
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub lm_world: Vec4f,
    /// 1.0 = show the baked light alone (`HostSettings::lm_debug`).
    #[live(0.0)]
    pub lm_debug: f32,
}

/// The water sheet (W1): a per-volume grid displaced in the vertex stage by
/// the sim's own wave sum. Wave coefficients ride as UNIFORMS (per draw
/// item, one per volume — a coefficient change starts a new item), so the
/// instance stream stays as small as the terrain's.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSceneWater {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(1.0)]
    pub depth_clip: f32,
    #[live(vec3(0.35, 0.8, 0.45))]
    pub light_dir: Vec3f,
    #[live(vec3(0.75, 0.87, 0.96))]
    pub fog_color: Vec3f,
    #[live(0.0)]
    pub fog_density: f32,
    /// Sun terms, written every frame from one [`crate::sun::SunLight`].
    #[live(vec3(0.72, 0.72, 0.72))]
    pub sun_color: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_sky: Vec3f,
    #[live(vec3(0.28, 0.28, 0.28))]
    pub sun_ground: Vec3f,
}

// ---------------------------------------------------------------------------
// GPU lightmap baker draw structs (gpu_lightmap.rs). Instance-field rule
// applies throughout: ONLY #[live] instance lanes after the DrawVars deref,
// vec4/mat4-packed (the DrawSceneFirework ABI lesson).
// ---------------------------------------------------------------------------

/// Rigid casters inside a sun or lamp tile. Each row is a world transform.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmRigidDepth {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
}

/// Static mask and directional card draws reuse the rigid transform rows.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmRigidDepthCutout {
    #[deref]
    pub depth: DrawLmRigidDepth,
}

/// Sun-view depth pass: geometry from a region's fitted ortho sun camera.
/// `sun_r*` are the camera rows: dot(row.xyz, world) + row.w = ndc x/y/z01.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepth {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub sun_rz: Vec4f,
    /// x = 1: flipped depth test (far map for the shadow-top plane).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub flip_a: Vec4f,
    /// (sx, sy, ox, oy) clip-space tile mapping: the cascade pass renders
    /// CSM_CASCADES tiles of one strip through this same shader; (1,1,0,0)
    /// = the whole target (every atlas pass).
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub tile_a: Vec4f,
    /// Signed stand-in fraction and clip-to-world-texel scale and offset.
    #[live]
    pub shadow_fade: Vec4f,
    /// The host's per-element lookup in the cascades: (map width, map height, texels per
    /// element, enable). See [`crate::Renderer::set_element_lookup`].
    #[live]
    pub elem_ctl: Vec4f,
}

/// A traced layer in a cascade, with the same projection, tile and depth window as
/// [`DrawLmSunDepth`]. The fitted z row points along the incoming light ray.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTracedSun {
    #[deref] pub draw_vars: DrawVars,
    #[live] pub transform: Mat4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))] pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))] pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))] pub sun_rz: Vec4f,
    #[live(vec4(1.0, 1.0, 0.0, 0.0))] pub tile_a: Vec4f,
    #[live] pub flip_a: Vec4f,
}

/// [`DrawLmSunDepth`] for cut-out casters (leaf cards, fences): the same
/// projection, plus the layer's base-colour alpha tested per fragment, so a
/// card casts its leaves and not its rectangle. Only cut-out layers draw
/// through it; every other caster keeps the discard-free-by-texture lane.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepthCutout {
    #[deref]
    pub depth: DrawLmSunDepth,
}

/// [`DrawLmSunDepthCutout`] for a far stand-in's quad (shaders/lm_depth.rs):
/// turned to the sun, cut by the baked view nearest to the sun's direction.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepthImpostor {
    #[deref]
    pub cutout: DrawLmSunDepthCutout,
}

/// [`DrawLmSunDepth`] for casters wholly inside their cascade's tile: the
/// same projection with no tile clip, so its pipeline has no `discard` and
/// keeps the GPU's hidden-surface removal.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepthInside {
    #[deref]
    pub depth: DrawLmSunDepth,
}

/// Lamp-view depth pass: six 90-degree faces tiled 3x2. `face_r*` are the
/// face view rows; `tile_a` = (sx, sy, ox, oy) clip-space tile mapping;
/// `lamp_range` = (near, far).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampDepth {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub face_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub face_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub face_rz: Vec4f,
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub tile_a: Vec4f,
    #[live(vec4(0.25, 8.0, 0.0, 0.0))]
    pub lamp_range: Vec4f,
}

/// [`DrawLmLampDepth`] with no face clip, for draws scissored to their
/// face's tile: its pipeline has no `discard`.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampDepthInside {
    #[deref]
    pub depth: DrawLmLampDepth,
}

/// [`DrawLmLampDepth`] for a masked caster: its alpha coverage and the face clip.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampDepthCutout {
    #[deref]
    pub depth: DrawLmLampDepth,
}

/// [`DrawLmSunDepthSkinned`] for a rig's masked part.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepthSkinnedCutout {
    #[deref]
    pub depth: DrawLmSunDepthSkinned,
}

/// Skinned sun-view depth pass (Realtime characters in the bake): the
/// DrawLmSunDepth projection over a rig's rest mesh, position-skinned
/// against the frame's joint-palette texture. `skin_a.x` = joint_base.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunDepthSkinned {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub sun_rz: Vec4f,
    /// x = 1: flipped depth test (far map for the shadow-top plane).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub flip_a: Vec4f,
    /// x = first palette texel of this caster (joint_base); yzw unused
    /// (vec4-packed per this block's instance-lane rule).
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub skin_a: Vec4f,
    /// (sx, sy, ox, oy) clip-space tile mapping — see [`DrawLmSunDepth`].
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub tile_a: Vec4f,
}

/// Sun gather over a mesh region's chart, at 4x. `target_a` maps chart uv
/// into the mask scratch; `sun_dir_p` = (sun dir, RAY_OFFSET); `params_a` =
/// (depth bias in z01 units, sun-up flag).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunGatherMesh {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub sun_rz: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub target_a: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.02))]
    pub sun_dir_p: Vec4f,
    #[live(vec4(0.001, 1.0, 0.0, 0.0))]
    pub params_a: Vec4f,
}

/// Sun gather over the ground heightfield. `quad_a` places the region quad
/// in the target; `ground_a` = world rect (x0, z0, sx, sz); `hf_a` =
/// (origin_x, origin_z, cell, n).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmSunGatherGround {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub sun_rz: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.02))]
    pub sun_dir_p: Vec4f,
    #[live(vec4(0.001, 1.0, 0.0, 0.0))]
    pub params_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub ground_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 2.0))]
    pub hf_a: Vec4f,
}

/// 3x3 despeckle vote. `src_a` = (inv_w, inv_h, area_w, area_h).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmDespeckle {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(1.0, 1.0, 1.0, 1.0))]
    pub src_a: Vec4f,
}

/// 4x -> 1x coverage downsample. `rect_a` = dest rect (x, y, w, h) texels.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmDownsample {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(1.0, 1.0, 0.0, 0.0))]
    pub src_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub rect_a: Vec4f,
}

/// Chamfer distance-transform pass. `rect_px` = region rect in atlas
/// texels; `misc_a` = (1/atlas_size, mode).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmChamfer {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub rect_px: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub misc_a: Vec4f,
}

/// Region-scoped hard zero of a persistent bake target. `quad_a` = the
/// region's padded rect in atlas uv, `fill_a` = the value every texel of it
/// becomes.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmZero {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub fill_a: Vec4f,
}

/// Lamp gather over a mesh region's chart at 1x. `lamp_a` = (pos, radius),
/// `lamp_b` = (color, spot), `lamp_c` = (dir, mode: 0 coverage / 1 lamp),
/// `lamp_d` = (near, far, bias, RAY_OFFSET).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampGatherMesh {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub target_a: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 8.0))]
    pub lamp_a: Vec4f,
    #[live(vec4(1.0, 1.0, 1.0, 0.0))]
    pub lamp_b: Vec4f,
    #[live(vec4(0.0, -1.0, 0.0, 1.0))]
    pub lamp_c: Vec4f,
    #[live(vec4(0.25, 8.0, 0.05, 0.02))]
    pub lamp_d: Vec4f,
}

/// Lamp gather over the ground heightfield at 1x.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampGatherGround {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub ground_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 2.0))]
    pub hf_a: Vec4f,
    #[live(vec4(0.0, 0.0, 0.0, 8.0))]
    pub lamp_a: Vec4f,
    #[live(vec4(1.0, 1.0, 1.0, 0.0))]
    pub lamp_b: Vec4f,
    #[live(vec4(0.0, -1.0, 0.0, 1.0))]
    pub lamp_c: Vec4f,
    #[live(vec4(0.25, 8.0, 0.05, 0.02))]
    pub lamp_d: Vec4f,
}

/// Lamp rim fill / smooth. `misc_a` = (1/atlas_size, mode 0|1 ring, 2 smooth).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmLampDilate {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub rect_px: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub misc_a: Vec4f,
}

/// Final atlas encode. `rect_px` = the EXPANDED rect in atlas texels.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmEncode {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub rect_px: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub misc_a: Vec4f,
}

/// Shadow-top plane conversion. `top_a` = (zr, sun_dir.y, base, range);
/// `params_a` = (sun_up, depth bias z01, RAY_OFFSET).
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmTop {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub sun_rx: Vec4f,
    #[live(vec4(0.0, 1.0, 0.0, 0.0))]
    pub sun_ry: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 0.0))]
    pub sun_rz: Vec4f,
    #[live(vec4(1.0, 1.0, 0.0, 8.0))]
    pub top_a: Vec4f,
    #[live(vec4(1.0, 0.001, 0.02, 0.0))]
    pub params_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub ground_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 2.0))]
    pub hf_a: Vec4f,
}

/// One ring of min-dilation of the shadow-top plane.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawLmTopDilate {
    #[deref]
    pub draw_vars: DrawVars,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub quad_a: Vec4f,
    #[live(vec4(0.0, 0.0, 1.0, 1.0))]
    pub rect_px: Vec4f,
    #[live(vec4(1.0, 0.0, 0.0, 0.0))]
    pub misc_a: Vec4f,
}

/// THE baked-shadow penumbra: the smoothstep window every material shader
/// decodes the light atlas's signed-distance A channel through (128 = the
/// silhouette edge; the encode keeps a ±4-texel band, so the window is a
/// pure runtime knob — no re-bake to change it). This pair reads ±2.4
/// texels of the band: on the village ground region (~11.4 texels/unit)
/// that is a ~42 cm penumbra, on model charts (32 texels/unit) ~15 cm —
/// the (0.33, 0.67) window before it measured 24 cm / 8 cm and the user
/// still read the edges as hard. Widening the WINDOW is the whole lever
/// while it stays inside the encoded ±4: the band itself only needs to
/// grow (encode + chamfer step count + this window's world math) if a
/// future look wants penumbras past ±4 texels. Both modes share the atlas
/// encode, so both get it.
///
/// The macro'd shader text cannot interpolate a Rust const, so the pair is
/// written INLINE at every sampler; the test below holds the sites in
/// lockstep with this constant — edit the constant, then the sites it
/// flags. DrawLmTop's lit gate (`lm_a >=`) rides the TOP edge: every texel
/// the window would darken at all must carry a blocker height.
pub const LM_SUN_SOFT: (f32, f32) = (0.2, 0.8);

/// Compile the same draw object with the WebGL2 instance layout used by the browser.
#[cfg(test)]
pub(crate) fn compile_scene_webgl2(vm: &mut ScriptVm, program: ScriptObject, name: &str)
    -> makepad_draw::makepad_platform::makepad_script::shader_compile::CompiledShader
{
    use makepad_draw::makepad_platform::makepad_script::{
        shader_backend::ShaderBackend, shader_compile::{compile_shader, ShaderCompileOptions},
    };
    let opts = ShaderCompileOptions::new(ShaderBackend::Glsl, false, false, true, false);
    let compiled = compile_shader(vm, program, &opts);
    let view = compiled.view();
    assert!(!view.has_errors, "{name} WebGL2: {}", view.error_report);
    assert!(!view.glsl_vertex.is_empty() && !view.glsl_fragment.is_empty(), "{name}: missing WebGL2 stages");
    for stage in [view.glsl_vertex, view.glsl_fragment] {
        let repacked = metal_repacked_uniforms(stage);
        assert!(repacked.is_empty(), "{name}: uniforms Metal lays out apart from std140: {repacked:?}");
    }
    compiled
}

/// The members of a program's own uniform blocks (`userUniforms`,
/// `liveUniforms`) that Metal cannot place where std140 does: a member inside
/// the sixteen bytes a three-component vector takes in Metal (std140 packs a
/// scalar into a vec3's last lane), or an array or matrix whose std140 stride
/// is not Metal's. ANGLE on Metal converts such a block at every draw
/// (web_gl.js `makepad_std140_metal_repacked` reads the same rule from the
/// linked program), so a scene shader declares a scalar before a vec3 or
/// beside other scalars, never straight after a vec3.
#[cfg(test)]
pub(crate) fn metal_repacked_uniforms(glsl: &str) -> Vec<String> {
    let mut misplaced = Vec::new();
    for block in ["userUniforms", "liveUniforms"] {
        let head = format!("layout(std140) uniform {block} {{");
        let Some(start) = glsl.find(&head) else { continue };
        let body = &glsl[start + head.len()..];
        let body = &body[..body.find("};").unwrap_or(body.len())];
        // The std140 offset of the next member, and where the previous one ends in Metal.
        let (mut offset, mut end, mut previous) = (0usize, 0usize, "");
        for decl in body.split(';').map(str::trim).filter(|decl| !decl.is_empty()) {
            let Some((ty, name)) = decl.rsplit_once(' ') else { continue };
            // An array is `T[n] name` or `T name[n]`.
            fn array(s: &str) -> Option<(&str, usize)> {
                s.split_once('[').map(|(s, n)| (s, n.trim_end_matches(']').parse::<usize>().unwrap_or(0)))
            }
            let (ty, name, count) = match (array(ty), array(name)) {
                (Some((ty, count)), _) => (ty, name, count),
                (_, Some((name, count))) => (ty, name, count),
                _ => (ty, name, 1),
            };
            let shape = match ty {
                "float" | "int" | "uint" => Some((1, 1)),
                "vec2" | "ivec2" | "uvec2" => Some((2, 1)),
                "vec3" | "ivec3" | "uvec3" => Some((3, 1)),
                "vec4" | "ivec4" | "uvec4" => Some((4, 1)),
                "mat2" => Some((2, 2)),
                "mat3" => Some((3, 3)),
                "mat4" => Some((4, 4)),
                _ => None,
            };
            let Some((rows, columns)) = shape else {
                misplaced.push(format!("{block}.{name}: {ty}"));
                continue;
            };
            let column = match rows { 1 => 4, 2 => 8, _ => 16 };
            let strided = count > 1 || columns > 1;
            let align = if strided { 16 } else { column };
            offset = offset.next_multiple_of(align);
            if offset < end.next_multiple_of(column) {
                misplaced.push(format!("{block}.{name} at {offset}, inside {previous}"));
            } else if strided && column != 16 {
                misplaced.push(format!("{block}.{name}: {ty} at a sixteen-byte stride"));
            }
            end = offset + column * columns * count;
            offset += if strided { 16 * columns * count } else { 4 * rows };
            previous = name;
        }
    }
    misplaced
}

#[cfg(test)]
pub(crate) fn check_scene_backends(vm: &mut ScriptVm, program: ScriptObject, name: &str) {
    inspect_scene_backends(vm, program, name, None);
}

#[cfg(test)]
pub(crate) fn inspect_scene_backends(vm: &mut ScriptVm, program: ScriptObject, name: &str, traced_ssr: Option<bool>) {
    inspect_draw_backends(vm, program, name, traced_ssr.map(TracedOutput::Scene));
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum TracedOutput {
    Scene(bool),
    SceneInside(bool),
    Sun,
}

#[cfg(test)]
pub(crate) fn inspect_draw_backends(vm: &mut ScriptVm, program: ScriptObject, name: &str, traced: Option<TracedOutput>) {
    use makepad_draw::makepad_platform::makepad_script::{
        shader_backend::ShaderBackend, shader_compile::{compile_shader, ShaderCompileOptions},
    };
    for (target, backend) in [
        ("Metal", ShaderBackend::Metal), ("HLSL", ShaderBackend::Hlsl),
        ("GL", ShaderBackend::Glsl), ("GLES", ShaderBackend::Glsl),
        ("SPIR-V", ShaderBackend::Glsl), ("WGSL", ShaderBackend::Wgsl),
    ] {
        let mut opts = ShaderCompileOptions::new(backend, false, matches!(target, "SPIR-V" | "WGSL"), false, false);
        opts.gles_complete = target == "GLES";
        opts.xr = target == "SPIR-V";
        let inside = matches!(traced, Some(TracedOutput::SceneInside(_)));
        opts.pick = matches!(traced, Some(TracedOutput::Scene(_) | TracedOutput::SceneInside(_))) && backend == ShaderBackend::Metal;
        let compiled = compile_shader(vm, program, &opts);
        let view = compiled.view();
        assert!(!view.has_errors, "{name} {target}: {}", view.error_report);
        if opts.xr {
            let result = view.spirv.expect("SPIR-V compiler output").view();
            assert!(result.error.is_none(), "{name} SPIR-V: {:?}", result.error);
            for stage in &result.stages {
                assert!(!stage.vertex.is_empty() && !stage.fragment.is_empty(), "{name}: incomplete SPIR-V program");
                if traced.is_some() {
                    use makepad_draw::makepad_platform::makepad_script::makepad_shader::spirv::*;
                    // Walk instructions after the five-word module header. An operand
                    // with the value of an opcode is not an instruction.
                    let mut words = &stage.fragment[5..];
                    let mode = if inside { EXEC_MODE_DEPTH_LESS } else { EXEC_MODE_DEPTH_GREATER };
                    let (mut replacing, mut depth_mode, mut kill) = (false, false, false);
                    let (mut volume, mut fetch) = (false, false);
                    let mut location_zero = Vec::new();
                    let (mut scratch, mut depth) = (None, None);
                    let (mut writes_scratch, mut writes_depth) = (false, false);
                    while let Some(&header) = words.first() {
                        let size = (header >> 16) as usize;
                        assert!(size > 0 && size <= words.len(), "{name}: invalid SPIR-V instruction length");
                        match (header & 0xffff, &words[1..size]) {
                            (OP_EXECUTION_MODE, [_, EXEC_MODE_DEPTH_REPLACING]) => replacing = true,
                            (OP_EXECUTION_MODE, [_, value]) if *value == mode => depth_mode = true,
                            (OP_KILL, []) => kill = true,
                            (OP_TYPE_IMAGE, [_, _, DIM_3D, _, 0, ..]) => volume = true,
                            (OP_IMAGE_FETCH, _) => fetch = true,
                            (OP_DECORATE, [id, DECO_LOCATION, 0]) => location_zero.push(*id),
                            (OP_DECORATE, [id, DECO_BUILT_IN, BUILTIN_FRAG_DEPTH]) => depth = Some(*id),
                            (OP_VARIABLE, [_, id, SC_OUTPUT, ..]) if location_zero.contains(id) => scratch = Some(*id),
                            (OP_STORE, [id, ..]) => {
                                writes_scratch |= scratch == Some(*id);
                                writes_depth |= depth == Some(*id);
                            }
                            _ => {}
                        }
                        words = &words[size..];
                    }
                    assert!(replacing && depth_mode && kill, "{name}: SPIR-V needs DepthReplacing, depth mode {mode} and OpKill");
                    if matches!(traced, Some(TracedOutput::Sun)) {
                        assert!(volume && fetch, "{name}: SPIR-V needs an integer fetch from the tile volume");
                        assert!(writes_depth && writes_scratch, "{name}: SPIR-V must store FragDepth and color 0");
                    }
                }
            }
        } else if backend == ShaderBackend::Glsl {
            assert!(!view.glsl_vertex.is_empty() && !view.glsl_fragment.is_empty(), "{name}: missing {target} stages");
        } else {
            assert!(!view.combined.is_empty(), "{name}: no {target} program");
        }
        if let Some(output) = traced.filter(|_| !opts.xr) {
            let (source, depth, discard) = match backend {
                ShaderBackend::Metal => (view.combined, if inside { "[[depth(less)]]" } else { "[[depth(greater)]]" }, "discard_fragment();"),
                ShaderBackend::Hlsl => (view.combined, if inside { "SV_DepthLessEqual" } else { "SV_DepthGreaterEqual" }, "discard;"),
                ShaderBackend::Glsl => (view.glsl_fragment, "gl_FragDepth =", "discard;"),
                ShaderBackend::Wgsl => (view.combined, "@builtin(frag_depth)", "discard;"),
                _ => unreachable!(),
            };
            let check = |source: &str| {
                assert!(source.contains(depth), "{name} {target}: missing {depth}");
                let body = lowered_fn_body(source, "fragment").expect("traced fragment entry");
                let (face, hit) = body.split_once(if inside { "io_traced_hit_interval(" } else { "io_traced_hit(" })
                    .expect("entry calls the hit hook");
                let reject = match output {
                    TracedOutput::Scene(_) | TracedOutput::SceneInside(_) => {
                        let (before_planes, ray) = face.split_once("io_trace_model_plane(").expect("scene pulls back the pixel planes");
                        let (before_ndc, _) = before_planes.split_once("io_trace_ndc(").expect("scene ray starts at the fragment pixel");
                        if inside {
                            assert_eq!(face.matches("io_trace_model_plane(").count(), 2, "{name} {target}: only the pixel planes are built in the fragment");
                            assert_eq!(ray.matches("io_trace_slab(").count(), 3, "{name} {target}: near point slab test");
                            let vertex_source = if backend == ShaderBackend::Glsl { view.glsl_vertex } else { source };
                            let vertex = lowered_fn_body(vertex_source, "vertex").expect("Inside vertex");
                            let (plane, cull) = vertex.split_once("io_trace_inside_cull_box(").expect("tile cull");
                            let (culled, live) = cull.split_once("return;").expect("culled vertex exits");
                            let (side_cull, _) = live.split_once("io_trace_model_eye(").expect("surviving tile builds the eye");
                            let position = if backend == ShaderBackend::Wgsl { "(2.0f, 2.0f, 2.0f, 1.0f)" } else { "(2.0, 2.0, 2.0, 1.0)" };
                            assert!(plane.contains("io_trace_model_plane(") && culled.contains("vtx_pos =") && culled.contains(position)
                                && side_cull.contains("vtx_pos =") && side_cull.contains(position) && side_cull.contains("return;"),
                                "{name} {target}: reject outside tiles before building the eye");
                            assert_eq!(side_cull.matches("io_trace_inside_outside_plane(").count(), 4, "{name} {target}: four frustum sides");
                        } else { assert!(ray.contains("io_trace_face_point("), "{name} {target}: march starts on the pixel ray's entry plane"); }
                        before_ndc.split_once("io_trace_raster_plane(").expect("raster selects the box plane before the ray build").1
                    }
                    TracedOutput::Sun => face.split_once("io_trace_entry_face(").expect("Sun checks its entry face").1,
                };
                let (_, after_face) = reject.split_once(discard).unwrap_or_else(|| panic!("{name} {target}: wrong face reaches the hit hook"));
                let (miss, surface) = hit.split_once("frag_depth_out =").expect("entry writes hit depth");
                let (_, after_miss) = miss.split_once(discard).unwrap_or_else(|| panic!("{name} {target}: miss must discard before writing depth"));
                if backend != ShaderBackend::Wgsl {
                    for (site, after) in [("back face", after_face), ("miss", after_miss)] {
                        assert_eq!(after.split_whitespace().next(), Some("return;"), "{name} {target}: {site} discard must exit immediately");
                    }
                }
                match output {
                    TracedOutput::Scene(_) | TracedOutput::SceneInside(_) => {
                        assert!(surface.contains("io_trace_shade_hit(") &&
                            lowered_fn_body(source, "trace_shade_hit").is_some_and(|s| s.contains("io_shade_mr_surface_at(")),
                            "{name} {target}: missing shared surface shading");
                        assert!(surface.trim_start().starts_with(if inside { "min(" } else { "max(" }),
                            "{name} {target}: conservative hit depth");
                    }
                    TracedOutput::Sun => {
                        let (material_load, load) = match backend {
                            ShaderBackend::Metal => ("tex_trace_volume.read(uint3(", ".read(uint3("),
                            ShaderBackend::Hlsl => ("tex_trace_volume.Load(int4(", ".Load(int4("),
                            ShaderBackend::Glsl => ("texelFetch(tex_trace_volume,", "texelFetch("),
                            ShaderBackend::Wgsl => ("textureLoad(tex_trace_volume,", "textureLoad("),
                            _ => unreachable!(),
                        };
                        let march = lowered_fn_body(source, "traced_hit_interval").or_else(|| lowered_fn_body(source, "traced_hit"))
                            .expect("tile intersection");
                        assert_eq!(march.matches(material_load).count(), 1, "{name} {target}: one material volume load");
                        assert!(march.matches(load).count() <= 2 && !source.contains("tex_trace_palette"),
                            "{name} {target}: the cascade walk may also read a coarse volume");
                        let before_depth = test_source(miss);
                        assert!(before_depth.lines().any(|line| line.contains("l_z01") && line.contains("l_hit.x")),
                            "{name} {target}: cascade z01 must include the traced hit distance");
                        let depth_and_color = test_source(surface);
                        let (depth, color) = depth_and_color.split_once("frag_fb0 =").expect("Sun scratch output");
                        assert!(depth.contains("io_cascade_depth(") && depth.contains("l_z01") && color.contains("(l_z01,"),
                            "{name} {target}: depth needs the windowed hit and scratch color needs the raw hit");
                    }
                }
            };
            check(source);
            if opts.pick {
                let (TracedOutput::Scene(reflections) | TracedOutput::SceneInside(reflections)) = output else { unreachable!() };
                let pick = view.pick_code.expect("Metal pick program");
                check(pick);
                let (_, entry) = pick.split_once("fragment PickOut fragment_main(").expect("Metal pick entry point");
                assert!(entry.contains("io_fragment(") && pick.contains("o.frag_depth = c.frag_depth;"),
                    "{name}: Metal pick must forward the surface depth alongside the pick ID");
                for color in ["[[color(1)]]", "[[color(2)]]"] {
                    assert_eq!(source.contains(color), reflections, "{name}: Metal reflection output {color}");
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn check_vertex_input_budget(cx: &Cx, vars: &DrawVars, name: &str) {
    let id = vars.draw_shader_id.unwrap_or_else(|| panic!("{name} registered"));
    let mapping = &cx.draw_shaders[id.index].mapping;
    // One input register per element, and a matrix is one
    // element per row: what the vertex declaration spends.
    let instance_elements: usize = mapping
        .instances
        .inputs
        .iter()
        .chain(mapping.dyn_instances.inputs.iter())
        .map(|input| if input.slots > 4 { input.slots.div_ceil(4) } else { 1 })
        .sum();
    let geometry_elements = mapping.geometries.total_slots.div_ceil(4);
    assert!(
        instance_elements + geometry_elements <= 30,
        "{name}: {instance_elements} instance + {geometry_elements} geometry vertex inputs, \
         and fxc adds two system values on top of a vs_5_0 limit of 32"
    );
}

/// The body of the function `name` in a lowered shader source a compile
/// test emitted (GLSL and HLSL both define it as `io_<name>(`): the lines
/// between its opening line and its closing brace.
#[cfg(test)]
pub(crate) fn lowered_fn_body(source: &str, name: &str) -> Option<String> {
    let def = format!("io_{name}(");
    // `<type> <name>(..){` at the start of a line: the definition, not a call.
    let mut lines = source.lines().skip_while(|l| {
        !(l.trim_end().ends_with('{') && l.split_whitespace().nth(1).is_some_and(|w| w.starts_with(&def)))
    });
    lines.next()?;
    let (mut depth, mut body) = (1i32, String::new());
    for line in lines {
        depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
        if depth <= 0 {
            return Some(body);
        }
        body.push_str(line);
        body.push('\n');
    }
    None
}

/// A lowered shader source as the source-text tests read it: each line
/// trimmed, and each user local named `l_<name>`. The shader IR writes a
/// local `l<index>_<name>` (platform/shader, `local_name`), its index in
/// its function, which moves whenever the function gains or loses a local;
/// the tests pin statements, not that numbering or the indentation.
#[cfg(test)]
pub(crate) fn test_source(source: &str) -> String {
    let mut out = Vec::with_capacity(source.len());
    for line in source.lines() {
        let b = line.trim().as_bytes();
        let mut i = 0;
        while i < b.len() {
            let in_word = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
            if b[i] == b'l' && !in_word {
                let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
                if digits > 0 && b.get(i + 1 + digits) == Some(&b'_') {
                    out.extend_from_slice(b"l_");
                    i += digits + 2;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        out.push(b'\n');
    }
    // Only ASCII runs were replaced, so the bytes are still UTF-8.
    String::from_utf8(out).expect("UTF-8 source")
}

#[cfg(test)]
mod lowered_source_tests {
    use super::test_source;

    #[test]
    fn a_local_reads_by_its_name_and_a_line_without_its_indent() {
        let lowered = "    float l14_dither = (((l13_hash - 0.5) * 0.008) * (1.0 - l6_hdr));\n        if ((uni_ibl_ctl.x > 0.5)) {\n    return p_a;";
        assert_eq!(test_source(lowered), "float l_dither = (((l_hash - 0.5) * 0.008) * (1.0 - l_hdr));\nif ((uni_ibl_ctl.x > 0.5)) {\nreturn p_a;\n");
        // Not a local: a name with `l<digits>_` inside it, or no `_` after the digits.
        assert_eq!(test_source("cell2_x + bl3_y + l7 + l_x"), "cell2_x + bl3_y + l7 + l_x\n");
    }
}

#[cfg(test)]
pub(crate) fn test_sky_hook(vm: &mut ScriptVm, kinds: &[crate::custom_sky::SkyKind]) -> crate::custom_sky::SkyHook {
    use makepad_draw::makepad_platform::makepad_script::script_eval;
    if vm.value(vm.modules(), id!(widgets)).as_object().is_none() {
        makepad_draw::script_mod(vm);
        vm.heap_mut().new_module(id!(prelude));
        script_eval!(vm, {
            mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw }
        });
        vm.heap_mut().new_module(id!(widgets));
    }
    let pixel = script_eval!(vm, {
        use mod.prelude.widgets_internal.*
        let paint = fn(dir: vec3, base: vec3) -> vec3 {
            return base + self.params.xyz * (dot(dir, self.sky_sun()) + sin(self.sky_time()))
        }
        paint
    }).as_object().expect("sky function");
    crate::custom_sky::SkyHook::build(vm, pixel, kinds, Vec4f::default()).expect("compile sky hook")
}

#[cfg(test)]
pub(crate) mod shader_registration_tests {
    use super::*;
    use makepad_draw::makepad_platform::makepad_script::script_eval;

    // Count only allocations on the thread taking the two readings. Other renderer tests
    // can prepare shaders and textures concurrently. The web has its own global allocator.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) mod allocations {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;

        thread_local! { static COUNT: Cell<usize> = const { Cell::new(0) }; }

        pub(crate) fn count() -> usize { COUNT.with(Cell::get) }

        fn note() { let _ = COUNT.try_with(|c| c.set(c.get().wrapping_add(1))); }

        struct Counting;
        #[global_allocator]
        static ALLOCATOR: Counting = Counting;

        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                note();
                unsafe { System.alloc(layout) }
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                note();
                unsafe { System.alloc_zeroed(layout) }
            }
            unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
                note();
                unsafe { System.realloc(ptr, layout, size) }
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                unsafe { System.dealloc(ptr, layout) }
            }
        }
    }

    #[test]
    fn splat_relief_marches_only_inside_its_uniform_gate() {
        let source = include_str!("shaders/splat.rs");
        let gate = "if self.splat_relief_on > 0.5 {";
        let start = source.find(gate).expect("draw-wide relief gate") + gate.len();
        let mut depth = 1;
        let end = source[start..].char_indices().find_map(|(i, c)| {
            if c == '{' { depth += 1; }
            if c == '}' { depth -= 1; }
            (depth == 0).then_some(start + i)
        }).expect("closed relief gate");
        let gated = &source[start..end];
        for call in ["self.splat_relief_trace(", "self.splat_relief_shadow("] {
            assert_eq!(source.matches(call).count(), 1, "one {call} call site");
            assert_eq!(gated.matches(call).count(), 1, "{call} must be inside the gate");
        }
        assert!(gated.contains("surface_param.x > 0.0 && dist < 20.0"), "visible layer and distance gate");
        assert!(gated.contains("self.splat_relief_steps"), "the relief gate reads the tier's step ceiling");
        assert!(gated.lines().any(|line| line.contains("self.splat_relief_trace(") && line.contains(", steps,")), "the gated trace call passes the step count");
        let signature = source.lines().find(|line| line.contains("splat_relief_trace: fn(")).expect("relief trace signature");
        assert!(signature.contains("steps: float") && !signature.contains("nv: float"), "the trace takes its step count from the caller");
        assert!(gated.contains("if dist < 8.0"), "self shadow is near-only");
        assert!(source.contains("for i in 0..24") && source.contains("for i in 0..4"), "constant march bounds");
        assert!(source.contains("smoothstep(12.0, 20.0, dist)") && source.contains("smoothstep(0.1391731, 0.2756374, nv)"), "distance and grazing fades");
    }

    /// The hard budget the scene lanes sit against, pinned so that adding
    /// one `#[live]` field cannot silently cross it again.
    ///
    /// D3D11's `vs_5_0` accepts 32 vertex inputs and no more. An input is
    /// one instance element (a Mat4f is four) plus the geometry's own vec4
    /// lanes, and fxc adds SV_VertexID and SV_InstanceID on top -- which is
    /// how the model shaders reached 38 to 51, failed to compile, and took
    /// every model off the screen on Windows. 30 leaves room for those two.
    #[test]
    fn scene_shaders_stay_inside_the_vertex_input_budget() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, {
                mod.prelude.widgets_internal = {
                    ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw,
                }
            });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::pass_stdlib(vm);
            crate::local_shadows::sampling::script_mod(vm);
            crate::clustered::script_mod(vm);
            crate::cookies::script_mod(vm);
            crate::fast_gi::script_mod(vm);
            super::script_mod(vm);
            crate::local_shadows::script_mod(vm);
            crate::custom_material::register(vm);
            let custom = crate::custom_material::DrawSceneCustom::script_new_with_default(vm);
            let shaders = [
                ("DrawSceneSkinned", DrawSceneSkinned::script_new_with_default(vm).draw_vars),
                ("DrawScenePbr", DrawScenePbr::script_new_with_default(vm).skinned.draw_vars),
                ("DrawSceneCity", DrawSceneCity::script_new_with_default(vm).pbr.skinned.draw_vars),
                ("DrawSceneGrass", DrawSceneGrass::script_new_with_default(vm).pbr.skinned.draw_vars),
                ("DrawSceneFoliageLit", DrawSceneFoliageLit::script_new_with_default(vm).pbr.skinned.draw_vars),
                ("DrawSceneSplat", DrawSceneSplat::script_new_with_default(vm).pbr.skinned.draw_vars),
                ("DrawSceneImpostor", DrawSceneImpostor::script_new_with_default(vm).pbr.skinned.draw_vars),
                ("DrawSceneCustom", custom.pbr.skinned.draw_vars),
                ("DrawSceneSkinnedGpu", DrawSceneSkinnedGpu::script_new_with_default(vm).draw_vars),
            ];
            for (name, mut vars) in shaders {
                let _ = vars.shader_id_in(vm);
                super::check_vertex_input_budget(vm.cx(), &vars, name);
            }
        });
    }

    /// Cut-out casters inherit `morph_map` from DrawLmSunDepth, so their
    /// alpha texture `tex` sits in a LATER slot. The cascades bind it by
    /// name (gpu_lightmap::cutout_slot): bound at slot 0 it went to the
    /// morph lane, and the alpha test read a stale slot — tree stand-ins
    /// cast nothing, or whole rectangles that a low sun stretched into
    /// long straight-edged bands across the ground.
    #[test]
    fn cutout_casters_bind_their_alpha_texture_by_name() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, {
                mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw, }
            });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::pass_stdlib(vm);
            crate::local_shadows::sampling::script_mod(vm);
            crate::clustered::script_mod(vm);
            crate::cookies::script_mod(vm);
            crate::fast_gi::script_mod(vm);
            super::script_mod(vm);
            crate::local_shadows::script_mod(vm);
            crate::custom_material::register(vm);
            let stock = DrawLmSunDepthCutout::script_new_with_default(vm).depth.draw_vars;
            let material = crate::custom_material::DrawMaterialShadow::script_new_with_default(vm).depth.depth.draw_vars;
            for (name, mut vars) in [("stock cut-out", stock), ("material caster", material)] {
                let id = vars.shader_id_in(vm).expect("registered");
                let cx = vm.cx();
                let textures = &cx.draw_shaders[id.index].mapping.textures;
                let tex = textures.iter().position(|t| t.id == live_id!(tex)).expect("alpha texture");
                let morph = textures.iter().position(|t| t.id == live_id!(morph_map)).expect("morph lane");
                assert_ne!(tex, morph, "{name}");
                assert_eq!(crate::gpu_lightmap::cutout_slot(cx, &vars), Some(tex), "{name}: the alpha binds where the shader reads it");
            }
        });
    }

    /// A far stand-in's sun caster cuts by its filtered coverage alone: one
    /// impostor atlas texel spans decimetres of crown, so a per-texel dither
    /// would print whole texels as hard-edged blocks of shadow at a low sun.
    #[test]
    fn the_stand_in_caster_cuts_by_filtered_coverage_alone() {
        let source = include_str!("shaders/lm_depth.rs");
        let block = &source[source.find("mod.draw.ShadowCard =").expect("stand-in caster")..];
        let block = &block[..block.find("\n    mod.draw.").expect("the next caster")];
        let pixel = &block[block.find("card_pixel: fn()").expect("stand-in pixel")..];
        assert!(pixel.contains("if self.tex.sample(self.v_uv).w < 0.5 {"), "the coverage cutoff");
        assert_eq!(pixel.matches("discard()").count(), 2, "only the tile clip and the coverage cutoff discard");
        assert!(!pixel.contains("tex.size()") && !pixel.contains("floor("), "no per-atlas-texel hash");
    }

    /// The environment background reads both float textures on every
    /// backend: the atlas through render-material's lookups and the
    /// full-resolution dome through its own. Shared by the standalone
    /// test below and the cube family's.
    fn assert_env_background_sources(vm: &mut ScriptVm) {
        for (name, result) in [
            ("env background GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawEnvBackground, "glsl", false)})),
            ("env background HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawEnvBackground, "hlsl", false)})),
        ] {
            let source = test_source(&vm.heap().string_with(result, |_heap, value| value.to_string()).unwrap());
            assert!(!source.starts_with("ERRORS:"), "{name}: {source}");
            assert!(source.contains("env_tex") && source.contains("detail_map"), "{name}: both textures are sampled");
            // The dome's texel addressing works in its logical size
            // (bg2.zw), the instance field the lookup reads.
            assert!(source.contains("bg2"), "{name}: the dome lookup reads its logical size");
            // K2: the hash dither is the legacy lane's (its 8-bit output
            // bands); the HDR lane writes linear radiance, which the
            // composite dithers after its tone map, and a fixed +-0.004
            // there would swamp a dim map. One factor: (1 - hdr).
            let dither = source.lines().find(|l| l.contains("0.008")).unwrap_or_else(|| panic!("{name}: the dither"));
            assert!(dither.contains("(1.0 - l_hdr)"), "{name}: the HDR lane adds no dither: {dither}");
        }
    }

    /// The environment background compiles and emits on its own. The cube
    /// family's test registers every lane (the GI relight among them) and
    /// stops at the first one that fails, so this one holds the
    /// background's own contract whatever state the others are in.
    #[test]
    fn the_environment_background_shader_compiles_and_samples_both_textures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, {
                mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw, }
            });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_material::builtin::register(vm);
            crate::renderer::ibl::script_mod(vm);
            let errors = script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawEnvBackground)});
            let errors = vm.heap().string_with(errors, |_heap, value| value.to_string()).expect("compile result should be a string");
            let setup_errors = vm.take_errors();
            assert!(setup_errors.is_empty(), "script setup errors: {setup_errors:#?}");
            assert!(errors.is_empty(), "env background: {errors}");
            assert_env_background_sources(vm);

            use crate::custom_sky::SkyKind::{Analytic, Environment, Gradient};
            let mut renderer = crate::Renderer::default();
            renderer.set_sky_hook(Some(test_sky_hook(vm, &[Gradient, Analytic, Environment])));
            let frame = vec4(0.0, 1.0, 0.0, 1.0);
            let params = vec4(0.25, 0.5, 2.0, 3.0);
            let mut ids = [None; 3];
            #[cfg(not(target_arch = "wasm32"))]
            {
                let before = allocations::count();
                drop(std::hint::black_box(Box::new(1u8)));
                assert!(allocations::count() > before, "the counter must see allocations on this thread");
            }
            for expected in [Vec4f::default(), params] {
                #[cfg(not(target_arch = "wasm32"))]
                let before = allocations::count();
                renderer.set_sky_params(expected);
                #[cfg(not(target_arch = "wasm32"))]
                assert_eq!(allocations::count(), before, "changing sky params allocated");
                let mut hook = renderer.set_sky_hook(None).unwrap();
                for (index, kind) in [Gradient, Analytic, Environment].into_iter().enumerate() {
                    let vars = match kind {
                        Gradient => &hook.gradient(vm.cx(), frame).unwrap().cube.draw_vars,
                        Analytic => &hook.analytic(vm.cx(), frame).unwrap().cube.draw_vars,
                        Environment => &hook.environment(vm.cx(), frame).unwrap().draw_vars,
                    };
                    let id = vars.draw_shader_id.expect("derived sky shader");
                    let (offset, slots) = vars.uniform_range(vm.cx(), live_id!(params)).expect("the hook reads params");
                    assert_eq!(&vars.dyn_uniforms[offset..offset + slots], &[expected.x, expected.y, expected.z, expected.w]);
                    if let Some(previous) = ids[index] {
                        assert_eq!(id, previous, "{kind:?}: live params keep the shader");
                        continue;
                    }
                    ids[index] = Some(id);
                    let mapping = &vm.cx().draw_shaders[id.index].mapping;
                    match kind {
                        Analytic => assert_eq!(mapping.textures[0].id, live_id!(star_tex)),
                        Environment => {
                            assert_eq!(mapping.textures[0].id, live_id!(detail_map));
                            assert_eq!(mapping.textures[1].id, live_id!(env_tex));
                        }
                        Gradient => {}
                    }
                    let program = mapping.source.as_object();
                    for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                        let result = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                        let source = vm.heap().string_with(result, |_, s| s.to_string()).expect("shader source");
                        assert!(!source.starts_with("ERRORS:") && source.contains("sky_paint"), "{kind:?} {backend}: {source}");
                    }
                }
                renderer.set_sky_hook(Some(hook));
            }
            assert!(vm.take_errors().is_empty(), "sky variants must compile without script errors");
            let wrong_rgb = script_eval!(vm, {
                use mod.prelude.widgets_internal.*
                let paint = fn(dir: vec3, base: vec3) { return vec4(base, 1.0) }
                paint
            }).as_object().expect("sky function");
            assert!(crate::custom_sky::SkyHook::build(vm, wrong_rgb, &[Gradient], params).is_err(),
                "a four-channel result must fail during lowering");
        });
    }

    /// The water surface compiles on every backend, and its texture
    /// bindings fit the WebGL2 fragment budget with room to spare.
    #[test]
    fn water_shader_compiles_on_every_backend() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, {
                mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw, }
            });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::pass_stdlib(vm);
            crate::local_shadows::sampling::script_mod(vm);
            crate::clustered::script_mod(vm);
            crate::cookies::script_mod(vm);
            crate::fast_gi::script_mod(vm);
            super::script_mod(vm);
            crate::local_shadows::script_mod(vm);
            crate::custom_material::register(vm);
            let setup_errors = vm.take_errors();
            assert!(setup_errors.is_empty(), "script setup errors: {setup_errors:#?}");
            // The water itself, and every lit lane that now sees through it
            // (`scene_fogged`).
            for (name, result) in [
                ("water", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneWater)})),
                ("sea foam", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSeaFoam)})),
                ("cube", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneCube)})),
                ("alpha", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneAlpha)})),
                ("terrain", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneTerrain)})),
                ("model", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneSkinned)})),
                ("pbr", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawScenePbr)})),
                ("skin", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneSkinnedGpu)})),
                ("city", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneCity)})),
                ("grass", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneGrass)})),
                ("foliage", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneFoliageLit)})),
                ("splat", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneSplat)})),
                ("impostor", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneImpostor)})),
            ] {
                let errors = vm.heap().string_with(result, |_heap, value| value.to_string()).unwrap();
                assert!(errors.is_empty(), "{name}: {errors}");
            }
            for (name,result) in [
                ("water GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawSceneWater,"glsl",false)})),
                ("water HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawSceneWater,"hlsl",false)})),
                ("water Metal",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawSceneWater,"metal",false)})),
            ] {
                let source=vm.heap().string_with(result,|_heap,value|value.to_string()).unwrap();
                assert!(!source.starts_with("ERRORS:"),"{name}: {source}");
                assert!(source.contains("detail_tex"),"{name}: missing ripple map");
            }
            let program = script_eval!(vm, {mod.draw.DrawSceneWater}).as_object().unwrap();
            super::check_scene_backends(vm, program, "water");
            let mut water = DrawSceneWater::script_new_with_default(vm);
            let id = water.draw_vars.shader_id_in(vm).expect("registered water shader");
            let textures = &vm.cx().draw_shaders[id.index].mapping.textures;
            assert_eq!(textures.len(), 14, "sky, environment, cascades, ripples, seabed, foam; Sierra field, packets, ripple bands, foam atlas, opaque colour and depth; the planar mirror's colour and depth");
            assert_eq!((textures[12].id, textures[13].id), (live_id!(mirror_color), live_id!(mirror_depth)), "the mirror after every older slot");
        });
    }

    #[test]
    fn cube_family_script_shaders_compile_without_errors() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, {
                mod.prelude.widgets_internal = {
                    ..mod.std,
                    ..mod.pod,
                    ..mod.math,
                    ..mod.sdf,
                    ..mod.shader,
                    draw:mod.draw,
                }
            });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::pass_stdlib(vm);
            crate::local_shadows::sampling::script_mod(vm);
            crate::clustered::script_mod(vm);
            crate::cookies::script_mod(vm);
            crate::fast_gi::script_mod(vm);
            super::script_mod(vm);
            crate::local_shadows::script_mod(vm);
            crate::custom_material::register(vm);
            // The environment background registers itself on first draw;
            // here it is registered explicitly (builtin's mat_ibl_* are in
            // by custom_material::register).
            crate::renderer::ibl::script_mod(vm);
            crate::trample::script_mod(vm);

            // These shaders write numeric payloads (including negatives and
            // triangle ids), not display colors. A successful shader compile
            // alone does not detect an 8-bit pipeline / float-target mismatch.
            // Trace/relight carry exact payloads (Rgba32F); the gathered
            // field is the filtered receiver atlas (Rgba16F).
            for (mut vars, format) in [
                (crate::fast_gi::DrawGiTrace::script_new_with_default(vm).quad.draw_vars, "Rgba32F"),
                (crate::fast_gi::DrawGiRelight::script_new_with_default(vm).quad.draw_vars, "Rgba32F"),
                (crate::fast_gi::DrawGiGather::script_new_with_default(vm).quad.draw_vars, "Rgba16F"),
                // The settled field's ambient cubes: linear RGB, open share in A.
                (crate::fast_gi::DrawGiGatherAmbientCube::script_new_with_default(vm).quad.draw_vars, "Rgba16F"),
            ] {
                let id=vars.shader_id_in(vm).expect("GI shader registered");
                assert_eq!(format!("{:?}",vm.cx().draw_shaders[id.index].mapping.color_format),format);
                assert!(!vars.options.alpha_blend,"GI payloads must overwrite, not blend");
            }

            let cube_errors = script_eval!(vm, {
                mod.shader.test_compile_draw_errors(mod.draw.DrawSceneCube)
            });
            let alpha_errors = script_eval!(vm, {
                mod.shader.test_compile_draw_errors(mod.draw.DrawSceneAlpha)
            });
            let ambient_cube_errors = script_eval!(vm, {
                mod.shader.test_compile_draw_errors(mod.draw.DrawGiGatherAmbientCube)
            });
            let ambient_cube_errors = vm.heap()
                .string_with(ambient_cube_errors, |_heap, value| value.to_string())
                .expect("ambient cube compile result should be a string");
            let cube_errors = vm.heap()
                .string_with(cube_errors, |_heap, value| value.to_string())
                .expect("cube compile result should be a string");
            let alpha_errors = vm.heap()
                .string_with(alpha_errors, |_heap, value| value.to_string())
                .expect("alpha compile result should be a string");
            let setup_errors = vm.take_errors();

            assert!(setup_errors.is_empty(), "script setup errors: {setup_errors:#?}");
            assert!(cube_errors.is_empty(), "DrawSceneCube: {cube_errors}");
            assert!(alpha_errors.is_empty(), "DrawSceneAlpha: {alpha_errors}");
            assert!(ambient_cube_errors.is_empty(), "DrawGiGatherAmbientCube: {ambient_cube_errors}");
            for (name, result) in [
                ("GI trace", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawGiTrace)})),
                ("GI relight", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawGiRelight)})),
                ("GI gather", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawGiGather)})),
                ("terrain", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneTerrain)})),
                ("model", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneSkinned)})),
                ("pbr", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawScenePbr)})),
                ("skin", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneSkinnedGpu)})),
                ("custom", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneCustom)})),
                ("env background", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawEnvBackground)})),
                ("city", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneCity)})),
                ("grass", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneGrass)})),
                ("foliage", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneFoliageLit)})),
                ("impostor", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawSceneImpostor)})),
                ("local shadow skin", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLocalShadowSkinned)})),
                ("rigid depth", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmRigidDepth)})),
                ("sun depth", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmSunDepth)})),
                ("sun impostor depth", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmSunDepthImpostor)})),
                ("sun skin depth", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmSunDepthSkinned)})),
                ("lamp depth", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmLampDepth)})),
                ("lamp depth inside", script_eval!(vm, {mod.shader.test_compile_draw_errors(mod.draw.DrawLmLampDepthInside)})),
            ] {
                let errors = vm.heap().string_with(result, |_heap, value| value.to_string()).unwrap();
                assert!(errors.is_empty(), "{name}: {errors}");
            }
            // Cross-target Rust checks do not compile runtime Splash
            // shaders. Exercise GLSL and HLSL emission explicitly too.
            for (name, result) in [
                ("cube GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneCube, "glsl", false)})),
                ("PBR GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawScenePbr, "glsl", false)})),
                ("skin GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneSkinnedGpu, "glsl", false)})),
                ("cube HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneCube, "hlsl", false)})),
                ("PBR HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawScenePbr, "hlsl", false)})),
                ("city GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneCity, "glsl", false)})),
                ("city HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneCity, "hlsl", false)})),
                ("skin HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneSkinnedGpu, "hlsl", false)})),
            ] {
                let source = vm.heap().string_with(result, |_heap, value| value.to_string()).unwrap();
                assert!(!source.starts_with("ERRORS:"), "{name}: {source}");
                assert!(source.contains("cluster_lights"), "{name}: missing clustered shader");
            }
            for (name,result) in [
                ("GI trace GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiTrace,"glsl",false)})),
                ("GI relight GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiRelight,"glsl",false)})),
                ("GI gather GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiGather,"glsl",false)})),
                ("GI trace HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiTrace,"hlsl",false)})),
                ("GI relight HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiRelight,"hlsl",false)})),
                ("GI gather HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawGiGather,"hlsl",false)})),
                // Grass reads GI ambient but no clustered lights (blades are sun-lit).
                ("grass GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawSceneGrass,"glsl",false)})),
                ("grass HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawSceneGrass,"hlsl",false)})),
            ] {
                let source=vm.heap().string_with(result,|_heap,value|value.to_string()).unwrap();
                assert!(!source.starts_with("ERRORS:"),"{name}: {source}");
                assert!(source.contains("gi_"),"{name}: missing GI code");
            }
            // The trampled-grass field's passes (crate::trample) on every backend.
            for (name,result) in [
                ("trample feedback GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleFeedback,"glsl",false)})),
                ("trample feedback HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleFeedback,"hlsl",false)})),
                ("trample feedback Metal",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleFeedback,"metal",false)})),
                ("trample stamp GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleStamp,"glsl",false)})),
                ("trample stamp HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleStamp,"hlsl",false)})),
                ("trample stamp Metal",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawTrampleStamp,"metal",false)})),
            ] {
                let source=vm.heap().string_with(result,|_heap,value|value.to_string()).unwrap();
                assert!(!source.starts_with("ERRORS:"),"{name}: {source}");
            }
            for (name,result) in [
                ("sun depth GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawLmSunDepth,"glsl",false)})),
                ("skin depth GLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawLmSunDepthSkinned,"glsl",false)})),
                ("lamp depth HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawLmLampDepth,"hlsl",false)})),
                ("local skin depth HLSL",script_eval!(vm,{mod.shader.test_compile_draw_source(mod.draw.DrawLocalShadowSkinned,"hlsl",false)})),
            ] {
                let source=vm.heap().string_with(result,|_heap,value|value.to_string()).unwrap();
                assert!(!source.starts_with("ERRORS:"),"{name}: {source}");
                assert!(source.contains("morph_map"),"{name}: missing morph deformation");
            }
            assert_env_background_sources(vm);
            let mut pbr = DrawScenePbr::script_new_with_default(vm);
            let id = pbr.skinned.draw_vars.shader_id_in(vm).expect("registered PBR shader");
            let cx = vm.cx();
            let textures = &cx.draw_shaders[id.index].mapping.textures;
            assert!(textures.len()<=pbr.skinned.draw_vars.texture_slots.len(),"PBR exceeds available combined texture bindings");
            // morph_map is sampled by vertex deformation only. All remaining
            // bindings conservatively count against WebGL2's 16-fragment-unit
            // floor, even when a material disables a branch at runtime.
            assert!(textures.iter().filter(|t|t.id!=live_id!(morph_map)).count()<=16,"PBR exceeds WebGL2 fragment texture budget");
            assert!(!textures.iter().any(|t|t.id==live_id!(gi_positions)||t.id==live_id!(gi_movers)),"GI preparation textures leaked into the scene shader");
            assert!(textures.iter().any(|texture|texture.id==live_id!(gi_field)));
            assert_eq!(textures[8].id, live_id!(cluster_data));
            assert_eq!(textures[9].id, live_id!(local_shadow_map));
            assert!(textures.iter().any(|texture|texture.id==live_id!(orm_map)));
            assert!(textures.iter().any(|texture|texture.id==live_id!(morph_map)));
            // The grass lane instantiates (its field rides the instance
            // stream: the PBR uniform block has no room) and keeps the
            // rasters on the PBR lane's slots 0 and 1.
            let mut grass = DrawSceneGrass::script_new_with_default(vm);
            let id = grass.pbr.skinned.draw_vars.shader_id_in(vm).expect("registered grass shader");
            let cx = vm.cx();
            let mapping = &cx.draw_shaders[id.index].mapping;
            assert_eq!(mapping.textures[0].id, live_id!(tex));
            assert_eq!(mapping.textures[1].id, live_id!(ao_map));
            // The splat lane retypes PBR slots in place (tex and normal_map
            // become arrays): the same slots, so the lane's generic slot-0
            // binding and the name lookups keep working, and no slot more.
            let mut splat = DrawSceneSplat::script_new_with_default(vm);
            let id = splat.pbr.skinned.draw_vars.shader_id_in(vm).expect("registered splat shader");
            let cx = vm.cx();
            let splat_textures = &cx.draw_shaders[id.index].mapping.textures;
            let pbr_textures = &cx.draw_shaders[pbr.skinned.draw_vars.draw_shader_id.unwrap().index].mapping.textures;
            assert_eq!(splat_textures.iter().map(|t| t.id).collect::<Vec<_>>(), pbr_textures.iter().map(|t| t.id).collect::<Vec<_>>());
            assert_eq!(splat_textures[0].id, live_id!(tex));
            // Vertex attributes: only the geometry is fetched as vertex
            // attributes (vec4 chunks); the backends read instance records
            // from the instance buffer by instance index (GL ES and WebGL 2
            // read what does not fit their attributes from a texture), so a
            // record has no attribute limit.
            let lanes = [
                ("model", DrawSceneSkinned::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
                ("pbr", DrawScenePbr::script_new_with_default(vm).skinned.draw_vars.shader_id_in(vm)),
                ("custom", crate::custom_material::DrawSceneCustom::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("city", DrawSceneCity::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("grass", DrawSceneGrass::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("foliage", DrawSceneFoliageLit::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("splat", DrawSceneSplat::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("impostor", DrawSceneImpostor::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("skin", DrawSceneSkinnedGpu::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
                ("terrain", DrawSceneTerrain::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
            ];
            for (name, id) in lanes {
                let m = &vm.cx().draw_shaders[id.expect("registered").index].mapping;
                let n = m.geometries.total_slots.div_ceil(4);
                let limit = makepad_draw::makepad_platform::draw_shader_layout::MAX_VERTEX_ATTRIBUTES;
                assert!(n <= limit, "{name}: {n} geometry vertex attributes (the limit is {limit})");
                // Every family's textures fit a draw call's bindings (one more and the draw list
                // indexes past them), and all but the vertex-only morph map fit WebGL2's 16
                // fragment units.
                let names: Vec<String> = m.textures.iter().map(|t| format!("{:?}", t.id)).collect();
                let slots = makepad_draw::makepad_platform::DRAW_CALL_TEXTURE_SLOTS;
                assert!(m.textures.len() <= slots, "{name}: {} textures, a draw call binds {slots}: {names:?}", m.textures.len());
                let fragment = m.textures.iter().filter(|t| t.id != live_id!(morph_map)).count();
                assert!(fragment <= 16, "{name}: {fragment} fragment textures (WebGL2 guarantees 16): {names:?}");
            }
        });
    }
}

#[cfg(test)]
mod skin_ibl_tests {
    use super::*;
    use makepad_draw::makepad_platform::makepad_script::script_eval;

    /// The scene shaders as the crate registers them (`crate::script_mod`,
    /// what `custom_material::register` and a running renderer run), then
    /// `f`. The compile list's hand-made registration also has the shared
    /// Splash stdlib now (`mod.shared`, `makepad_render_graph::pass_stdlib`,
    /// whose `srgb_to_linear` the skin lane's surface path calls), but the
    /// crate's own list is the one whose order D2 changes (render-material's
    /// built-ins before the skin block), so that is the one under test.
    fn with_vm(f: impl FnOnce(&mut ScriptVm)) {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            f(vm);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
        });
    }

    /// The budgets one draw call has on the smallest backend: its uniform
    /// floats, its texture bindings, and WebGL2's 16 fragment units (the
    /// morph map is read by the vertex stage only).
    fn assert_budgets(vm: &mut ScriptVm, vars: &mut DrawVars, name: &str) {
        use makepad_draw::makepad_platform::{DRAW_CALL_MAX_UNIFORM_FLOATS, DRAW_CALL_TEXTURE_SLOTS};
        let id = vars.shader_id_in(vm).unwrap_or_else(|| panic!("{name} registered"));
        let mapping = &vm.cx().draw_shaders[id.index].mapping;
        let floats = mapping.dyn_uniforms.total_slots;
        assert!(floats <= DRAW_CALL_MAX_UNIFORM_FLOATS, "{name}: {floats} uniform floats");
        assert!(mapping.textures.len() <= DRAW_CALL_TEXTURE_SLOTS, "{name}: {} textures", mapping.textures.len());
        assert!(mapping.textures.iter().filter(|t| t.id != live_id!(morph_map)).count() <= 16, "{name}: fragment textures");
    }

    macro_rules! check_program {
        ($vm:ident, $name:ident, $($vars:tt)+) => {{
            let value = script_eval!($vm, { mod.draw.$name });
            let program = value.as_object().unwrap_or_else(|| panic!("{} declared", stringify!($name)));
            crate::shaders::compile_scene_webgl2($vm, program, stringify!($name));
            crate::shaders::check_scene_backends($vm, program, stringify!($name));
            let mut draw = $name::script_new_with_default($vm);
            assert_budgets($vm, &mut draw.$($vars)+, stringify!($name));
        }};
    }

    /// Every program the glass, caster, fog and lens passes add or widen.
    #[test]
    fn glass_caster_fog_and_lens_programs_compile_inside_their_budgets() {
        use crate::local_shadows::DrawLocalShadowSkinnedCutout;
        use crate::renderer::glass::{DrawGlassPrefilter, DrawGlassSeed};
        use crate::volume_fog::{DrawVolumeFogApply, DrawVolumeFogMarch, DrawVolumeFogResolve};
        use crate::ssr::{DrawSsrApply, DrawSsrFogApply, SSR_APPLY_TEXTURES};
        use crate::caustics::{DrawCausticGrid, DrawCookieCopy};
        use makepad_render_graph::DrawSceneTexture;
        with_vm(|vm| {
            check_program!(vm, DrawCausticGrid, draw_super.draw_vars);
            check_program!(vm, DrawCookieCopy, draw_super.draw_vars);
            check_program!(vm, DrawSceneCity, pbr.skinned.draw_vars);
            check_program!(vm, DrawGlassPrefilter, draw_super.draw_vars);
            check_program!(vm, DrawGlassSeed, draw_super.draw_vars);
            check_program!(vm, DrawLmRigidDepthCutout, depth.draw_vars);
            check_program!(vm, DrawLmSunDepthCutout, depth.draw_vars);
            check_program!(vm, DrawLmSunDepthSkinnedCutout, depth.draw_vars);
            check_program!(vm, DrawLmLampDepthCutout, depth.draw_vars);
            check_program!(vm, DrawLocalShadowSkinnedCutout, base.base.draw_vars);
            check_program!(vm, DrawVolumeFogMarch, draw_super.draw_vars);
            check_program!(vm, DrawVolumeFogResolve, draw_super.draw_vars);
            check_program!(vm, DrawVolumeFogApply, draw_super.draw_vars);
            check_program!(vm, DrawSsrApply, draw_super.draw_vars);
            check_program!(vm, DrawSsrFogApply, draw_super.draw_vars);
            check_program!(vm, DrawSceneWater, draw_vars);
            // The planar mirror takes the reflection apply's last two slots; the merged fog's follow.
            let apply = DrawSsrApply::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm).unwrap();
            let merged = DrawSsrFogApply::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm).unwrap();
            let cx = vm.cx();
            let ids = |index: usize| cx.draw_shaders[index].mapping.textures.iter().map(|t| t.id).collect::<Vec<_>>();
            let (apply, merged) = (ids(apply.index), ids(merged.index));
            assert_eq!(apply.len(), SSR_APPLY_TEXTURES);
            assert_eq!(apply[SSR_APPLY_TEXTURES - 2..], [live_id!(mirror_color), live_id!(mirror_depth)]);
            assert_eq!(merged[SSR_APPLY_TEXTURES..], [live_id!(fog_tex), live_id!(fog_depth)]);
            check_program!(vm, DrawSceneTexture, draw_super.draw_vars);
            check_program!(vm, DrawScenePbr, skinned.draw_vars);
            check_program!(vm, DrawSceneSkinned, draw_vars);
            check_program!(vm, DrawSceneSkinnedGpu, draw_vars);
            check_program!(vm, DrawSceneTerrain, draw_vars);
        });
    }

    /// The occlusion rides the ORM's red (texture_pack.rs), so the PBR and
    /// skin lanes' freed slot holds the light cookie atlas in its place: no
    /// slot more. Every lit lane wears the weather and reads the cookies.
    #[test]
    fn the_cookie_atlas_takes_the_occlusion_slot_and_the_lanes_wear_the_weather() {
        with_vm(|vm| {
            let lanes = [
                ("DrawScenePbr", DrawScenePbr::script_new_with_default(vm).skinned.draw_vars.shader_id_in(vm)),
                ("DrawSceneSkinnedGpu", DrawSceneSkinnedGpu::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
                ("DrawSceneCity", DrawSceneCity::script_new_with_default(vm).pbr.skinned.draw_vars.shader_id_in(vm)),
                ("DrawSceneTerrain", DrawSceneTerrain::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
            ];
            for (name, id) in lanes {
                let textures = &vm.cx().draw_shaders[id.expect("registered").index].mapping.textures;
                let at = |id: LiveId| textures.iter().position(|t| t.id == id);
                assert!(at(live_id!(occlusion_map)).is_none(), "{name}: no occlusion slot");
                let cookie = at(live_id!(cookie_atlas)).unwrap_or_else(|| panic!("{name}: the cookie atlas"));
                if name != "DrawSceneTerrain" {
                    assert_eq!(Some(cookie + 1), at(live_id!(emissive_map)), "{name}: the atlas sits where the occlusion map did");
                }
            }
            let programs = [
                ("DrawScenePbr", true, script_eval!(vm, { mod.draw.DrawScenePbr })),
                ("DrawSceneSkinnedGpu", true, script_eval!(vm, { mod.draw.DrawSceneSkinnedGpu })),
                ("DrawSceneCity", true, script_eval!(vm, { mod.draw.DrawSceneCity })),
                ("DrawSceneTerrain", true, script_eval!(vm, { mod.draw.DrawSceneTerrain })),
                ("DrawSceneCube", false, script_eval!(vm, { mod.draw.DrawSceneCube })),
                ("DrawSceneSkinned", false, script_eval!(vm, { mod.draw.DrawSceneSkinned })),
            ];
            for (name, cookies, value) in programs {
                let program = value.as_object().unwrap_or_else(|| panic!("{name} declared"));
                let compiled = crate::shaders::compile_scene_webgl2(vm, program, name);
                let view = compiled.view();
                assert!(view.glsl_fragment.contains("weather_at("), "{name}: wears the weather");
                assert_eq!(view.glsl_fragment.contains("caustic_gain("), cookies, "{name}: reads the sun's cookie and the caustics");
            }
        });
    }

    /// The fog's lamp shadow with the atlas read as a float texture
    /// (`MAKEPAD_LOCAL_SHADOWS=legacy` and headless), which the hardware
    /// registration above replaces.
    #[test]
    fn fog_lamp_shadows_compile_against_a_float_atlas() {
        use crate::volume_fog::DrawVolumeFogMarch;
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw:mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            makepad_render_graph::pass_stdlib(vm);
            crate::local_shadows::sampling::script_mod(vm);
            crate::clustered::script_mod(vm);
            crate::cookies::script_mod(vm);
            crate::fast_gi::script_mod(vm);
            crate::shaders::csm::script_mod(vm);
            crate::volume_fog::script_mod(vm);
            check_program!(vm, DrawVolumeFogMarch, draw_super.draw_vars);
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
        });
    }

    /// The skin lane declares the IBL atlas on a named slot past every
    /// numbered binding, inside the budgets the PBR lane is held to, with
    /// the flag off until the renderer binds an environment.
    #[test]
    fn the_skin_lane_carries_the_ibl_slot_inside_its_budgets_and_off_by_default() {
        with_vm(|vm| {
            let mut skin = DrawSceneSkinnedGpu::script_new_with_default(vm);
            let id = skin.draw_vars.shader_id_in(vm).expect("registered skin shader");
            let cx = vm.cx();
            let mapping = &cx.draw_shaders[id.index].mapping;
            let textures = &mapping.textures;
            assert!(textures.len() <= skin.draw_vars.texture_slots.len(), "skin exceeds the combined texture bindings");
            assert!(textures.iter().filter(|t| t.id != live_id!(morph_map)).count() <= 16, "skin exceeds the WebGL2 fragment texture budget");
            // The numbered bindings draw_skinned_inner writes keep their slots.
            assert_eq!(textures[0].id, live_id!(tex));
            assert_eq!(textures[1].id, live_id!(joint_tex));
            assert_eq!(textures[2].id, live_id!(ao_map));
            assert_eq!(textures[3].id, live_id!(light_map));
            assert_eq!(textures[4].id, live_id!(top_map));
            assert_eq!(textures[5].id, live_id!(csm_map));
            let detail = textures.iter().position(|t| t.id == live_id!(detail_map)).expect("the IBL atlas slot");
            assert!(detail > 5, "the atlas binds by name, past the numbered slots");
            assert_eq!(textures.last().map(|t| t.id), Some(live_id!(morph_map)), "morph_map stays the last texture");
            let flag = mapping.dyn_uniforms.inputs.iter().find(|i| i.id == live_id!(ibl_ctl)).expect("the ibl_ctl uniform");
            assert!(skin.draw_vars.dyn_uniforms[flag.offset..flag.offset + flag.slots].iter().all(|v| *v == 0.0), "IBL is off until the renderer binds an environment");
            // The flag's four floats lie inside the draw's uniform block,
            // which is as big as the shader's uniforms (DrawVars::dyn_uniforms
            // is sized to mapping.dyn_uniforms.total_slots when the shader
            // binds), and the block stays under the most a GL / WebGL 2
            // uniform block is guaranteed (DRAW_CALL_MAX_UNIFORM_FLOATS).
            assert!(flag.offset + flag.slots <= skin.draw_vars.dyn_uniforms.len(), "ibl_ctl lies outside the draw call's uniform block");
            assert!(mapping.dyn_uniforms.total_slots <= DRAW_CALL_MAX_UNIFORM_FLOATS, "skin exceeds the draw call's uniform budget: {} of {}", mapping.dyn_uniforms.total_slots, DRAW_CALL_MAX_UNIFORM_FLOATS);
        });
    }

    /// The surface path lowers with the IBL lookups on the backends the
    /// compile list emits source for, and takes them only under the lane's
    /// switch: along its reflection and along its normal, the coat along
    /// its own reflection.
    #[test]
    fn the_skin_lane_lowers_with_the_ibl_lookups() {
        with_vm(|vm| {
            for (name, result) in [
                ("skin GLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneSkinnedGpu, "glsl", false)})),
                ("skin HLSL", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawSceneSkinnedGpu, "hlsl", false)})),
            ] {
                let source = test_source(&vm.heap().string_with(result, |_heap, value| value.to_string()).unwrap());
                assert!(!source.starts_with("ERRORS:"), "{name}: {source}");
                assert!(source.contains("mat_ibl_lookup") && source.contains("mat_ibl_ambient"), "{name}: the IBL lookups are in the surface path");
                assert!(source.contains("detail_map"), "{name}: the atlas is sampled");
                assert!(source.contains("cluster_lights"), "{name}: the clustered lights stay");
                // The lane takes both lookups through render-material's
                // lane functions, which carry its control (ibl_ctl): the
                // lane's scale on the reflection and on the fill (y), and
                // the fill from the map only while the switch is set (z),
                // else the fill the lane had (an authored ambient).
                let reflection = lowered_fn_body(&source, "mat_ibl_lane_sky_env_lit").unwrap_or_else(|| panic!("{name}: no lane reflection lookup"));
                assert!(reflection.contains("mat_ibl_lookup(p_r, p_rough)") && reflection.contains("ibl_ctl.y"), "{name}: the reflection lookup carries the lane's scale: {reflection}");
                assert!(reflection.contains("key_spec.y") && reflection.contains("p_vis"), "{name}: the reflection takes the key's share out by the lobe's visibility, only with a Map key: {reflection}");
                assert!(reflection.contains("key_tint"), "{name}: the reflection uses the key's colour and measured fit: {reflection}");
                assert!(reflection.contains("l_e.xyz - ((l_d * l_lum) * l_kk)"), "{name}: the removal is the exact-at-zero form e - (d L) kk: {reflection}");
                let fill = lowered_fn_body(&source, "mat_ibl_lane_ambient").unwrap_or_else(|| panic!("{name}: no lane fill lookup"));
                assert!(fill.contains("mat_ibl_ambient(p_n, p_a) * ") && fill.contains("ibl_ctl.y"), "{name}: the fill lookup carries the lane's scale: {fill}");
                assert!(fill.contains("ibl_ctl.z > 0.5") && fill.contains("return p_a;"), "{name}: the fill is the map's only while the switch is set, else the lane's own: {fill}");
                // The surface path and the toy coat take them under the
                // lane's switch, pinned as text: no test draws a skinned
                // batch. The lookups are on while ibl_ctl.x is set, in the
                // surface path and in the coat and nowhere else (the lane
                // functions test z). Under it the surface path reflects the
                // map along its reflection at its lobes' (anti-aliased)
                // roughness, then fills along its bent normal over the fill it
                // had, and the block
                // ends; the coat reflects the map along its own reflection
                // as a lacquer (0.03), and nothing else.
                let pixel = lowered_fn_body(&source, "pixel").unwrap_or_else(|| panic!("{name}: no pixel function"));
                let coat = lowered_fn_body(&source, "toy_coat").unwrap_or_else(|| panic!("{name}: no toy coat"));
                // GLSL and HLSL name a uniform and a function alike
                // (`uni_<name>`, `io_<name>`).
                let (switch, f) = ("if ((uni_ibl_ctl.x > 0.5)) {", "io_");
                assert_eq!(source.matches("ibl_ctl.x > 0.5").count(), 2, "{name}: the switch set turns the lookups on, once in the surface path and once in the coat");
                assert!(pixel.contains(&format!("{switch}\nl_environment = {f}mat_ibl_lane_sky_env_local(")) && pixel.contains("normalize(l_reflection), l_r_spec, l_sun_vis);\n"), "{name}: under the switch the surface reflects the map (and the local probes holding it) along its reflection, at its lobes' roughness, with its lobe's visibility: {pixel}");
                let local = lowered_fn_body(&source, "mat_ibl_lane_sky_env_local").unwrap_or_else(|| panic!("{name}: no local reflection lookup"));
                assert!(local.contains("mat_local_probe_lookup(") && local.contains("mat_ibl_lane_sky_env_lit("), "{name}: the local reflection takes the probes, then the map for the weight they leave: {local}");
                assert!(source.contains("ibl_active_probes"), "{name}: the lane reads the probes the renderer names");
                assert!(pixel.contains(&format!("\nl_fill = {f}mat_ibl_lane_ambient(l_n_amb, l_fill);\n}}\n")), "{name}: under the switch the surface fills from the map along its bent normal, over the fill it had, and the block ends: {pixel}");
                assert!(coat.contains(&format!("{switch}\nl_env = {f}mat_ibl_lane_sky_env_lit(normalize(l_r), 0.03, p_sun_vis);\n}}\n")), "{name}: under the switch the coat reflects the map along its own reflection, as a lacquer, with its glint's visibility: {coat}");
                // Nothing in the lane's pixel stage takes a raw lookup.
                for (stage, body) in [("pixel", &pixel), ("toy_coat", &coat)] {
                    assert!(!body.contains("io_mat_ibl_sky_env(") && !body.contains("io_mat_ibl_ambient("), "{name}: {stage} takes a lookup at the map's raw scale");
                }
            }
        });
    }

    /// Every model and caster lane, the analytic sky dome, the held view
    /// model and the particles read their instance record as WebGL2 vertex
    /// attributes. Past 16
    /// attributes or a 255-byte record the browser fetches the whole record
    /// from the instance data texture on every vertex (and mirrors the slab
    /// into it), which is what the morph weight lanes once caused. (Custom
    /// materials add uniforms only: DrawScenePbr's record.)
    #[test]
    fn model_and_caster_lanes_keep_instances_in_webgl2_attributes() {
        with_vm(|vm| {
            let programs = [
                ("DrawSceneSkinned", script_eval!(vm, { mod.draw.DrawSceneSkinned })),
                ("DrawScenePbr", script_eval!(vm, { mod.draw.DrawScenePbr })),
                ("DrawSceneSplat", script_eval!(vm, { mod.draw.DrawSceneSplat })),
                ("DrawSceneCity", script_eval!(vm, { mod.draw.DrawSceneCity })),
                ("DrawSceneGrass", script_eval!(vm, { mod.draw.DrawSceneGrass })),
                ("DrawSceneFoliageLit", script_eval!(vm, { mod.draw.DrawSceneFoliageLit })),
                ("DrawSceneImpostor", script_eval!(vm, { mod.draw.DrawSceneImpostor })),
                ("DrawSceneSkinnedGpu", script_eval!(vm, { mod.draw.DrawSceneSkinnedGpu })),
                ("DrawLmRigidDepth", script_eval!(vm, { mod.draw.DrawLmRigidDepth })),
                ("DrawLmRigidDepthCutout", script_eval!(vm, { mod.draw.DrawLmRigidDepthCutout })),
                ("DrawLmSunDepth", script_eval!(vm, { mod.draw.DrawLmSunDepth })),
                ("DrawLmSunDepthSkinned", script_eval!(vm, { mod.draw.DrawLmSunDepthSkinned })),
                ("DrawLmLampDepth", script_eval!(vm, { mod.draw.DrawLmLampDepth })),
                ("DrawSceneSkyAnalytic", script_eval!(vm, { mod.draw.DrawSceneSkyAnalytic })),
                ("DrawSceneViewModel", script_eval!(vm, { mod.draw.DrawSceneViewModel })),
                ("DrawSceneVfx", script_eval!(vm, { mod.draw.DrawSceneVfx })),
            ];
            for (name, value) in programs {
                let program = value.as_object().unwrap_or_else(|| panic!("{name} declared"));
                let compiled = crate::shaders::compile_scene_webgl2(vm, program, name);
                let view = compiled.view();
                let info = view.glsl.unwrap_or_else(|| panic!("{name}: WebGL2 sources")).info();
                if name == "DrawLmRigidDepthCutout" {
                    assert_eq!(info.instance_slots, 16, "mask state must stay off the transform rows");
                    assert!(view.glsl_fragment.contains("discard;"), "the masked draw cuts alpha");
                    assert!(view.glsl_vertex.contains("card_view("), "stand-ins share the directional projection");
                }
                if name == "DrawLmRigidDepth" {
                    assert_eq!(info.instance_slots, 16, "only the transform is per caster");
                    assert!(!view.glsl_fragment.contains("discard"), "inside casters retain early depth rejection");
                }
                assert_eq!(info.instance_fetch_from, None, "{name}: {} instance floats leave the attributes", info.instance_slots);
                assert!(!view.glsl_vertex.contains("mp_inst_data"), "{name}: the vertex stage reads the instance data texture");
            }
        });
    }
}

#[cfg(test)]
mod lm_soft_tests {
    use super::LM_SUN_SOFT;

    /// Every atlas sampler must decode the sun SDF through the SAME window,
    /// or the penumbra differs per material (a cube's shadow edge softer
    /// than the terrain's beside it). Scans the shader source for the
    /// decode idiom and pins each site to [`LM_SUN_SOFT`].
    #[test]
    fn every_sampler_decodes_the_same_penumbra_window() {
        let src = crate::shaders::SHADER_SOURCE;
        let expect = format!("smoothstep({}, {}, ", LM_SUN_SOFT.0, LM_SUN_SOFT.1);
        let mut sites = 0;
        for line in src.lines() {
            // The decode idiom: a smoothstep whose LAST argument is the
            // atlas A channel (`, lm.w)` / `, lmg.w)`) — the shadow-top
            // height compares also smoothstep near `v_lmg.w` but take it
            // as the edge argument, not the sample.
            if line.contains("smoothstep(")
                && (line.contains(", lm.w)") || line.contains(", lmg.w)"))
            {
                assert!(
                    line.contains(&expect),
                    "atlas decode window drifted from LM_SUN_SOFT {:?}: {}",
                    LM_SUN_SOFT,
                    line.trim()
                );
                sites += 1;
            }
        }
        assert!(
            sites >= 5,
            "expected the cube/skinned/skinned-gpu/terrain samplers, found {sites}"
        );
    }

    /// DrawLmTop's lit gate must sit at the decode window's TOP edge: a
    /// texel the window darkens AT ALL (outer penumbra included) needs a
    /// blocker height in the top plane, or that fringe shadows dynamics at
    /// any altitude (the Realtime "road shadows the villagers" mechanism).
    #[test]
    fn top_plane_lit_gate_matches_the_window_edge() {
        let src = crate::shaders::SHADER_SOURCE;
        // Needle assembled in two halves so this test's own source lines
        // never match the scan (the first test dodges the same trap by
        // splitting its needle across lines).
        let gate = format!("if lm_a{}", " >= ");
        let expect = format!("{}{} {{", gate, LM_SUN_SOFT.1);
        let mut sites = 0;
        for line in src.lines() {
            if line.contains(&gate) {
                assert!(
                    line.contains(&expect),
                    "DrawLmTop lit gate drifted from LM_SUN_SOFT.1 {}: {}",
                    LM_SUN_SOFT.1,
                    line.trim()
                );
                sites += 1;
            }
        }
        assert_eq!(sites, 1, "expected exactly the DrawLmTop gate");
    }
}

macro_rules! depth_morph_binding {
    ($kind:ty) => { impl $kind {
        /// The caster's morph source and weights: uniforms (`shaders/lm_depth.rs`),
        /// so a caster posed unlike the one before it opens its own draw item.
        pub(crate) fn set_morph(&mut self,cx:&mut Cx,morph:Option<&crate::asset_morph::DepthMorph>) {
            let control=morph.map_or(Vec4f::default(),|m|m.control);
            self.draw_vars.set_uniform(cx,live_id!(morph_ctl),&[control.x,control.y,control.z,control.w]);
            if let Some(morph)=morph {
                let ids=[live_id!(morph_weights0),live_id!(morph_weights1),live_id!(morph_weights2),live_id!(morph_weights3),
                    live_id!(morph_weights4),live_id!(morph_weights5),live_id!(morph_weights6),live_id!(morph_weights7)];
                for (id,w) in ids.into_iter().zip(&morph.weights) {
                    self.draw_vars.set_uniform(cx,id,&[w.x,w.y,w.z,w.w]);
                }
                if let Some(slot)=self.draw_vars.texture_slot(cx,live_id!(morph_map)) {
                    self.draw_vars.set_texture(slot,&morph.texture);
                }
            }
        }
    }};
}
depth_morph_binding!(DrawLmSunDepth);
depth_morph_binding!(DrawLmSunDepthSkinned);
depth_morph_binding!(DrawLmLampDepth);
