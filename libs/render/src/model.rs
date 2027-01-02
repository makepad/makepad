//! Static glTF/GLB props — the Kenney stock catalogue.
//!
//! A static mesh is a skinned one minus joints and weights, so this reuses
//! [`crate::skin`]'s container, JSON and accessor code rather than growing a
//! second parser that could drift from it. What differs is the baking: a prop
//! never animates, so each node's world transform is folded into its vertices
//! once at load and the whole model becomes one buffer with one draw.
//!
//! Kenney GLBs are NOT self-contained — every material points at an external
//! `Textures/colormap.png` shared by the entire pack. That is the reason a
//! whole pack draws in a single batch: same texture, so no state change.

use crate::skin::soft_deform::affine_normal;
use crate::skin::{ mat4_mul_point, oct_encode, trs_to_mat4, Accessors, JsonParser, NodeTrs, Val};
use makepad_draw::makepad_math::{Mat4f, Quat, Vec3f};
use makepad_gltf::VisualWheelMotion;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Floats per packed vertex — matches `geom.GameMeshVertex` and the skinned
/// stream, so both paths feed the same shader.
/// pos.xyz, packed normal, packed uv, packed colour+AO, packed AO-atlas uv.
///
/// Matches `geom.GameMeshVertexAo` — a separate POD from GameMeshVertex so
/// the shadow mesh, which shares that layout and has no AO, does not pay four
/// bytes a vertex for a lane it never reads.
///
/// The last float, the AO lane ([`AO_LANE`], `geom.ao_uv`), carries one of:
/// the AO-atlas chart (unorm16 x 2, [`pack_ao_uv`]; the lightmap reuses it),
/// a morph source index (a model with morph targets), a CAD element index
/// (the skinned lane's `elem_ctl`, a host's opt-in), or, on a primitive whose
/// paint material carries a band (a worn road part: `makepadSplat.band`),
/// its band coordinates from TEXCOORD_1 (unorm16 x 2, read only by the paint
/// lane: shaders/splat.rs `splat_band_coords`). A band never takes the lane
/// from an atlas or morphs: such a model keeps its AO and draws without the
/// band ([`PrimSpan::band`]). A primitive's `_MATERIAL_BYTES` (VEC4 UNSIGNED_BYTE):
/// four exact bytes per vertex that its material reads with `unpack4u8`; a part
/// of an aged material gets its placement there ([`gltf_ageing`]). An AO atlas,
/// morph indices or a road band take precedence over these bytes.
pub const MODEL_VERTEX_FLOATS: usize = 7;
/// The AO lane's float in a packed vertex ([`MODEL_VERTEX_FLOATS`]).
pub const AO_LANE: usize = 6;

/// A loaded prop: packed vertices ready for upload, plus where its texture
/// lives relative to the GLB.
pub struct StaticModel {
    /// Packed `geom.GameMeshVertex` floats: pos.xyz, oct-normal, f16 uv, unorm8 colour.
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    /// glTF image URI, e.g. `Textures/colormap.png`. Relative to the GLB.
    pub texture_uri: Option<String>,
    /// Base-color texture EMBEDDED in the GLB (image with a bufferView, the
    /// self-contained convention generated meshes use). Encoded PNG bytes;
    /// takes over when no external atlas is supplied.
    pub texture_png: Option<Vec<u8>>,
    /// Model-space bounds, for placing a prop on the ground without guessing.
    pub min: Vec3f,
    pub max: Vec3f,
    /// Per-primitive model-space bounds — the prop's own decomposition.
    ///
    /// Kenney authors a house as walls, roof, door frame and chimney, and a
    /// tree as trunk and canopy, so each primitive's box is a ready-made
    /// low-res collider part. One AABB round the whole prop would make a
    /// doorway solid and a canopy a wall you bump into from ten feet away —
    /// both feel worse than no collision at all.
    pub parts: Vec<(Vec3f, Vec3f)>,
    /// The model's baked shadow on flat ground (single-model bakes only) —
    /// consumed by the shadow-mesh layer per instance, never by the shader.
    pub ground_ao: Option<crate::ao_atlas::GroundAo>,
    /// One GPU draw per distinct embedded base-color image. Empty means the
    /// merged `vertices` + `texture_png` / `texture_uri` is the only layer
    /// (Kenney atlas, aomesh sidecar, single-tile mesh). World maps ship one
    /// PNG per tile; the walk viewer and the GPU thumbnailer both draw these
    /// through Renderer so they stay in lockstep.
    pub draw_layers: Vec<StaticDrawLayer>,
    /// The glTF material name shared by all primitives, or empty. A one-layer draw uses this name.
    pub material_name: Arc<str>,
    /// Single-layer Q3 / Unreal detail overlay (empty `draw_layers`).
    pub detail_png: Option<Vec<u8>>,
    pub detail_scale: [f32; 2],
    /// Vertex COLOR_0 is a baked lightmap (Q3 worlds). The walk shader
    /// must not multiply the analytic sun on top or inward vaults go black.
    pub prelit: bool,
    /// Rigid sub-meshes the game can drive between named states — doors,
    /// lifts, gates. Empty for every model that carries no `extras.states`
    /// node, which is every model that existed before this lane, so the
    /// static stream and every derived product are byte-identical for them.
    pub anim_parts: Vec<AnimPart>,
    /// Rigid sub-meshes whose pose is supplied by their owning game object
    /// every frame. The GLB declares a source-neutral connection name and
    /// measured pivot; the renderer never recognizes vendor node names.
    /// Vehicle wheels are the first consumer, but the lane is intentionally
    /// generic enough for any externally-driven rigid attachment.
    pub driven_parts: Vec<DrivenPart>,
    /// The map's sky surfaces, out of the static stream and drawn
    /// direction-mapped. `None` for anything with no `extras.kind == "sky"`
    /// node — again, every model that existed before this lane.
    pub sky: Option<SkyPart>,
    /// The map's liquid surfaces (water, slime, lava), drawn by the water
    /// renderer instead of the model shader. Their triangles stay in the
    /// static stream (collision and every triangle count a level walk
    /// checks still see them; a nukage floor is still a floor) and are
    /// copied here; the DRAWN stream leaves them out (`liquid_ranges`, and
    /// split layers skip their spans). Empty for anything without an
    /// `extras.liquid` node.
    pub liquids: Vec<LiquidSurface>,
    /// Index ranges of `indices` that are liquid triangles (not drawn).
    pub liquid_ranges: Vec<(usize, usize)>,
    /// The metallic-roughness half of the material the merged single-layer
    /// stream draws with — the counterpart of `texture_png`, read from the
    /// same primitive. Split models carry theirs per [`StaticDrawLayer`].
    pub pbr: PbrMaterial,
}

/// One liquid node of a level (`extras.liquid: true`): its name (the
/// source flat/texture, which says water, slime or lava), the damage it
/// declares, and its triangles in model space.
#[derive(Clone, Debug, Default)]
pub struct LiquidSurface {
    pub name: String,
    pub damage: f32,
    pub positions: Vec<[f32; 3]>,
    pub indices: Vec<u32>,
    pub min: Vec3f,
    pub max: Vec3f,
}

/// A node's liquid declaration: (name, damage) when `extras.liquid` is true.
fn liquid_of(node: &Val) -> Option<(String, f32)> {
    let extras = node.get("extras")?;
    let liquid = matches!(extras.get("liquid"), Some(Val::Bool(true)))
        || extras.get("liquid").and_then(Val::f64).unwrap_or(0.0) > 0.0;
    if !liquid {
        return None;
    }
    let name = extras
        .get("flat")
        .and_then(Val::str)
        .or_else(|| node.get("name").and_then(Val::str))
        .unwrap_or("water")
        .to_string();
    let damage = extras.get("damage").and_then(Val::f64).unwrap_or(0.0) as f32;
    Some((name, damage))
}

/// One textured subset of a [`StaticModel`]. Positions live in the packed
/// vertex stream; `uvs` stay raw so a CPU spawn preview can sample the same
/// wrap the GPU shader uses.
#[derive(Clone)]
pub struct StaticDrawLayer {
    /// The glTF material name, empty for an unnamed material or a merged stream.
    pub name: Arc<str>,
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    pub uvs: Vec<[f32; 2]>,
    pub texture_png: Option<Vec<u8>>,
    pub detail_png: Option<Vec<u8>>,
    pub detail_scale: [f32; 2],
    /// This layer's metallic-roughness half. The base-colour half is already
    /// baked into the vertex tint (see the `baseColorFactor` read above).
    pub pbr: PbrMaterial,
}

/// The metallic-roughness half of a glTF material, as the render lane reads
/// it. The base-colour half never reaches here: `baseColorFactor` is folded
/// into the vertex tint at parse time and `baseColorTexture` becomes the
/// layer's atlas.
///
/// Defaults are the glTF ones — **1.0 metallic, 1.0 roughness** — which is
/// deliberately NOT a sensible-looking material. A file that says nothing
/// about its surface says "fully rough metal" per spec, and pretending
/// otherwise here would silently disagree with every other glTF reader. What
/// keeps that from wrecking the picture is [`PbrMaterial::is_shiny`], which
/// is what actually routes a model onto the specular shader.
#[derive(Clone, Debug, PartialEq)]
pub struct PbrMaterial {
    pub surface: Option<std::sync::Arc<crate::material_surface::MaterialSurface>>,
    /// glTF `pbrMetallicRoughness.metallicFactor`.
    pub metallic: f32,
    /// glTF `pbrMetallicRoughness.roughnessFactor`.
    pub roughness: f32,
    /// `pbrMetallicRoughness.metallicRoughnessTexture`, embedded in the BIN
    /// chunk, carrying the material's occlusion in R (`gltf_material_orm`).
    /// glTF packs occlusion/roughness/metallic as R/G/B — the "ORM"
    /// convention — and the factors multiply the sampled channels.
    pub orm_png: Option<Vec<u8>>,
    /// The base-colour texture's glTF sampler says `magFilter: NEAREST`
    /// (9728): magnified texels draw as hard squares — the pixel-art look of
    /// the classic games' textures. Minification stays filtered.
    pub mag_nearest: bool,
    /// `KHR_materials_transmission`: 0..1.
    pub transmission: f32,
    /// `KHR_materials_ior`, at least 1.
    pub ior: f32,
    /// `KHR_materials_volume`: thickness in mesh units, 0 = a thin sheet.
    pub thickness: f32,
    /// What white light keeps after `attenuation_distance` metres inside.
    pub attenuation_color: Vec3f,
    /// Metres; infinity absorbs nothing.
    pub attenuation_distance: f32,
    /// `KHR_materials_diffuse_transmission`: the share of diffuse light that
    /// leaves through the far side of a thin sheet.
    pub subsurface: f32,
    pub subsurface_color: Vec3f,
    /// Perceptual roughness of the clear coat (its strength is
    /// `MaterialSurface::clearcoat`).
    pub clearcoat_roughness: f32,
    /// The weather's grip on it (`weather_mat`, shaders/weathering.rs):
    /// porosity and wear 0..1, negative where it sets none.
    pub weathering: [f32; 4],
    /// The weather it has stood in (`ageing`, shaders/weathering.rs): streaks,
    /// grime and damp 0..1, and metres of splash-back. Only a part whose AO
    /// lane carries its placement has any.
    pub ageing: [f32; 4],
}

impl Default for PbrMaterial {
    fn default() -> Self {
        Self {
            metallic: 1.0, roughness: 1.0, orm_png: None, surface: None, mag_nearest: false,
            transmission: 0.0, ior: 1.5, thickness: 0.0, attenuation_color: vec3f(1.0, 1.0, 1.0), attenuation_distance: f32::INFINITY,
            subsurface: 0.0, subsurface_color: vec3f(1.0, 1.0, 1.0), clearcoat_roughness: 0.03,
            weathering: [-1.0, -1.0, 0.0, 0.0], ageing: [0.0; 4],
        }
    }
}

impl PbrMaterial {
    /// Does this material carry any SHININESS information?
    ///
    /// This is the routing question, not a physics one. Two facts about real
    /// files decide it:
    ///
    /// * Almost every exporter writes the glTF defaults verbatim, so
    ///   `metallic 1 / roughness 1` is overwhelmingly "the author said
    ///   nothing", not "this is a rough steel ball". 4607 of the GLBs in this
    ///   checkout say exactly that. Shading them as metal would delete their
    ///   diffuse colour and, with no environment map to reflect, leave them
    ///   near black — a far worse lie than the matte look they have today.
    /// * A roughness BELOW 1, or a metallic-roughness texture, is something
    ///   an author had to type. That is the signal.
    ///
    /// So: a map, or a roughness the file actually narrowed. Everything else
    /// keeps the existing diffuse shader, unchanged.
    pub fn is_shiny(&self) -> bool {
        self.surface.is_some() || self.orm_png.is_some() || self.roughness < 0.99 || self.has_optics()
    }

    /// Whether any glass, sheet or coat-roughness term differs from its default.
    pub fn has_optics(&self) -> bool {
        let white = vec3f(1.0, 1.0, 1.0);
        self.transmission != 0.0 || self.ior != 1.5 || self.thickness != 0.0 || self.attenuation_color != white
            || self.attenuation_distance != f32::INFINITY || self.subsurface != 0.0 || self.subsurface_color != white
            || self.clearcoat_roughness != 0.03
    }
}

/// Material `index`'s glass, sheet and coat-roughness terms over the defaults.
/// A value outside its range keeps the default and is logged.
fn gltf_material_optics(json: &Val, index: usize, into: &mut PbrMaterial) {
    let Some(material) = json.get("materials").and_then(|m| m.idx(index)) else { return };
    let extension = |name: &str| material.get("extensions").and_then(|e| e.get(name));
    let number = |owner: Option<&Val>, key: &str, valid: fn(f32) -> bool| -> Option<f32> {
        let value = owner?.get(key)?;
        match value.f64().map(|v| v as f32).filter(|v| v.is_finite() && valid(*v)) {
            Some(v) => Some(v),
            None => {
                makepad_draw::log!("model: material {index}: {key} is out of range; using the default");
                None
            }
        }
    };
    let triple = |owner: Option<&Val>, key: &str| -> Option<Vec3f> {
        let value = owner?.get(key)?;
        let channel = |i: usize| value.idx(i).and_then(Val::f64).map(|v| v as f32).filter(|v| v.is_finite());
        match (channel(0), channel(1), channel(2), value.idx(3)) {
            (Some(x), Some(y), Some(z), None) => Some(vec3f(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), z.clamp(0.0, 1.0))),
            _ => {
                makepad_draw::log!("model: material {index}: {key} needs three finite numbers; using the default");
                None
            }
        }
    };
    let any: fn(f32) -> bool = |_| true;
    let transmission = extension("KHR_materials_transmission");
    if let Some(v) = number(transmission, "transmissionFactor", any) { into.transmission = v.clamp(0.0, 1.0); }
    if let Some(v) = number(extension("KHR_materials_ior"), "ior", |v| v >= 1.0) { into.ior = v; }
    let volume = extension("KHR_materials_volume");
    if let Some(v) = number(volume, "thicknessFactor", |v| v >= 0.0) { into.thickness = v; }
    if let Some(v) = triple(volume, "attenuationColor") { into.attenuation_color = v; }
    if let Some(v) = number(volume, "attenuationDistance", |v| v > 0.0) { into.attenuation_distance = v; }
    let sheet = extension("KHR_materials_diffuse_transmission");
    if let Some(v) = number(sheet, "diffuseTransmissionFactor", any) { into.subsurface = v.clamp(0.0, 1.0); }
    if let Some(v) = triple(sheet, "diffuseTransmissionColorFactor") { into.subsurface_color = v; }
    let shading = material.get("extras").and_then(|e| e.get("makepadShading"));
    let coat = number(extension("KHR_materials_clearcoat"), "clearcoatRoughnessFactor", any)
        .or_else(|| number(shading, "clearcoat_roughness", any));
    // The raster coat keeps its 0.03 floor.
    if let Some(v) = coat { into.clearcoat_roughness = v.clamp(0.03, 1.0); }
    for (owner, key) in [
        (transmission, "transmissionTexture"), (volume, "thicknessTexture"),
        (sheet, "diffuseTransmissionTexture"), (sheet, "diffuseTransmissionColorTexture"),
        (extension("KHR_materials_clearcoat"), "clearcoatTexture"), (extension("KHR_materials_clearcoat"), "clearcoatRoughnessTexture"),
    ] {
        if owner.is_some_and(|o| o.get(key).is_some()) {
            makepad_draw::log!("model: material {index}: {key} is not supported; only its factor is used");
        }
    }
}

/// The extensions [`gltf_material_optics`] and the coat read.
const GLTF_OPTICS_EXTENSIONS: [&str; 5] = [
    "KHR_materials_transmission", "KHR_materials_ior", "KHR_materials_volume",
    "KHR_materials_diffuse_transmission", "KHR_materials_clearcoat",
];

/// Sampled rigid keyframes for one animated node: the node's ABSOLUTE local
/// TRS at each key time, in the node's own parent space.
///
/// glTF stores one sampler per animated channel, each with its own time grid.
/// Merging them into a single list of absolute poses is what lets the runtime
/// ask "where is this part at t" without carrying a channel evaluator: the
/// merge samples every channel at the UNION of their key times, so a LINEAR
/// clip is reproduced exactly at every authored key and interpolates linearly
/// between them, which is what the sampled form does too.
#[derive(Clone, Default)]
pub struct RigidClip {
    pub hierarchy:Option<std::sync::Arc<crate::asset_rigid::RigidHierarchy>>,
    /// Key times in seconds, ascending. Empty = no clip (part never moves).
    pub times: Vec<f32>,
    /// One absolute local TRS per entry in `times`.
    pub keys: Vec<NodeTrs>,
}

impl RigidClip {
    /// The clip's end time. 0 for an empty clip.
    pub fn duration(&self) -> f32 {
        self.times.last().copied().unwrap_or(0.0)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()&&self.hierarchy.is_none()
    }

    /// The pose at `t`, clamped to the clip's ends. Translation and scale
    /// lerp; rotation nlerps on the shorter arc — the same interpolation the
    /// skinned lane uses, so a rigid part and a bone agree.
    pub fn sample(&self, t: f32) -> NodeTrs {
        if self.keys.is_empty() {
            return NodeTrs::default();
        }
        let (k0, k1, f) = match self.times.iter().position(|kt| *kt > t) {
            Some(0) => (0, 0, 0.0),
            None => (self.times.len() - 1, self.times.len() - 1, 0.0),
            Some(k) => {
                let (t0, t1) = (self.times[k - 1], self.times[k]);
                let span = t1 - t0;
                (k - 1, k, if span > 0.0 { (t - t0) / span } else { 0.0 })
            }
        };
        let (a, b) = (self.keys[k0], self.keys[k1]);
        let lerp3 = |x: Vec3f, y: Vec3f| Vec3f {
            x: x.x + (y.x - x.x) * f,
            y: x.y + (y.y - x.y) * f,
            z: x.z + (y.z - x.z) * f,
        };
        NodeTrs {
            t: lerp3(a.t, b.t),
            s: lerp3(a.s, b.s),
            r: quat_nlerp(a.r, b.r, f),
        }
    }
}

/// Normalised lerp on the shorter arc. Local copy of the skinned lane's
/// `nlerp` (private there) so the rigid path does not depend on it.
fn quat_nlerp(a: Quat, mut b: Quat, f: f32) -> Quat {
    if a.x * b.x + a.y * b.y + a.z * b.z + a.w * b.w < 0.0 {
        b = Quat { x: -b.x, y: -b.y, z: -b.z, w: -b.w };
    }
    let q = Quat {
        x: a.x + (b.x - a.x) * f,
        y: a.y + (b.y - a.y) * f,
        z: a.z + (b.z - a.z) * f,
        w: a.w + (b.w - a.w) * f,
    };
    let len = (q.x * q.x + q.y * q.y + q.z * q.z + q.w * q.w).sqrt();
    if len > 1.0e-8 {
        Quat { x: q.x / len, y: q.y / len, z: q.z / len, w: q.w / len }
    } else {
        a
    }
}

/// One rigid, game-triggerable sub-mesh of a [`StaticModel`] — a door, a
/// lift, a gate.
///
/// # The GLB contract
///
/// A node becomes an anim part when BOTH hold:
/// * its `extras` carry a `states` array of names (`["closed","open"]`), and
/// * one glTF animation named EXACTLY like the node drives that node with a
///   `translation`, `rotation` or `scale` channel.
///
/// Everything else in the file flattens into the static stream as before, so
/// a file with no such node parses byte-identically to one parsed before this
/// existed. The node's own rest transform in the file is the pose the model
/// shows when nothing has been triggered; `extras.default` names which state
/// that is. State *i* maps to key time `times[i]` when the clip has one key
/// per state (the importer's shape: t=0 closed, t=end open), else to an even
/// spread over the clip.
///
/// # Spaces
///
/// `vertices` are in the ANIMATED NODE's own local space, so the part's model
/// -space matrix at clip time `t` is [`AnimPart::transform_at`] — the node's
/// parent chain times the sampled TRS. A placed instance draws it at
/// `instance.transform * transform_at(t)`.
pub struct AnimPart {
    /// The glTF node name — the handle the game triggers by (`door_1`).
    pub name: String,
    /// State names in clip order, from `extras.states`.
    pub states: Vec<String>,
    /// Index into `states` of `extras.default`; 0 when unnamed.
    pub default: usize,
    /// `extras.kind` verbatim (`door`), for a game that groups by behaviour.
    pub kind: Option<String>,
    /// Every other NUMERIC field of the node's `extras`, verbatim.
    pub numbers: BTreeMap<String, f32>,
    /// Every other STRING field of the node's `extras`, verbatim (`axis`).
    pub strings: BTreeMap<String, String>,
    /// Model-space matrix of everything ABOVE the animated node.
    pub parent: Mat4f,
    /// The node's authored rest TRS — the default pose, used when the clip
    /// is missing or a state cannot be resolved.
    pub rest: NodeTrs,
    pub clip: RigidClip,
    /// Packed `MODEL_VERTEX_FLOATS` vertices in node-local space. Same layout
    /// as [`StaticModel::vertices`]; the AO lanes are neutral (parts move, so
    /// nothing bakes them).
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    /// One entry per distinct texture, always at least one — the part draws
    /// through exactly the same layer machinery as the static stream.
    pub layers: Vec<StaticDrawLayer>,
    /// Node-local bounds of `vertices`.
    pub min: Vec3f,
    pub max: Vec3f,
}

impl AnimPart {
    pub fn duration(&self) -> f32 {
        self.clip.duration()
    }

    pub fn state_index(&self, name: &str) -> Option<usize> {
        self.states.iter().position(|s| s == name)
    }

    /// Clip time of state `i`. One key per state maps 1:1 (the importer's
    /// shape); anything else spreads the states evenly over the clip.
    pub fn state_time(&self, state: usize) -> f32 {
        let last = self.states.len().saturating_sub(1);
        let i = state.min(last);
        if self.clip.times.len() == self.states.len() {
            return self.clip.times[i];
        }
        if last == 0 {
            return 0.0;
        }
        self.duration() * (i as f32 / last as f32)
    }

    /// The part's model-space matrix at clip time `t`.
    pub fn transform_at(&self, t: f32) -> Mat4f {
        if let Some(hierarchy)=&self.clip.hierarchy{return hierarchy.transform(Some(t))}
        let trs = if self.clip.is_empty() {
            self.rest
        } else {
            self.clip.sample(t)
        };
        Mat4f::mul(&self.parent, &trs_to_mat4(&trs))
    }

    /// The authored rest pose's model-space matrix.
    pub fn rest_transform(&self) -> Mat4f {
        if let Some(hierarchy)=&self.clip.hierarchy{return hierarchy.transform(None)}
        Mat4f::mul(&self.parent, &trs_to_mat4(&self.rest))
    }

    /// Node-local collider boxes. A door is a slab, so the voxel pass usually
    /// answers with one or two boxes; a degenerate part falls back to its own
    /// AABB, which is never worse than nothing to collide with.
    pub fn collider_boxes(&self) -> Vec<(Vec3f, Vec3f)> {
        let boxes = voxel_boxes(&self.vertices, &self.indices, self.min, self.max);
        if boxes.is_empty() {
            vec![(self.min, self.max)]
        } else {
            boxes
        }
    }
}

/// One externally-driven rigid sub-mesh of a [`StaticModel`].
///
/// # GLB contract
///
/// A node whose `extras.kind` is `vehicle_wheel` leaves the flattened static
/// stream and must also declare:
///
/// * `connection`: stable engine-facing socket name,
/// * `pivot`: rotation centre in the marked node's local coordinates,
/// * `anchor`: the same centre in model coordinates,
/// * positive `radius` and `width`, in model units.
/// * optional `visual` steering gain/angle and model-space travel limits.
///
/// Where those values came from is an asset-import concern. Runtime code only
/// consumes this generic contract and supplies a complete model-space pose.
pub struct DrivenPart {
    pub connection: std::sync::Arc<str>,
    pub pivot: Vec3f,
    pub anchor: Vec3f,
    pub radius: f32,
    pub width: f32,
    /// Optional display pose limits, independent of physical wheel behavior.
    pub visual: Option<VisualWheelMotion>,
    /// Model-space matrix of everything above the marked node.
    pub parent: Mat4f,
    /// Authored local pose of the marked node.
    pub rest: NodeTrs,
    /// Packed node-local geometry, outside the static/AO stream.
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    pub layers: Vec<StaticDrawLayer>,
    pub min: Vec3f,
    pub max: Vec3f,
}

impl DrivenPart {
    pub fn rest_transform(&self) -> Mat4f {
        Mat4f::mul(&self.parent, &trs_to_mat4(&self.rest))
    }
}

/// How a sky surface's texture is addressed from a view ray.
///
/// The projection is the ENGINE the map came from, not a style knob: Doom
/// wraps a 256x128 strip four times around the compass, Quake counter-scrolls
/// two flattened-dome layers, Q3 authored a full environment. Each needs its
/// own direction-to-uv map, and getting it wrong reads instantly as a wrong
/// sky rather than as a subtle difference.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SkyProjection {
    /// `cylinder` — Doom/Duke: yaw wraps `repeat` times, pitch maps over the
    /// visible band and clamps at both ends.
    Cylinder,
    /// `quake_scroll` — two layers over Quake's 3x-stretched dome, scrolling
    /// at their own speeds; the front layer's alpha keys the back one through.
    QuakeScroll,
    /// `cube` — Q3-style full environment, sampled as its EQUIRECT twin (see
    /// [`SkyPart::images`]).
    Cube,
}

impl SkyProjection {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "cylinder" => Some(Self::Cylinder),
            "quake_scroll" => Some(Self::QuakeScroll),
            "cube" => Some(Self::Cube),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cylinder => "cylinder",
            Self::QuakeScroll => "quake_scroll",
            Self::Cube => "cube",
        }
    }

    /// The value the shader branches on (`sky_p.x`).
    pub fn code(&self) -> f32 {
        match self {
            Self::Cylinder => 1.0,
            Self::QuakeScroll => 2.0,
            Self::Cube => 3.0,
        }
    }
}

/// Doom's sky covers a fixed band of pitch rather than the whole hemisphere;
/// this is how much of a half-turn the texture's height spans. 0.5 puts the
/// top of the image at +45 degrees and the bottom at -45, which is the classic
/// look — a sky that fills the hemisphere reads as a flat ceiling.
pub const SKY_DEFAULT_V_SPAN: f32 = 0.5;

/// The map's sky surfaces: the faces the engine drew as "look through here",
/// kept out of the static stream and drawn direction-mapped instead.
///
/// # The GLB contract
///
/// A node counts as sky when its `extras.kind == "sky"`, or when it is NAMED
/// `sky` and carries an `extras.projection`. Its extras are:
///
/// * `projection`: `"cylinder"` | `"quake_scroll"` | `"cube"` (required — an
///   unknown value is ignored and the faces stay ordinary geometry, so a
///   newer importer never paints a wrong sky on an older engine).
/// * `repeat`: how many times the image wraps per 360 degrees (Doom: 4).
/// * `texture`: the source lump name (`SKY1`), carried for reporting only.
/// * `speeds`: scroll speed per layer, texture units per second
///   (`quake_scroll`: back then front, Quake's own 8 and 16).
/// * `v_span`: optional override of [`SKY_DEFAULT_V_SPAN`].
///
/// Every sky node in the file merges into ONE part (a map has many sky
/// brushes but one sky); the first node carrying a valid projection sets the
/// parameters.
pub struct SkyPart {
    pub projection: SkyProjection,
    /// Layer images as embedded PNG bytes, in layer order: `[cylinder]` and
    /// `[cube]` use image 0 alone, `quake_scroll` uses 0 as the back layer
    /// and 1 as the keyed front layer.
    ///
    /// Order comes from `extras.layers` (glTF TEXTURE indices) when present,
    /// else from the node's primitives' materials in primitive order. Six
    /// cube FACES are not sampled as a cubemap — the importer's equirect
    /// twin is what `Cube` reads, because the shader language here has no
    /// cube sampler and six bindings would cost every sky fragment.
    pub images: Vec<Vec<u8>>,
    pub repeat: f32,
    pub speeds: Vec<f32>,
    /// Static horizontal phase, texture units. The compass angle a map calls
    /// north is the engine's business, not this renderer's — without a knob
    /// the whole sky would be rotated and only the importer could tell.
    pub offset: f32,
    pub texture: Option<String>,
    pub v_span: f32,
    /// Packed `MODEL_VERTEX_FLOATS` vertices in MODEL space (the node
    /// transforms are baked in — sky faces never move).
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
    pub min: Vec3f,
    pub max: Vec3f,
}

impl SkyPart {
    /// Horizontal offset of layer `i` at `time` seconds, in texture units:
    /// the map's static phase plus however far that layer has scrolled.
    pub fn scroll(&self, layer: usize, time: f32) -> f32 {
        self.offset + self.speeds.get(layer).copied().unwrap_or(0.0) * time
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// Where a view ray lands in layer `layer`'s image — the CPU twin of
    /// `DrawSceneSkyMap`'s pixel stage, expression for expression.
    ///
    /// The shader is the one that runs; this exists because the mapping is
    /// the part that can be silently WRONG (a repeat count, a stretch, a
    /// hemisphere flip all still render a sky), and a GPU cannot be asked
    /// about it in a unit test. It also gives a CPU preview the same sky.
    ///
    /// `dir` need not be normalised. Returns uv in texture space, before
    /// wrapping — the sampler repeats.
    pub fn direction_uv(&self, dir: Vec3f, layer: usize, time: f32) -> [f32; 2] {
        let len = (dir.x * dir.x + dir.y * dir.y + dir.z * dir.z).sqrt();
        let d = if len > 1.0e-8 {
            Vec3f { x: dir.x / len, y: dir.y / len, z: dir.z / len }
        } else {
            Vec3f { x: 0.0, y: 0.0, z: 1.0 }
        };
        const INV_TAU: f32 = 0.159_154_94;
        const INV_PI: f32 = 0.318_309_89;
        match self.projection {
            SkyProjection::Cylinder => {
                let u = d.x.atan2(d.z) * INV_TAU * self.repeat + self.scroll(layer, time);
                let pitch = d.y.clamp(-1.0, 1.0).asin();
                let v = (0.5 - pitch * INV_PI / self.v_span.max(0.001)).clamp(0.0, 1.0);
                [u, v]
            }
            SkyProjection::QuakeScroll => {
                let stretched = Vec3f { x: d.x, y: d.y * 3.0, z: d.z };
                let l = 378.0
                    / (stretched.x * stretched.x
                        + stretched.y * stretched.y
                        + stretched.z * stretched.z)
                        .sqrt()
                        .max(0.0001);
                let scroll = self.scroll(layer, time);
                [
                    (scroll + stretched.x * l) * 0.007_812_5,
                    (scroll + stretched.z * l) * 0.007_812_5,
                ]
            }
            SkyProjection::Cube => {
                let u = d.x.atan2(d.z) * INV_TAU + 0.5 + self.scroll(layer, time);
                let v = (d.y.clamp(-1.0, 1.0).acos() * INV_PI).clamp(0.001, 0.999);
                [u, v]
            }
        }
    }
}

/// Boxes below this fraction of the model's largest dimension are decoration
/// — door handles, window frames, chimney pots. Colliding with them is worse
/// than ignoring them: they add cost and snag a walker on nothing.
const PART_MIN_FRACTION: f32 = 0.10;
/// "Low-res" is the point. A handful of boxes captures a house; thirty
/// captures its trim and feels no different to walk into.
const PART_MAX: usize = 8;

/// Triangle-AABB overlap, Akenine-Moller separating axis test. The box is
/// (centre, half). Exact — a diagonal brace only fills the cells its plane
/// truly passes through, which is what keeps voxel colliders from smearing
/// slopes and cross-braces into solid walls.
fn vec3f(x: f32, y: f32, z: f32) -> Vec3f {
    Vec3f { x, y, z }
}

fn tri_box_overlap(c: Vec3f, h: Vec3f, a: Vec3f, b: Vec3f, v: Vec3f) -> bool {
    let v0 = a - c;
    let v1 = b - c;
    let v2 = v - c;
    let e0 = v1 - v0;
    let e1 = v2 - v1;
    let e2 = v0 - v2;
    let axis = |ax: f32, ay: f32, az: f32| -> bool {
        let p0 = ax * v0.x + ay * v0.y + az * v0.z;
        let p1 = ax * v1.x + ay * v1.y + az * v1.z;
        let p2 = ax * v2.x + ay * v2.y + az * v2.z;
        let r = h.x * ax.abs() + h.y * ay.abs() + h.z * az.abs();
        let lo = p0.min(p1).min(p2);
        let hi = p0.max(p1).max(p2);
        lo > r || hi < -r
    };
    // 9 cross-product axes.
    if axis(0.0, -e0.z, e0.y) || axis(0.0, -e1.z, e1.y) || axis(0.0, -e2.z, e2.y) {
        return false;
    }
    if axis(e0.z, 0.0, -e0.x) || axis(e1.z, 0.0, -e1.x) || axis(e2.z, 0.0, -e2.x) {
        return false;
    }
    if axis(-e0.y, e0.x, 0.0) || axis(-e1.y, e1.x, 0.0) || axis(-e2.y, e2.x, 0.0) {
        return false;
    }
    // Box face axes.
    if v0.x.min(v1.x).min(v2.x) > h.x || v0.x.max(v1.x).max(v2.x) < -h.x {
        return false;
    }
    if v0.y.min(v1.y).min(v2.y) > h.y || v0.y.max(v1.y).max(v2.y) < -h.y {
        return false;
    }
    if v0.z.min(v1.z).min(v2.z) > h.z || v0.z.max(v1.z).max(v2.z) < -h.z {
        return false;
    }
    // Triangle plane vs box.
    let n = Vec3f {
        x: e0.y * e2.z - e0.z * e2.y,
        y: e0.z * e2.x - e0.x * e2.z,
        z: e0.x * e2.y - e0.y * e2.x,
    };
    let r = h.x * n.x.abs() + h.y * n.y.abs() + h.z * n.z.abs();
    let d = n.x * v0.x + n.y * v0.y + n.z * v0.z;
    d.abs() <= r
}

impl StaticModel {
    /// A low-res multi-box collider derived from the prop's own primitives.
    ///
    /// Returned in model space, so the caller scales and offsets them exactly
    /// as it does the visual instance. Boxes are dropped if they are tiny
    /// relative to the model, merged when they nearly coincide, and capped —
    /// the aim is a collider that *feels* right, not one that is exact.
    /// Collider boxes derived from the TRIANGLES, not the primitive AABBs.
    ///
    /// Measured against the real kits (see `real_asset_tests`), per-primitive
    /// decomposition is a fiction: most Kenney tiles arrive as ONE merged
    /// primitive, so its AABB is the whole tile and its "parts" carry no
    /// structure. The player then runs through gallows legs and cannot jump
    /// onto a platform deck, in every game mode at once — colliders are the
    /// one physics world. This voxelizes the mesh (triangle-box SAT, not
    /// triangle-AABB, so diagonal braces do not smear into solid walls) and
    /// greedily merges filled cells into boxes: legs, decks, walls and
    /// openings all come out where the art put them.
    pub fn voxel_collider_boxes(&self) -> Vec<(Vec3f, Vec3f)> {
        voxel_boxes(&self.vertices, &self.indices, self.min, self.max)
    }
}

/// [`StaticModel::voxel_collider_boxes`] over any packed stream — the model's
/// own, or one [`AnimPart`]'s. Free-standing because a door is collided with
/// exactly like a wall, and duplicating the voxelizer for it would let the
/// two drift.
pub(crate) fn voxel_boxes(
    vertices: &[f32],
    indices: &[u32],
    min: Vec3f,
    max: Vec3f,
) -> Vec<(Vec3f, Vec3f)> {
    voxel_boxes_of(
        |i| {
            let o = i as usize * MODEL_VERTEX_FLOATS;
            Vec3f {
                x: vertices[o],
                y: vertices[o + 1],
                z: vertices[o + 2],
            }
        },
        indices,
        min,
        max,
    )
}

/// [`voxel_boxes`] over vertex positions given by `vp` (by index).
pub(crate) fn voxel_boxes_of(
    vp: impl Fn(u32) -> Vec3f,
    indices: &[u32],
    min: Vec3f,
    max: Vec3f,
) -> Vec<(Vec3f, Vec3f)> {
    {
        let size = max - min;
        let span = size.x.max(size.y).max(size.z);
        if span <= 0.0 || indices.len() < 3 {
            return Vec::new();
        }
        // ~24 cells across the longest side resolves a stair step and keeps a
        // corridor wall one cell thin; the floor keeps degenerate axes sane.
        let cell = (span / 24.0).max(0.05);
        let dims = [
            ((size.x / cell).ceil() as usize).clamp(1, 32),
            ((size.y / cell).ceil() as usize).clamp(1, 32),
            ((size.z / cell).ceil() as usize).clamp(1, 32),
        ];
        let cs = [
            size.x / dims[0] as f32,
            size.y / dims[1] as f32,
            size.z / dims[2] as f32,
        ];
        // Per-cell TIGHT bounds, not booleans: a box snapped to cell edges
        // sits up to half a cell away from the art (a metre-wide cell on a
        // big room tile — the player visibly waded into a pole before the
        // wall answered). Cells vote on topology; the emitted box hugs the
        // triangles.
        let mut filled: Vec<Option<(Vec3f, Vec3f)>> =
            vec![None; dims[0] * dims[1] * dims[2]];
        let at = |x: usize, y: usize, z: usize| x + dims[0] * (y + dims[1] * z);
        for tri in indices.chunks_exact(3) {
            let (a, b, c) = (vp(tri[0]), vp(tri[1]), vp(tri[2]));
            let tlo = vec3f(
                a.x.min(b.x).min(c.x),
                a.y.min(b.y).min(c.y),
                a.z.min(b.z).min(c.z),
            );
            let thi = vec3f(
                a.x.max(b.x).max(c.x),
                a.y.max(b.y).max(c.y),
                a.z.max(b.z).max(c.z),
            );
            let cell_range = |lo: f32, hi: f32, min: f32, cw: f32, n: usize| {
                let s = (((lo - min) / cw).floor() as isize).clamp(0, n as isize - 1) as usize;
                let e = (((hi - min) / cw).ceil() as isize).clamp(1, n as isize) as usize;
                (s, e)
            };
            let (x0, x1) = cell_range(tlo.x, thi.x, min.x, cs[0], dims[0]);
            let (y0, y1) = cell_range(tlo.y, thi.y, min.y, cs[1], dims[1]);
            let (z0, z1) = cell_range(tlo.z, thi.z, min.z, cs[2], dims[2]);
            for zi in z0..z1 {
                for yi in y0..y1 {
                    for xi in x0..x1 {
                        let centre = vec3f(
                            min.x + (xi as f32 + 0.5) * cs[0],
                            min.y + (yi as f32 + 0.5) * cs[1],
                            min.z + (zi as f32 + 0.5) * cs[2],
                        );
                        let half = vec3f(cs[0] * 0.5, cs[1] * 0.5, cs[2] * 0.5);
                        if !tri_box_overlap(centre, half, a, b, c) {
                            continue;
                        }
                        // Tight bounds: triangle AABB clamped to this cell.
                        let cell_lo = centre - half;
                        let cell_hi = centre + half;
                        let lo = vec3f(
                            tlo.x.max(cell_lo.x),
                            tlo.y.max(cell_lo.y),
                            tlo.z.max(cell_lo.z),
                        );
                        let hi = vec3f(
                            thi.x.min(cell_hi.x),
                            thi.y.min(cell_hi.y),
                            thi.z.min(cell_hi.z),
                        );
                        let e = &mut filled[at(xi, yi, zi)];
                        *e = Some(match *e {
                            None => (lo, hi),
                            Some((plo, phi)) => (
                                vec3f(
                                    plo.x.min(lo.x),
                                    plo.y.min(lo.y),
                                    plo.z.min(lo.z),
                                ),
                                vec3f(
                                    phi.x.max(hi.x),
                                    phi.y.max(hi.y),
                                    phi.z.max(hi.z),
                                ),
                            ),
                        });
                    }
                }
            }
        }
        // Greedy merge: grow a run along x, widen it in z, thicken in y.
        let mut consumed = vec![false; filled.len()];
        let mut out = Vec::new();
        let is_on = |f: &Vec<Option<(Vec3f, Vec3f)>>, c: &Vec<bool>, i: usize| {
            f[i].is_some() && !c[i]
        };
        // A model THINNER THAN ONE CELL gets a single layer of cells in y, and
        // then a cell's tight top is the only height the grid records. The
        // emitted box takes the UNION of its cells, so merging columns that
        // end at different heights raises the whole run to the tallest one.
        //
        // That is the floating-car bug, exactly. A Kenney city road tile is
        // 1 x 0.02 x 1 — carriageway at y = 0.01, sidewalk at y = 0.02 — and
        // came out as ONE box (-.5,0,-.5)..(.5,0.02,.5): the kerb, spread
        // over the road. A car parked on one measured its contact patch at
        // -11.840 with the road drawn at -11.910: 7 cm of air under tyres
        // whose suspension was exact to 0.2 mm. It was standing on a kerb
        // that covered the carriageway.
        //
        // So on a flat tile a run only grows across columns that END at the
        // same height, to within an eighth of the tile's own thickness —
        // finer than any kit's kerb, coarse enough that a bumpy tile still
        // merges into one box. Taller models are untouched: with more than
        // one layer, occupancy already carries the height.
        let flat_tile = dims[1] == 1;
        let top_band = (size.y / 8.0).max(1.0e-6);
        let joins = |f: &Vec<Option<(Vec3f, Vec3f)>>, seed: usize, i: usize| {
            if !flat_tile {
                return true;
            }
            match (f[seed], f[i]) {
                (Some((_, a)), Some((_, b))) => (a.y - b.y).abs() <= top_band,
                _ => false,
            }
        };
        for zi in 0..dims[2] {
            for yi in 0..dims[1] {
                for xi in 0..dims[0] {
                    let seed = at(xi, yi, zi);
                    if !is_on(&filled, &consumed, seed) {
                        continue;
                    }
                    let mut x1 = xi + 1;
                    while x1 < dims[0]
                        && is_on(&filled, &consumed, at(x1, yi, zi))
                        && joins(&filled, seed, at(x1, yi, zi))
                    {
                        x1 += 1;
                    }
                    let mut z1 = zi + 1;
                    'z: while z1 < dims[2] {
                        for x in xi..x1 {
                            if !is_on(&filled, &consumed, at(x, yi, z1))
                                || !joins(&filled, seed, at(x, yi, z1))
                            {
                                break 'z;
                            }
                        }
                        z1 += 1;
                    }
                    let mut y1 = yi + 1;
                    'y: while y1 < dims[1] {
                        for z in zi..z1 {
                            for x in xi..x1 {
                                if !is_on(&filled, &consumed, at(x, y1, z)) {
                                    break 'y;
                                }
                            }
                        }
                        y1 += 1;
                    }
                    // The emitted box is the UNION of the constituent cells'
                    // tight bounds — it ends where the triangles end, not
                    // where the grid line happens to fall.
                    let mut lo = vec3f(f32::MAX, f32::MAX, f32::MAX);
                    let mut hi = vec3f(f32::MIN, f32::MIN, f32::MIN);
                    for z in zi..z1 {
                        for y in yi..y1 {
                            for x in xi..x1 {
                                let i = at(x, y, z);
                                if let Some((clo, chi)) = filled[i] {
                                    lo.x = lo.x.min(clo.x);
                                    lo.y = lo.y.min(clo.y);
                                    lo.z = lo.z.min(clo.z);
                                    hi.x = hi.x.max(chi.x);
                                    hi.y = hi.y.max(chi.y);
                                    hi.z = hi.z.max(chi.z);
                                }
                                consumed[i] = true;
                            }
                        }
                    }
                    if hi.x > lo.x && hi.y > lo.y && hi.z > lo.z {
                        out.push((lo, hi));
                    }
                }
            }
        }
        // Budget: physics iterates these per placed instance. Biggest first;
        // the tail is single-cell crumbs (rivets, torch nubs) nobody misses.
        const VOXEL_BOX_MAX: usize = 120;
        if out.len() > VOXEL_BOX_MAX {
            out.sort_by(|p, q| {
                let vol = |b: &(Vec3f, Vec3f)| {
                    (b.1.x - b.0.x) * (b.1.y - b.0.y) * (b.1.z - b.0.z)
                };
                vol(q).partial_cmp(&vol(p)).unwrap_or(std::cmp::Ordering::Equal)
            });
            out.truncate(VOXEL_BOX_MAX);
        }
        out
    }
}

impl StaticModel {
    pub fn collider_parts(&self) -> Vec<(Vec3f, Vec3f)> {
        let span = (self.max.x - self.min.x)
            .max(self.max.y - self.min.y)
            .max(self.max.z - self.min.z);
        if span <= 0.0 {
            return Vec::new();
        }
        let floor = span * PART_MIN_FRACTION;
        let mut kept: Vec<(Vec3f, Vec3f)> = Vec::new();
        for (a, b) in &self.parts {
            let (w, h, d) = (b.x - a.x, b.y - a.y, b.z - a.z);
            // A part must be substantial in at least two axes (a flat panel
            // is a wall and matters) — OR be a POST: tall in y and starting
            // low enough to walk into. "Thin rod = trim" threw away every
            // gate post, table leg and gallows upright, and a player ran
            // straight through the legs of anything built on poles. A rod
            // that hangs high (a lintel, a hand rail bracket) is still trim.
            let big = [w, h, d].iter().filter(|v| **v >= floor).count();
            let post = h >= span * 0.3
                && a.y - self.min.y <= span * 0.15
                && w >= span * 0.01
                && d >= span * 0.01;
            if big < 2 && !post {
                continue;
            }
            // Merge into an existing box when they nearly coincide, which is
            // what a wall split across several primitives looks like.
            let tol = span * 0.08;
            if let Some(e) = kept.iter_mut().find(|(ka, kb)| {
                (ka.x - a.x).abs() < tol
                    && (ka.z - a.z).abs() < tol
                    && (kb.x - b.x).abs() < tol
                    && (kb.z - b.z).abs() < tol
            }) {
                e.0.y = e.0.y.min(a.y);
                e.1.y = e.1.y.max(b.y);
                continue;
            }
            kept.push((*a, *b));
        }
        // Keep the biggest when over budget: the parts that carry the shape.
        if kept.len() > PART_MAX {
            // Ground-reachable parts outrank volume: it is worse to run
            // through a leg than to clip a high beam nobody can touch.
            kept.sort_by(|x, y| {
                let key = |p: &(Vec3f, Vec3f)| {
                    let low = p.0.y - self.min.y <= span * 0.15;
                    let vol = (p.1.x - p.0.x) * (p.1.y - p.0.y) * (p.1.z - p.0.z);
                    (if low { 1 } else { 0 }, vol)
                };
                let (kx, ky) = (key(x), key(y));
                ky.0.cmp(&kx.0).then(
                    ky.1.partial_cmp(&kx.1).unwrap_or(std::cmp::Ordering::Equal),
                )
            });
            kept.truncate(PART_MAX);
        }
        kept
    }

    pub fn vertex_count(&self) -> usize {
        self.vertices.len() / MODEL_VERTEX_FLOATS
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// Height of the model, so a caller can sit it on the ground.
    pub fn height(&self) -> f32 {
        self.max.y - self.min.y
    }

    /// Parse a GLB for RUNTIME use. Bakes nothing.
    ///
    /// AO is an offline product: `tools/ao_bake` produces it, the game loads
    /// it. Baking at load put a 10-rays-per-texel cost on every launch for an
    /// answer that never changes, and raising quality made it worse —
    /// 128 rays pushed startup past a minute. The player should pay nothing
    /// for a bake, so this path does not have one.
    pub fn parse_glb(bytes: &[u8]) -> Result<StaticModel, String> {
        Self::parse_glb_inner(bytes, None)
    }

    /// Parse a GLB and bake its self-occlusion into `ao_atlas`. For the
    /// OFFLINE tool only — never call this from the game.
    ///
    /// The atlas is passed IN rather than returned because it is shared by
    /// every model of a pack; a per-model atlas would be a per-model texture,
    /// and props batch by texture.
    pub fn parse_glb_baked(
        bytes: &[u8],
        ao_atlas: &mut crate::ao_atlas::AoAtlas,
    ) -> Result<StaticModel, String> {
        Self::parse_glb_inner(bytes, Some(ao_atlas))
    }

    fn parse_glb_inner(
        bytes: &[u8],
        ao_atlas: Option<&mut crate::ao_atlas::AoAtlas>,
    ) -> Result<StaticModel, String> {
        if bytes.len() < 12 || &bytes[0..4] != b"glTF" {
            return Err("not a GLB (magic mismatch)".into());
        }
        let mut json_chunk: Option<&[u8]> = None;
        let mut bin_chunk: &[u8] = &[];
        let mut at = 12;
        while at + 8 <= bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            let kind = &bytes[at + 4..at + 8];
            let data = bytes
                .get(at + 8..at + 8 + len)
                .ok_or("GLB chunk out of range")?;
            match kind {
                b"JSON" => json_chunk = Some(data),
                b"BIN\0" => bin_chunk = data,
                _ => {}
            }
            at += 8 + len + (4 - len % 4) % 4;
        }
        let json = JsonParser::parse(json_chunk.ok_or("GLB has no JSON chunk")?)?;
        let acc = Accessors {
            json: &json,
            bin: bin_chunk,
        };

        // Node rest transforms, then parents from the children lists.
        let node_vals = json.get("nodes").map(|n| n.arr()).unwrap_or(&[]);
        let active_nodes=crate::asset_morph::active_nodes(&json)?;
        let has_morphs=crate::asset_morph::has_morphs(&json);
        let mut rests: Vec<NodeTrs> = Vec::with_capacity(node_vals.len());
        let mut parents: Vec<Option<usize>> = vec![None; node_vals.len()];
        for n in node_vals {
            let mut rest = NodeTrs::default();
            if let Some(t) = n.get("translation") {
                rest.t = Vec3f {
                    x: t.idx(0).and_then(Val::f64).unwrap_or(0.0) as f32,
                    y: t.idx(1).and_then(Val::f64).unwrap_or(0.0) as f32,
                    z: t.idx(2).and_then(Val::f64).unwrap_or(0.0) as f32,
                };
            }
            if let Some(r) = n.get("rotation") {
                rest.r = Quat {
                    x: r.idx(0).and_then(Val::f64).unwrap_or(0.0) as f32,
                    y: r.idx(1).and_then(Val::f64).unwrap_or(0.0) as f32,
                    z: r.idx(2).and_then(Val::f64).unwrap_or(0.0) as f32,
                    w: r.idx(3).and_then(Val::f64).unwrap_or(1.0) as f32,
                };
            }
            if let Some(s) = n.get("scale") {
                rest.s = Vec3f {
                    x: s.idx(0).and_then(Val::f64).unwrap_or(1.0) as f32,
                    y: s.idx(1).and_then(Val::f64).unwrap_or(1.0) as f32,
                    z: s.idx(2).and_then(Val::f64).unwrap_or(1.0) as f32,
                };
            }
            rests.push(rest);
        }
        for (parent_index, n) in node_vals.iter().enumerate() {
            if let Some(children) = n.get("children") {
                for c in children.arr() {
                    if let Some(ci) = c.usize() {
                        if ci < parents.len() {
                            parents[ci] = Some(parent_index);
                        }
                    }
                }
            }
        }
        // World transform per node: walk to the root and multiply down. Depth
        // is a handful for a prop, so recomputing per mesh node is cheaper
        // than caching and far easier to read.
        let world_of = |mut node: usize| -> Mat4f {
            let mut chain = vec![node];
            while let Some(p) = parents[node] {
                chain.push(p);
                node = p;
            }
            let mut m = Mat4f::identity();
            for idx in chain.iter().rev() {
                m = Mat4f::mul(&m, &trs_to_mat4(&rests[*idx]));
            }
            m
        };

        // Animatable nodes (see [`AnimPart`]): their geometry leaves the
        // static stream and becomes a rigid part the game drives. An ordinary
        // file has none, and then every line below behaves as it always did.
        let anim_defs = collect_anim_nodes(&json, &acc, node_vals, &rests)?;
        // Nearest animated ancestor-or-self per node, so a door authored as a
        // group with child meshes moves whole.
        let anim_owner: Vec<Option<usize>> = if anim_defs.is_empty() {
            Vec::new()
        } else {
            (0..node_vals.len())
                .map(|n| {
                    let mut at = Some(n);
                    while let Some(i) = at {
                        if let Some(k) = anim_defs.iter().position(|d| d.node == i) {
                            return Some(k);
                        }
                        at = parents[i];
                    }
                    None
                })
                .collect()
        };

        // Externally-driven rigid nodes use the same ownership rule as an
        // animated door, but their pose comes from the owning ModelInstance
        // rather than from a clip. The contract is source-neutral metadata
        // authored before the GLB reaches this crate.
        let driven_defs = collect_driven_nodes(node_vals)?;
        let driven_owner: Vec<Option<usize>> = if driven_defs.is_empty() {
            Vec::new()
        } else {
            (0..node_vals.len())
                .map(|n| {
                    let mut at = Some(n);
                    while let Some(i) = at {
                        if let Some(k) = driven_defs.iter().position(|d| d.node == i) {
                            return Some(k);
                        }
                        at = parents[i];
                    }
                    None
                })
                .collect()
        };

        // Sky surfaces (see [`SkyPart`]) leave the static stream the same
        // way, and for the same reason: they are shaded by view direction,
        // not by the world's light. A node under a sky node inherits it.
        let sky_marked: Vec<bool> = node_vals
            .iter()
            .map(|n| sky_projection_of(n).is_some())
            .collect();
        let sky_owner: Vec<bool> = if sky_marked.iter().any(|m| *m) {
            (0..node_vals.len())
                .map(|n| {
                    let mut at = Some(n);
                    while let Some(i) = at {
                        if sky_marked[i] {
                            return true;
                        }
                        at = parents[i];
                    }
                    false
                })
                .collect()
        } else {
            Vec::new()
        };

        // Liquid nodes: their primitives' triangle spans, by surface.
        let liquid_nodes: Vec<Option<(String, f32)>> = node_vals.iter().map(liquid_of).collect();
        let mut liquid_spans: Vec<(usize, usize, usize)> = Vec::new();
        let mut vertices: Vec<f32> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let mut min = Vec3f {
            x: f32::MAX,
            y: f32::MAX,
            z: f32::MAX,
        };
        let mut max = Vec3f {
            x: f32::MIN,
            y: f32::MIN,
            z: f32::MIN,
        };
        let mut vert_total = 0usize;
        let mut parts: Vec<(Vec3f, Vec3f)> = Vec::new();
        // A far stand-in's extent (impostor.rs: a camera-facing picture of the body, square
        // around its centre, so it reaches past the body). It is not the body: placement,
        // culling, colliders and occluders take the body's bounds, unless it is all there is.
        let mut stand_min = Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX };
        let mut stand_max = Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN };
        // Kept alongside the packed stream purely so AO can be baked once the
        // whole mesh is known — occlusion needs every triangle, and primitives
        // arrive one at a time. Dropped at the end of this function.
        let mut raw_pos: Vec<Vec3f> = Vec::new();
        let mut raw_nrm: Vec<Vec3f> = Vec::new();
        let mut raw_tint: Vec<[f32; 3]> = Vec::new();
        let mut raw_alpha: Vec<f32> = Vec::new();
        let mut raw_uv: Vec<[f32; 2]> = Vec::new();
        let mut raw_lane = Vec::new();
        let mut lanes = AoLaneUsage { atlas: ao_atlas.is_some(), morphs: has_morphs, ..Default::default() };
        // (image, detail_image, detail_scale, v0, v1, i0, i1)
        let mut prim_spans: Vec<PrimSpan> = Vec::new();

        for (node_index, n) in node_vals.iter().enumerate() {
            if !active_nodes[node_index]{continue}
            let Some(mesh_index) = n.get("mesh").and_then(Val::usize) else {
                continue;
            };
            // Geometry under an animated node is that part's, not the level's,
            // and geometry under a sky node is the sky's.
            if anim_owner.get(node_index).copied().flatten().is_some()
                || driven_owner.get(node_index).copied().flatten().is_some()
                || sky_owner.get(node_index).copied().unwrap_or(false)
            {
                continue;
            }
            let world = world_of(node_index);
            let mesh = json
                .get("meshes")
                .and_then(|m| m.idx(mesh_index))
                .ok_or("bad mesh index")?;
            for (primitive_index,prim) in mesh.get("primitives").map(|p| p.arr()).unwrap_or(&[]).iter().enumerate() {
                let source_offset=if has_morphs{crate::asset_morph::vertex_offset(&json,node_index,primitive_index)}else{0};
                let attrs = prim
                    .get("attributes")
                    .ok_or("primitive without attributes")?;
                // Kenney ships two conventions: most packs UV-map everything
                // into one `colormap.png`, but some (nature-kit) carry no
                // texture at all and colour each primitive with a material
                // baseColorFactor. Baking that factor into the vertex colour
                // lets both render through one shader — atlas models simply
                // carry white.
                let tint = prim
                    .get("material")
                    .and_then(Val::usize)
                    .and_then(|mi| json.get("materials").and_then(|m| m.idx(mi)))
                    .and_then(|m| m.get("pbrMetallicRoughness"))
                    .and_then(|p| p.get("baseColorFactor"))
                    .map(|f| {
                        [
                            f.idx(0).and_then(Val::f64).unwrap_or(1.0) as f32,
                            f.idx(1).and_then(Val::f64).unwrap_or(1.0) as f32,
                            f.idx(2).and_then(Val::f64).unwrap_or(1.0) as f32,
                            f.idx(3).and_then(Val::f64).unwrap_or(1.0) as f32,
                        ]
                    })
                    .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                let pos_acc = attrs
                    .get("POSITION")
                    .and_then(Val::usize)
                    .ok_or("primitive without POSITION")?;
                let (pos, _) = acc.read_f32(pos_acc)?;
                let normal = attrs
                    .get("NORMAL")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?
                    .map(|(v, _)| v);
                let uv = attrs
                    .get("TEXCOORD_0")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?
                    .map(|(v, _)| v);
                let lane = lanes.primitive(&acc, prim, attrs, pos.len() / 3, source_offset)?;
                // COLOR_0 vertex colors (e.g. trellis-generated meshes carry
                // their PBR base color here): multiplied into the material
                // tint per vertex, exactly like the shader multiplies tint
                // with the texture. read_f32 already normalizes ubyte/ushort.
                let vcolor = attrs
                    .get("COLOR_0")
                    .and_then(Val::usize)
                    .map(|a| acc.read_f32(a))
                    .transpose()?;

                let base = vert_total as u32;
                let count = pos.len() / 3;
                let prim_image = gltf_prim_image_index(&json, prim);
                let (detail_image, detail_scale) = gltf_prim_detail(&json, prim);
                let prim_pbr = gltf_prim_pbr(&json, prim);
                let stand_in = gltf_prim_is_stand_in(&json, prim);
                let prim_v0 = vert_total;
                let prim_i0 = indices.len();
                // Reflection reverses winding. Authored normals follow the
                // inverse transpose; an extra sign flip would turn them inward.
                let mirrored = {
                    let m = &world.v;
                    let det = m[0] * (m[5] * m[10] - m[6] * m[9])
                        - m[4] * (m[1] * m[10] - m[2] * m[9])
                        + m[8] * (m[1] * m[6] - m[2] * m[5]);
                    det < 0.0
                };
                let mut pmin = Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX };
                let mut pmax = Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN };
                for i in 0..count {
                    let g = |src: &Option<Vec<f32>>, lanes: usize, lane: usize, dflt: f32| {
                        src.as_ref()
                            .and_then(|v| v.get(i * lanes + lane).copied())
                            .unwrap_or(dflt)
                    };
                    // Bake the node transform in: a prop never animates, so
                    // this is done once here instead of per frame on the GPU.
                    let p = mat4_mul_point(
                        &world,
                        Vec3f {
                            x: pos[i * 3],
                            y: pos[i * 3 + 1],
                            z: pos[i * 3 + 2],
                        },
                    );
                    let mut nrm = affine_normal(
                        &world,
                        Vec3f {
                            x: g(&normal, 3, 0, 0.0),
                            y: g(&normal, 3, 1, 1.0),
                            z: g(&normal, 3, 2, 0.0),
                        },
                    );
                    let len = (nrm.x * nrm.x + nrm.y * nrm.y + nrm.z * nrm.z).sqrt();
                    if len > 1.0e-8 {
                        nrm.x /= len;
                        nrm.y /= len;
                        nrm.z /= len;
                    }
                    let (lo, hi) = if stand_in { (&mut stand_min, &mut stand_max) } else { (&mut min, &mut max) };
                    lo.x = lo.x.min(p.x);
                    lo.y = lo.y.min(p.y);
                    lo.z = lo.z.min(p.z);
                    hi.x = hi.x.max(p.x);
                    hi.y = hi.y.max(p.y);
                    hi.z = hi.z.max(p.z);
                    pmin.x = pmin.x.min(p.x);
                    pmin.y = pmin.y.min(p.y);
                    pmin.z = pmin.z.min(p.z);
                    pmax.x = pmax.x.max(p.x);
                    pmax.y = pmax.y.max(p.y);
                    pmax.z = pmax.z.max(p.z);
                    let (ox, oy) = oct_encode(nrm);
                    let vt = match &vcolor {
                        Some((values, lanes)) => [
                            tint[0] * values.get(i * lanes).copied().unwrap_or(1.0),
                            tint[1] * values.get(i * lanes + 1).copied().unwrap_or(1.0),
                            tint[2] * values.get(i * lanes + 2).copied().unwrap_or(1.0),
                        ],
                        None => [tint[0], tint[1], tint[2]],
                    };
                    raw_pos.push(p);
                    raw_nrm.push(nrm);
                    raw_tint.push(vt);
                    let surface=prim.get("material").and_then(Val::usize).is_some_and(|i|gltf_material_is_surface(&json,i));
                    raw_alpha.push(if surface { vcolor.as_ref().and_then(|(values,lanes)|(*lanes==4).then(||values.get(i*lanes+3).copied()).flatten()).unwrap_or(1.0) }else{1.0});
                    raw_uv.push([g(&uv, 2, 0, 0.0), g(&uv, 2, 1, 0.0)]);
                    if !lanes.atlas { raw_lane.push(lane.pack(i)); }
                    vertices.extend_from_slice(&[
                        p.x,
                        p.y,
                        p.z,
                        makepad_draw::pack_pair_f16(ox, oy),
                        makepad_draw::pack_pair_f16(g(&uv, 2, 0, 0.0), g(&uv, 2, 1, 0.0)),
                        // Colour's alpha lane is a PLACEHOLDER here: baked AO
                        // is written into it below, once every primitive has
                        // been read. The material's own alpha was already
                        // discarded by the shader (it returns opaque), so the
                        // lane costs nothing to repurpose.
                        makepad_draw::pack_unorm8x4(vt[0], vt[1], vt[2], vcolor.as_ref().filter(|(_,lanes)|*lanes==4).and_then(|(v,_)|v.get(i*4+3)).copied().unwrap_or(1.0)),
                    ]);
                }
                if let Some(idx_acc) = prim.get("indices").and_then(Val::usize) {
                    let (idx, _) = acc.read_f32(idx_acc)?;
                    if mirrored {
                        for tri in idx.chunks_exact(3) {
                            indices.extend_from_slice(&[
                                base + tri[0] as u32,
                                base + tri[2] as u32,
                                base + tri[1] as u32,
                            ]);
                        }
                    } else {
                        indices.extend(idx.iter().map(|v| base + *v as u32));
                    }
                } else if mirrored {
                    for t in (0..count as u32).step_by(3) {
                        indices.extend_from_slice(&[base + t, base + t + 2, base + t + 1]);
                    }
                } else {
                    indices.extend((0..count as u32).map(|i| base + i));
                }
                vert_total += count;
                if count > 0 && liquid_nodes[node_index].is_some() {
                    if matches!(lane, PrimitiveLane::MaterialBytes { .. }) && !lanes.reported_bytes {
                        lanes.reported_bytes = true;
                        makepad_draw::log!("model: _MATERIAL_BYTES left off the liquid draw stream: it has no AO lane");
                    }
                    liquid_spans.push((node_index, prim_i0, indices.len()));
                }
                if count > 0 {
                    if !stand_in { parts.push((pmin, pmax)); }
                    prim_spans.push(PrimSpan {
                        stand_in,
                        material: prim.get("material").and_then(Val::usize),
                        band: matches!(lane, PrimitiveLane::Band(_)),
                        placed: matches!(lane, PrimitiveLane::MaterialBytes { .. }),
                        image: prim_image,
                        detail_image,
                        detail_scale,
                        metallic: prim_pbr.0,
                        roughness: prim_pbr.1,
                        orm_image: prim_pbr.2,
                        v0: prim_v0,
                        v1: vert_total,
                        i0: prim_i0,
                        i1: indices.len(),
                        liquid: false,
                    });
                }
            }
        }
        if !lanes.atlas && !has_morphs && !materials_have_lightmap(&json) {
            place_aged_parts(&json, bin_chunk, &mut prim_spans, &mut liquid_spans, RawMesh {
                pos: &mut raw_pos, nrm: &mut raw_nrm, tint: &mut raw_tint, alpha: &mut raw_alpha, uv: &mut raw_uv, lane: &mut raw_lane, indices: &mut indices,
            })?;
        }
        let materials = json.get("materials").map(Val::arr).unwrap_or_default();
        let material_names: Vec<Arc<str>> = materials.iter().map(|material| {
            match material.get("name").and_then(Val::str) {
                Some(name) if !name.is_empty() => Arc::from(name),
                _ => Arc::default(),
            }
        }).collect();
        let anim_parts = if anim_defs.is_empty() {
            Vec::new()
        } else {
            build_anim_parts(
                &json, &acc, bin_chunk, node_vals, &rests, &parents, anim_defs, &anim_owner, &material_names, &mut lanes,
            )?
        };
        let driven_parts = if driven_defs.is_empty() {
            Vec::new()
        } else {
            build_driven_parts(
                &json,
                &acc,
                bin_chunk,
                node_vals,
                &rests,
                &parents,
                driven_defs,
                &driven_owner,
                &material_names,
                &mut lanes,
            )?
        };
        let sky = if sky_owner.is_empty() {
            None
        } else {
            build_sky_part(&json, &acc, bin_chunk, node_vals, &rests, &parents, &sky_owner, &mut lanes)?
        };
        // The parts belong to the model's silhouette even though they are not
        // in its stream: bounds drive frustum culling and ground placement,
        // and a door culled with the room behind it pops. EVERY pose of the
        // clip counts, not just the rest one — the bounds have to hold while
        // the part is moving, which is the only time anyone is looking.
        for part in &anim_parts {
            let poses: Vec<Mat4f> = std::iter::once(part.rest_transform())
                .chain(part.clip.times.iter().map(|t| part.transform_at(*t)))
                .collect();
            for m in &poses {
                for cx in [part.min.x, part.max.x] {
                    for cy in [part.min.y, part.max.y] {
                        for cz in [part.min.z, part.max.z] {
                            let p = mat4_mul_point(m, Vec3f { x: cx, y: cy, z: cz });
                            min.x = min.x.min(p.x);
                            min.y = min.y.min(p.y);
                            min.z = min.z.min(p.z);
                            max.x = max.x.max(p.x);
                            max.y = max.y.max(p.y);
                            max.z = max.z.max(p.z);
                        }
                    }
                }
            }
        }
        for part in &driven_parts {
            let m = part.rest_transform();
            for cx in [part.min.x, part.max.x] {
                for cy in [part.min.y, part.max.y] {
                    for cz in [part.min.z, part.max.z] {
                        let p = mat4_mul_point(&m, Vec3f { x: cx, y: cy, z: cz });
                        min.x = min.x.min(p.x);
                        min.y = min.y.min(p.y);
                        min.z = min.z.min(p.z);
                        max.x = max.x.max(p.x);
                        max.y = max.y.max(p.y);
                        max.z = max.z.max(p.z);
                    }
                }
            }
        }
        // Sky faces are part of the model's silhouette too — they are the
        // furthest thing in the level, so culling them with wrong bounds
        // punches a hole straight through to the clear colour.
        if let Some(s) = &sky {
            min.x = min.x.min(s.min.x);
            min.y = min.y.min(s.min.y);
            min.z = min.z.min(s.min.z);
            max.x = max.x.max(s.max.x);
            max.y = max.y.max(s.max.y);
            max.z = max.z.max(s.max.z);
        }
        // Nothing but a stand-in: its own extent is the model's.
        let body = min.x <= max.x;
        if !body && stand_min.x <= stand_max.x { (min, max) = (stand_min, stand_max); }
        // The AO bake takes the whole mesh it bakes, as before.
        let (bake_min, bake_max) = if body && stand_min.x <= stand_max.x {
            (vec3f(min.x.min(stand_min.x), min.y.min(stand_min.y), min.z.min(stand_min.z)), vec3f(max.x.max(stand_max.x), max.y.max(stand_max.y), max.z.max(stand_max.z)))
        } else { (min, max) };
        if vertices.is_empty() && anim_parts.is_empty() && driven_parts.is_empty() && sky.is_none() {
            // A distance variant can intentionally drop every visible owner.
            let empty_lod = node_vals.iter().enumerate().any(|(i,n)| active_nodes[i]
                && n.get("mesh").is_none() && n.get("extensions").and_then(|e|e.get("MSFT_lod")).is_some());
            if !empty_lod || node_vals.iter().enumerate().any(|(i,n)| active_nodes[i] && n.get("mesh").is_some()) { return Err("no mesh primitives found".into()); }
            min = vec3f(0.,0.,0.); max = min;
        }

        // Bake self-occlusion into the colour's alpha lane. This is the whole
        // reason a prop reads as a solid object rather than a flat-shaded
        // shell: the underside of an eave, the inside of an arch and the gap
        // between a bench's slats all darken, and none of it moves when the
        // sun does. Zero extra vertex bytes — the lane was already there and
        // already ignored.
        // Self-occlusion comes from the offline bake, or not at all.
        //
        // With an atlas: the mesh is un-indexed so every triangle can own a
        // patch, and each vertex carries its atlas coordinate. Without one:
        // the mesh is left as authored and the AO lanes are neutral, so props
        // light exactly as they did before AO existed. No runtime cost either
        // way, because there is no runtime bake.
        let baked_ao = ao_atlas.is_some();
        let (ao_uv, vertex_ao, ground_ao) = match ao_atlas {
            Some(atlas) => {
                // Normals are REBUILT before baking, not trusted from the
                // file. Kenney exports smoothed vertex normals across the
                // rounded corner bevels, so a flat wall inherits a normal
                // GRADIENT from its corners — and the hemisphere ambient then
                // paints soft grey washes across surfaces that should be flat
                // colour with AO in the creases (measured on the suburban
                // houses: vertex normals up to 45-180 degrees off their own
                // face). Faces meeting within ~35 degrees still smooth, so a
                // barrel stays round; anything sharper becomes a hard edge.
                // The AUTHORED normals, captured before the rebuild: the
                // orientation tie-break in the baker needs the artist's
                // intent, and the rebuilt corner normals are winding-derived
                // — they flip with a mirror baked into the vertex stream,
                // which is the exact failure the tie-break exists to fix.
                let mut raw_authored = raw_nrm.clone();
                resolve_corner_normals(
                    &mut raw_pos, &mut raw_nrm, &mut raw_authored, &mut raw_uv, &mut raw_tint,
                    &mut indices, bake_min, bake_max,
                );
                let baked = crate::ao_atlas::bake_into_authored(
                    atlas, &mut raw_pos, &mut raw_nrm, Some(&raw_authored), &mut indices,
                    bake_min, bake_max,
                );
                let mut uv = Vec::with_capacity(raw_pos.len());
                let mut tint = Vec::with_capacity(raw_pos.len());
                for src in &baked.source_vertex {
                    uv.push(raw_uv[*src as usize]);
                    tint.push(raw_tint[*src as usize]);
                }
                raw_uv = uv;
                raw_tint = tint;
                (Some(baked.ao_uv), baked.vertex_ao, baked.ground)
            }
            None => (None, vec![1.0; raw_pos.len()], None),
        };

        vertices.clear();
        vertices.reserve(raw_pos.len() * MODEL_VERTEX_FLOATS);
        for i in 0..raw_pos.len() {
            let p = raw_pos[i];
            let (ox, oy) = oct_encode(raw_nrm[i]);
            let t = raw_tint[i];
            vertices.extend_from_slice(&[
                p.x,
                p.y,
                p.z,
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(raw_uv[i][0], raw_uv[i][1]),
                makepad_draw::pack_unorm8x4(t[0], t[1], t[2], if !baked_ao {raw_alpha[i]}else{vertex_ao[i]}),
                match &ao_uv { Some(uv) => pack_ao_uv(uv[i][0], uv[i][1]), None => raw_lane[i] },
            ]);
        }

        // First image URI: Kenney packs use exactly one atlas per pack, and a
        // model referencing several would batch badly anyway.
        let texture_uri = json
            .get("images")
            .and_then(|i| i.idx(0))
            .and_then(|i| i.get("uri"))
            .and_then(Val::str)
            .filter(|uri| !uri.starts_with(SHARED_IMAGE_SCHEME))
            .map(str::to_string);
        // Embedded base color (image stored in the BIN chunk via bufferView):
        // the self-contained convention of generated/baked GLBs. Resolved
        // through the material the geometry USES — materials[0] may be a
        // palette nothing references (script models: the single-material
        // model sampled that white placeholder and rendered white) — and
        // falls back to images[0] when no material carries a texture.
        let image_index = prim_spans
            .first()
            .map(|s| s.image)
            .unwrap_or_else(|| gltf_used_material_image(&json));
        let texture_png = gltf_embedded_png(&json, bin_chunk, image_index);

        // Liquids are drawn by the water renderer; one surface per liquid
        // node, the triangles copied (the stream keeps them for collision).
        let mut liquids: Vec<LiquidSurface> = Vec::new();
        let mut liquid_of_node: BTreeMap<usize, usize> = BTreeMap::new();
        for &(node_index, i0, i1) in &liquid_spans {
            let Some((name, damage)) = liquid_nodes[node_index].clone() else { continue };
            let at = *liquid_of_node.entry(node_index).or_insert_with(|| {
                liquids.push(LiquidSurface {
                    name,
                    damage,
                    min: Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX },
                    max: Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN },
                    ..Default::default()
                });
                liquids.len() - 1
            });
            let surface = &mut liquids[at];
            for tri in indices[i0..i1].chunks_exact(3) {
                for &v in tri.iter() {
                    let o = v as usize * MODEL_VERTEX_FLOATS;
                    let q = [vertices[o], vertices[o + 1], vertices[o + 2]];
                    surface.min = Vec3f { x: surface.min.x.min(q[0]), y: surface.min.y.min(q[1]), z: surface.min.z.min(q[2]) };
                    surface.max = Vec3f { x: surface.max.x.max(q[0]), y: surface.max.y.max(q[1]), z: surface.max.z.max(q[2]) };
                    surface.indices.push(surface.positions.len() as u32);
                    surface.positions.push(q);
                }
            }
        }
        let liquid_ranges: Vec<(usize, usize)> = liquid_spans.iter().map(|(_, i0, i1)| (*i0, *i1)).collect();
        for span in prim_spans.iter_mut() {
            span.liquid = liquid_ranges.contains(&(span.i0, span.i1));
        }

        // Split by embedded image so a world GLB (one PNG per tile) draws
        // every surface instead of smearing image 0. AO bake un-indexes the
        // whole mesh into one atlas, so that path stays a single layer.
        let draw_layers = if !baked_ao {
            split_draw_layers(&vertices, &indices, &raw_uv, &prim_spans, &json, bin_chunk, &material_names)
        } else {
            Vec::new()
        };
        // A stand-in draws from its own layer; the merged mesh is the body's (colliders,
        // occluders, the lightmap raycaster), so a tree's far picture is no wall through it.
        // A model drawn from the merged mesh (one layer, an AO atlas) or morphed keeps it whole.
        let mut liquid_ranges = liquid_ranges;
        if body && !draw_layers.is_empty() && !has_morphs && prim_spans.iter().any(|s| s.stand_in) {
            strip_stand_ins(&mut vertices, &mut indices, &mut liquid_ranges, &prim_spans);
        }
        let (detail_png, detail_scale) = first_detail_layer(&draw_layers, &prim_spans, &json, bin_chunk);
        let prelit = materials_have_lightmap(&json);
        let pbr = model_level_pbr(&prim_spans, &json, bin_chunk);
        let material_name = prim_spans
            .first()
            .and_then(|span| span.material)
            .filter(|&index| prim_spans.iter().all(|span| span.material == Some(index)))
            .and_then(|index| material_names.get(index))
            .cloned()
            .unwrap_or_default();

        Ok(StaticModel {
            vertices,
            indices,
            texture_uri,
            texture_png,
            min,
            max,
            parts,
            ground_ao,
            draw_layers,
            material_name,
            detail_png,
            detail_scale,
            prelit,
            anim_parts,
            driven_parts,
            sky,
            liquids,
            liquid_ranges,
            pbr,
        })
    }
}

/// The unpacked stream of a mesh still being read.
struct RawMesh<'a> {
    pos: &'a mut Vec<Vec3f>, nrm: &'a mut Vec<Vec3f>, tint: &'a mut Vec<[f32; 3]>, alpha: &'a mut Vec<f32>,
    uv: &'a mut Vec<[f32; 2]>, lane: &'a mut Vec<f32>, indices: &'a mut Vec<u32>,
}

/// Measures where the parts of an aged material stand, against the whole mesh,
/// and gives them the vertices that takes. A part whose AO lane is taken, or
/// that brought its own bytes, keeps them.
fn place_aged_parts(json: &Val, bin: &[u8], spans: &mut [PrimSpan], liquids: &mut [(usize, usize, usize)], mesh: RawMesh) -> Result<(), String> {
    use crate::renderer::ageing::{place, Corner, LEVEL_WALL, MODEL_SHARE};
    let share = mesh.indices.len() / 3 / MODEL_SHARE;
    // A level names its ageing; a model's comes with its recipes.
    let ages: Vec<([f32; 4], usize)> = spans.iter().map(|span| {
        let free = !span.band && !span.placed && !span.stand_in && !liquids.iter().any(|(_, i0, _)| *i0 == span.i0);
        span.material.filter(|_| free).map_or(([0.0; 4], 0), |material| match gltf_named_ageing(json, material) {
            Some(ageing) => (ageing, LEVEL_WALL),
            None => (gltf_recipe_ageing(json, bin, material), share),
        })
    }).collect();
    if ages.iter().all(|(age, _)| *age == [0.0; 4]) { return Ok(()); }
    let liquid_of: Vec<Option<usize>> = spans.iter().map(|span| liquids.iter().position(|(_, i0, i1)| (*i0, *i1) == (span.i0, span.i1))).collect();
    let started = makepad_draw::Cx::monotonic_now();
    let before = mesh.pos.len();
    let positions: Vec<[f32; 3]> = mesh.pos.iter().map(|p| [p.x, p.y, p.z]).collect();
    // A far picture of the mesh shelters nothing.
    let solid: Vec<u32> = spans.iter().filter(|span| !span.stand_in).flat_map(|span| mesh.indices[span.i0..span.i1 - (span.i1 - span.i0) % 3].iter().copied()).collect();
    let placement = makepad_texture_recipe::placement::Placement::new(&positions, &solid, Default::default())?;
    let (pos, nrm, tint, alpha, uv, lane) = (std::mem::take(mesh.pos), std::mem::take(mesh.nrm), std::mem::take(mesh.tint), std::mem::take(mesh.alpha), std::mem::take(mesh.uv), std::mem::take(mesh.lane));
    let indices = std::mem::take(mesh.indices);
    for ((span, (age, least)), liquid) in spans.iter_mut().zip(ages).zip(liquid_of) {
        let mut corners: Vec<Corner> = (span.v0..span.v1).map(|i| Corner { pos: pos[i], nrm: nrm[i], tint: tint[i], alpha: alpha[i], uv: uv[i] }).collect();
        let mut local: Vec<u32> = indices[span.i0..span.i1].iter().map(|i| i - span.v0 as u32).collect();
        let (v0, i0) = (mesh.pos.len(), mesh.indices.len());
        if age == [0.0; 4] {
            mesh.lane.extend_from_slice(&lane[span.v0..span.v1]);
        } else {
            mesh.lane.extend(place(&placement, age, least, &mut corners, &mut local).into_iter().map(|b| f32::from_bits(u32::from_le_bytes(b))));
            span.placed = true;
        }
        for c in &corners {
            mesh.pos.push(c.pos); mesh.nrm.push(c.nrm); mesh.tint.push(c.tint); mesh.alpha.push(c.alpha); mesh.uv.push(c.uv);
        }
        mesh.indices.extend(local.iter().map(|i| i + v0 as u32));
        if let Some(liquid) = liquid { (liquids[liquid].1, liquids[liquid].2) = (i0, mesh.indices.len()); }
        (span.v0, span.v1, span.i0, span.i1) = (v0, mesh.pos.len(), i0, mesh.indices.len());
    }
    let ms = (makepad_draw::Cx::monotonic_now() - started).max(0.0) * 1000.0;
    if ms > 50.0 { makepad_draw::log!("model: placement ageing measured in {ms:.0} ms, {before} vertices became {}", mesh.pos.len()); }
    Ok(())
}

/// What a level's material keeps of the weather: `makepadShading.ageing`.
fn gltf_named_ageing(json: &Val, material: usize) -> Option<[f32; 4]> {
    let ageing = json.get("materials")?.idx(material)?.get("extras")?.get("makepadShading")?.get("ageing")?;
    Some(crate::shaders::weathering::ageing_uniform(std::array::from_fn(|i| ageing.idx(i).and_then(Val::f64).unwrap_or(0.0) as f32)))
}

/// What the recipe a material's base colour is a picture of says of it.
fn gltf_recipe_ageing(json: &Val, bin: &[u8], material: usize) -> [f32; 4] {
    let map = json.get("materials").and_then(|m| m.idx(material)?.get("pbrMetallicRoughness")?.get("baseColorTexture")?.get("index")?.usize())
        .and_then(|i| json.get("textures")?.idx(i)?.get("source")?.usize())
        .and_then(|i| gltf_embedded_png(json, bin, i))
        .and_then(|png| crate::renderer::recipes::carried(&png));
    crate::shaders::weathering::ageing_uniform(map.map_or([0.0; 4], |map| map.program.ageing))
}

/// What a material's parts keep of the weather.
fn gltf_ageing(json: &Val, bin: &[u8], material: usize) -> [f32; 4] {
    gltf_named_ageing(json, material).unwrap_or_else(|| gltf_recipe_ageing(json, bin, material))
}

#[derive(Clone)]
struct PrimSpan {
    /// A far stand-in's quad (`makepadShading.impostor`): drawn, not part of the body.
    stand_in: bool,
    material: Option<usize>,
    /// Its vertices carry their band coordinates in the AO lane (a worn
    /// road part on a model whose lane is free): its paint keeps its band.
    /// Otherwise a band its material declares is left off.
    band: bool,
    /// They carry the four bytes an aged material reads as its placement.
    placed: bool,
    image: usize,
    detail_image: Option<usize>,
    detail_scale: [f32; 2],
    /// This primitive's metallic/roughness factors and ORM image index. The
    /// index rather than the bytes: spans are cloned per primitive and a
    /// 2048² ORM PNG copied per span would dwarf the geometry.
    metallic: f32,
    roughness: f32,
    orm_image: Option<usize>,
    v0: usize,
    v1: usize,
    i0: usize,
    i1: usize,
    /// A liquid node's primitive: drawn by the water renderer, not here.
    liquid: bool,
}

/// Does material `index` paint a worn road part (`makepadSplat.band`)?
fn gltf_material_has_band(json:&Val,index:usize)->bool {
    json.get("materials").and_then(|m|m.idx(index)).and_then(|m|m.get("extras")).and_then(|e|e.get("makepadSplat")).and_then(|s|s.get("band")).is_some()
}

pub(crate) fn gltf_material_is_surface(json:&Val,index:usize)->bool {
    let Some(material)=json.get("materials").and_then(|m|m.idx(index))else{return false};
    material.get("normalTexture").is_some()||material.get("occlusionTexture").is_some()
        ||material.get("emissiveTexture").is_some()
        ||material.get("emissiveFactor").is_some_and(|v|v.arr().iter().any(|v|v.f64().unwrap_or(0.0)>0.0))
        ||matches!(material.get("alphaMode").and_then(Val::str),Some("MASK"|"BLEND"))
        ||matches!(material.get("doubleSided"),Some(Val::Bool(true)))
        ||material.get("extensions").is_some_and(|e|GLTF_OPTICS_EXTENSIONS.iter().any(|name|e.get(name).is_some()))
        ||material.get("extras").is_some_and(|e|e.get("makepadMips").is_some()||e.get("makepadShading").and_then(|s|s.get("msdf")).and_then(Val::f64).is_some_and(|v|v>0.5)||matches!(e.get("makepadSurface"),Some(Val::Bool(true))))
}

/// Does material `index`'s base-colour texture sample with `magFilter:
/// NEAREST` (9728)? glTF's default (no sampler, or no magFilter) is the
/// implementation's choice, which here is linear.
pub(crate) fn gltf_mag_nearest(json: &Val, index: usize) -> bool {
    (|| {
        let texture = json
            .get("materials")?
            .idx(index)?
            .get("pbrMetallicRoughness")?
            .get("baseColorTexture")?
            .get("index")?
            .usize()?;
        let sampler = json.get("textures")?.idx(texture)?.get("sampler")?.usize()?;
        json.get("samplers")?.idx(sampler)?.get("magFilter")?.usize()
    })() == Some(9728)
}

/// A primitive whose material is a far stand-in (impostor.rs, `makepadShading.impostor`).
fn gltf_prim_is_stand_in(json: &Val, prim: &Val) -> bool {
    prim.get("material").and_then(Val::usize)
        .and_then(|m| json.get("materials")?.idx(m)?.get("extras")?.get("makepadShading")?.get("impostor")?.f64())
        .is_some_and(|distance| distance > 0.0)
}

/// Drop the stand-in spans' vertices and triangles from the merged mesh, keeping every
/// other span in order (a span's triangles index only its own vertices).
fn strip_stand_ins(vertices: &mut Vec<f32>, indices: &mut Vec<u32>, liquid_ranges: &mut [(usize, usize)], spans: &[PrimSpan]) {
    let mut kept_vertices = Vec::with_capacity(vertices.len());
    let mut kept_indices = Vec::with_capacity(indices.len());
    for span in spans.iter().filter(|span| !span.stand_in) {
        let v0 = (kept_vertices.len() / MODEL_VERTEX_FLOATS) as u32;
        kept_vertices.extend_from_slice(&vertices[span.v0 * MODEL_VERTEX_FLOATS..span.v1 * MODEL_VERTEX_FLOATS]);
        let i0 = kept_indices.len();
        kept_indices.extend(indices[span.i0..span.i1].iter().map(|&i| i - span.v0 as u32 + v0));
        for range in liquid_ranges.iter_mut().filter(|range| **range == (span.i0, span.i1)) { *range = (i0, kept_indices.len()); }
    }
    *vertices = kept_vertices;
    *indices = kept_indices;
}

pub(crate) fn gltf_material_surface(json:&Val,bin:&[u8],index:usize)->Option<crate::material_surface::MaterialSurface> {
    if !gltf_material_is_surface(json,index){return None}
    let material=json.get("materials")?.idx(index)?;
    let image=|field:&str|material.get(field).and_then(|t|t.get("index")).and_then(Val::usize)
        .and_then(|i|json.get("textures")?.idx(i)?.get("source")?.usize()).and_then(|i|gltf_embedded_png(json,bin,i));
    let value=|object:Option<&Val>,key:&str,default:f32|object.and_then(|o|o.get(key)).and_then(Val::f64).unwrap_or(default as f64)as f32;
    let strength=material.get("extensions").and_then(|e|e.get("KHR_materials_emissive_strength"));
    let emissive_strength=value(strength,"emissiveStrength",1.0);
    let emissive=std::array::from_fn(|i|material.get("emissiveFactor").and_then(|e|e.idx(i)).and_then(Val::f64).unwrap_or(0.0)as f32*emissive_strength);
    let alpha=material.get("pbrMetallicRoughness").and_then(|p|p.get("baseColorFactor")).and_then(|f|f.idx(3)).and_then(Val::f64).unwrap_or(1.0)as f32;
    let fur = material.get("extras").and_then(|e| e.get("makepadFur")).and_then(|f| {
        let seed = f.get("seed")?.usize()?;
        let fur = makepad_gltf::GlbFurMaterial {
            length: f.get("length")?.f64()?, density: f.get("density")?.f64()?,
            scale: f.get("scale")?.f64()?, seed: u32::try_from(seed).ok()?,
        };
        fur.valid().then_some(fur)
    });
    let shading=material.get("extras").and_then(|e|e.get("makepadShading"));
    let term=|key:&str|value(shading,key,0.0).clamp(0.0,1.0);
    let impostor=value(shading,"impostor",0.0).max(0.0);
    let occlusion_png=image("occlusionTexture");
    // Every stand-in the bake writes carries its depth atlas in the occlusion
    // slot (impostor.rs `ImpostorBake::depth`); one without draws at the front
    // of its bounds (the white fallback reads as the nearest depth).
    if impostor>0.0&&occlusion_png.is_none(){makepad_draw::log!("model: a far stand-in without its depth atlas (a bake bug): it draws at the front of its bounds");}
    // Occlusion is read from the ORM image's red channel (gltf_material_orm),
    // which without an occlusion map holds nothing to read: strength 0.
    let occlusion_strength=if material.get("occlusionTexture").is_some()||gltf_occlusion_slot_kept(material){value(material.get("occlusionTexture"),"strength",1.0)}else{0.0};
    Some(crate::material_surface::MaterialSurface {
        wind:term("wind"),
        clearcoat:material.get("extensions").and_then(|e|e.get("KHR_materials_clearcoat"))
            .map_or_else(||term("clearcoat"),|coat|value(Some(coat),"clearcoatFactor",0.0).clamp(0.0,1.0)),
        flake:term("flake"),rim:term("rim"),
        crown:value(shading,"crown",0.0)>0.5,
        impostor,
        plate:value(shading,"plate",0.0)>0.5,
        msdf:shading.filter(|s|value(Some(s),"msdf",0.0)>0.5).and_then(|s| {
            let rgba = |key: &str| -> Option<[f32; 4]> {
                let a = s.get(key)?;
                let mut c = [0.0; 4];
                for (i, v) in c.iter_mut().enumerate() {
                    *v = a.idx(i)?.f64()? as f32;
                    if !v.is_finite() { return None; }
                }
                Some(c)
            };
            let range = value(Some(s), "msdf_range", 0.0);
            let border_width = value(Some(s), "msdf_border_width", 0.0);
            if !range.is_finite() || range <= 0.0 || !border_width.is_finite() || border_width < 0.0 { return None; }
            let plate_cells = rgba("msdf_plate_cells").filter(|c| c[1] > 0.0 && c[3] > 0.0);
            Some(crate::material_surface::MsdfText { fill: rgba("msdf_fill")?, border: rgba("msdf_border")?, border_width, range, plate_cells })
        }),
        lamp:shading.and_then(|s|s.get("lamp")).and_then(Val::str).and_then(makepad_gltf::GlbLamp::from_name),
        fur,
        normal_png:image("normalTexture"),normal_scale:value(material.get("normalTexture"),"scale",1.0),
        occlusion_png,occlusion_strength,
        emissive_png:image("emissiveTexture"),emissive,
        alpha_mode:match material.get("alphaMode").and_then(Val::str){Some("MASK")=>1,Some("BLEND")=>2,_=>0},
        alpha_cutoff:value(Some(material),"alphaCutoff",0.5),base_alpha:alpha,
        double_sided:matches!(material.get("doubleSided"),Some(Val::Bool(true))),
        // Negative marks an up-facing part (`makepadTriplanarFlat`): the
        // shader reads only the top projection there.
        triplanar:(material.get("extras").and_then(|e|e.get("makepadTriplanar")).and_then(Val::f64).unwrap_or(0.0).max(0.0) as f32)
            *if material.get("extras").and_then(|e|e.get("makepadTriplanarFlat")).is_some_and(|v|matches!(v,Val::Bool(true))){-1.0}else{1.0},
        splat:material.get("extras").and_then(|e|e.get("makepadSplat")).and_then(|s|gltf_splat(json,bin,s)).map(std::sync::Arc::new),
    })
}

/// Does a material keep its occlusion slot for data of its own: a far
/// stand-in (its depth atlas, impostor.rs `ImpostorBake::depth`) or splat
/// paint (`makepadSplat`)? Their slot never moves into the ORM image.
fn gltf_occlusion_slot_kept(material:&Val)->bool {
    let extras=material.get("extras");
    extras.and_then(|e|e.get("makepadShading")).and_then(|s|s.get("impostor")).and_then(Val::f64).is_some_and(|d|d>0.0)
        ||extras.and_then(|e|e.get("makepadSplat")).is_some()
}

/// Material `material`'s ORM image with its occlusion in red (glTF's
/// packing: R occlusion, G roughness, B metallic), the one image the PBR
/// lanes sample for all three; `orm_image` is its metallic-roughness image
/// ([`gltf_factors`]). An occlusion map that is that image is already
/// packed; another is packed into it here
/// ([`crate::texture_pack::repack_occlusion_png`], green and blue white
/// without a metallic-roughness map), which the builder does once instead
/// (texture_pack.rs `embed_load_ready_images`). Either way `surface` keeps
/// no occlusion image; without an occlusion map its strength is 0. Far
/// stand-ins and splat paint ([`gltf_occlusion_slot_kept`]) are left as
/// they are.
pub(crate) fn gltf_material_orm(json:&Val,bin:&[u8],material:Option<usize>,orm_image:Option<usize>,surface:Option<&mut crate::material_surface::MaterialSurface>)->Option<Vec<u8>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let orm=orm_image.and_then(|i|gltf_embedded_png(json,bin,i));
    let Some(surface)=surface else{return orm};
    let definition=material.and_then(|i|json.get("materials")?.idx(i));
    if surface.impostor>0.0||definition.is_some_and(gltf_occlusion_slot_kept){return orm}
    let Some(occlusion)=surface.occlusion_png.take() else{
        surface.occlusion_strength=0.0;
        return orm;
    };
    let occlusion_image=definition.and_then(|m|m.get("occlusionTexture")?.get("index")?.usize())
        .and_then(|i|json.get("textures")?.idx(i)?.get("source")?.usize());
    if (orm_image.is_some()&&occlusion_image==orm_image)||orm.as_deref()==Some(occlusion.as_slice()){return orm}
    match crate::texture_pack::repack_occlusion_png(orm.as_deref(),&occlusion) {
        Ok(packed)=>{
            static LOGGED:AtomicBool=AtomicBool::new(false);
            if !LOGGED.swap(true,Ordering::Relaxed){
                makepad_draw::log!("model: an occlusion map was packed into its material's ORM image at load; a GLB built through texture_pack's embed_load_ready_images carries it packed (logged once)");
            }
            Some(packed)
        }
        Err(error)=>{
            makepad_draw::log!("model: material {material:?} draws without its occlusion map, which did not pack into its ORM image: {error}");
            surface.occlusion_strength=0.0;
            orm
        }
    }
}

/// A generated terrain tile's paint (gen level glb.rs `splat_material`):
/// `weights` (a texture index), `map` [x, z, cell, width, rows] and per
/// layer its `albedo` (or flat sRGB `color`), `normal` and `bump`, `scale`
/// (1/metres), `roughness`, `metallic`, and `macro` [brightness, hue,
/// roughness, size metres] (world macro variation; absent = none), plus
/// `tiling` ("stochastic" for hex-tiled reads; absent or "repeat" = repeat).
/// A worn road part adds `band` (gen level glb.rs): its band map (`map`, a
/// texture index), the spans its TEXCOORD_1 decodes over (`lateral`,
/// `span` past `base`), the map's layout (`cell` metres per texel, `row`,
/// `rows`), the carriageway's `half` width, a closed road's `length` (0:
/// open) and the `wear` amounts (line, seams, repairs, edges).
fn gltf_splat(json:&Val,bin:&[u8],splat:&Val)->Option<crate::material_surface::SplatSurface> {
    let texture=|v:Option<&Val>|v.and_then(Val::usize).and_then(|i|json.get("textures")?.idx(i)?.get("source")?.usize()).and_then(|i|gltf_embedded_png(json,bin,i));
    let num=|v:&Val,key:&str,default:f32|v.get(key).and_then(Val::f64).map_or(default,|f|f as f32);
    let m=|i:usize,default:f32|splat.get("map").and_then(|map|map.idx(i)).and_then(Val::f64).map_or(default,|v|v as f32);
    let layers=splat.get("layers")?.arr().iter().map(|l|crate::material_surface::SplatLayer{
        albedo_png:texture(l.get("albedo")),
        color:std::array::from_fn(|i|l.get("color").and_then(|c|c.idx(i)).and_then(Val::f64).unwrap_or(0.5) as f32),
        normal_png:texture(l.get("normal")),
        scale:num(l,"scale",1.0),roughness:num(l,"roughness",0.9),metallic:num(l,"metallic",0.0),bump:num(l,"bump",0.0),
        relief:num(l,"relief",0.0).clamp(0.0,0.12),
        wet:num(l,"wet",0.0).clamp(0.0,1.0),puddles:num(l,"puddles",0.0).clamp(0.0,1.0),
        macro_variation:{
            let v=|i:usize|l.get("macro").and_then(|m|m.idx(i)).and_then(Val::f64).map_or(0.0,|v|v as f32);
            if v(3)>0.0 {[v(0).clamp(0.0,1.0),v(1).clamp(0.0,1.0),v(2).clamp(0.0,1.0),v(3)]} else {[0.0;4]}
        },
        stochastic:l.get("tiling").and_then(Val::str)==Some("stochastic"),
    }).collect::<Vec<_>>();
    // A worn road part: its band (the map rides the weight slot: a single
    // mesh surface reads no weights).
    let band=splat.get("band").map(|b|crate::material_surface::SplatBand{
        base:num(b,"base",0.0),span:num(b,"span",0.0),lateral:num(b,"lateral",0.0),cell:num(b,"cell",1.0).max(1e-3),
        row:num(b,"row",1.0).max(2.0),rows:num(b,"rows",1.0).max(1.0),half:num(b,"half",0.0),length:num(b,"length",0.0),
        wear:std::array::from_fn(|i|b.get("wear").and_then(|w|w.idx(i)).and_then(Val::f64).map_or(0.0,|v|(v as f32).clamp(0.0,1.0))),
    });
    let weights=band.as_ref().map_or(splat.get("weights"),|_|splat.get("band").and_then(|b|b.get("map")));
    // A heightfield may opt in to distance levels. Invalid hints keep the authored mesh.
    let lod = splat.get("lod").and_then(|levels| {
        let [a, b, c] = levels.arr() else { return None };
        let distances = [a.f64()? as f32, b.f64()? as f32, c.f64()? as f32];
        let pins = match splat.get("pins") {
            None => Vec::new(),
            Some(Val::Arr(values)) => values.iter().map(|v| {
                let index = v.f64()?;
                (index as u32 as f64 == index).then_some(index as u32)
            }).collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        Some(crate::material_surface::TerrainLod { distances, pins })
    });
    Some(crate::material_surface::SplatSurface{layers,weights_png:texture(weights).unwrap_or_default(),origin:[m(0,0.0),m(1,0.0)],cell:m(2,1.0),width:m(3,1.0),rows:m(4,1.0),band,lod})
}

impl PrimSpan {
    /// Resolve this span's material, pulling the ORM bytes out of the BIN
    /// chunk once (see [`PbrMaterial`]).
    fn pbr(&self, json: &Val, bin: &[u8]) -> PbrMaterial {
        gltf_pbr_material(json, bin, self.material, (self.metallic, self.roughness, self.orm_image), self.band, self.placed)
    }

    /// Is this span shiny WITHOUT decoding the ORM bytes? Same rule as
    /// [`PbrMaterial::is_shiny`]; used by the layer key, which runs per span.
    fn is_shiny(&self) -> bool {
        self.orm_image.is_some() || self.roughness < 0.99
    }
}

/// A primitive's metallic/roughness factors and ORM image index.
///
/// glTF says both factors default to 1.0 when `pbrMetallicRoughness` is
/// present but the field is not, and the whole block defaults to the same
/// when the material omits it. Both cases land on 1.0/1.0 here.
fn gltf_prim_pbr(json: &Val, prim: &Val) -> (f32, f32, Option<usize>) {
    prim.get("material")
        .and_then(Val::usize)
        .and_then(|mi| json.get("materials").and_then(|m| m.idx(mi)))
        .map_or((1.0, 1.0, None), |material| gltf_factors(json, material))
}

/// A material's metallic and roughness factors and ORM image index.
fn gltf_factors(json: &Val, material: &Val) -> (f32, f32, Option<usize>) {
    let Some(pbr) = material.get("pbrMetallicRoughness") else {
        return (1.0, 1.0, None);
    };
    let metallic = pbr
        .get("metallicFactor")
        .and_then(Val::f64)
        .unwrap_or(1.0) as f32;
    let roughness = pbr
        .get("roughnessFactor")
        .and_then(Val::f64)
        .unwrap_or(1.0) as f32;
    let orm = pbr
        .get("metallicRoughnessTexture")
        .and_then(|t| t.get("index"))
        .and_then(Val::usize)
        .and_then(|ti| {
            json.get("textures")
                .and_then(|t| t.idx(ti))
                .and_then(|t| t.get("source"))
                .and_then(Val::usize)
        });
    (metallic.clamp(0.0, 1.0), roughness.clamp(0.0, 1.0), orm)
}

/// A material's [`PbrMaterial`] from its index and its metallic-roughness
/// half ([`gltf_factors`]).
fn gltf_pbr_material(json: &Val, bin: &[u8], material: Option<usize>, (metallic, roughness, orm_image): (f32, f32, Option<usize>), band: bool, placed: bool) -> PbrMaterial {
    let mut surface = material.and_then(|i| gltf_material_surface(json, bin, i));
    if let (Some(surface), false) = (surface.as_mut(), band) { surface.drop_band(); }
    let orm_png = gltf_material_orm(json, bin, material, orm_image, surface.as_mut());
    let mut pbr = PbrMaterial {
        surface: surface.map(std::sync::Arc::new),
        metallic,
        roughness,
        orm_png,
        mag_nearest: material.is_some_and(|i| gltf_mag_nearest(json, i)),
        ..Default::default()
    };
    if let Some(index) = material { gltf_material_optics(json, index, &mut pbr); }
    // Weathering (shaders/weathering.rs): extras `makepadShading.porosity`
    // and `.wear`, each 0..1; unset works it out from the material. `.ageing`
    // is four numbers, on a part that carries its placement.
    if let Some(m) = material.and_then(|i| json.get("materials").and_then(|ms| ms.idx(i))) {
        let shading = m.get("extras").and_then(|e| e.get("makepadShading"));
        let term = |key: &str| shading.and_then(|s| s.get(key)).and_then(|v| v.f64()).map(|v| v as f32);
        pbr.weathering = crate::shaders::weathering::weather_material(term("porosity"), term("wear"));
        if placed { pbr.ageing = material.map_or([0.0; 4], |material| gltf_ageing(json, bin, material)); }
    }
    pbr
}

/// The material of the merged single-layer stream: the first primitive's,
/// falling back to `materials[0]` for a model with no spans at all. This is
/// the same choice `texture_png` makes for the base-colour image, so the two
/// halves of one material never come from two different materials.
fn model_level_pbr(spans: &[PrimSpan], json: &Val, bin: &[u8]) -> PbrMaterial {
    if let Some(span) = spans.first() {
        return span.pbr(json, bin);
    }
    let Some(material) = json.get("materials").and_then(|m| m.idx(0)) else {
        return PbrMaterial::default();
    };
    gltf_pbr_material(json, bin, Some(0), gltf_factors(json, material), true, false)
}

// ------------------------------------------------------- animated nodes

/// One node the file marks as animatable, with its clip already sampled.
struct AnimNodeDef {
    node: usize,
    name: String,
    states: Vec<String>,
    default: usize,
    kind: Option<String>,
    numbers: BTreeMap<String, f32>,
    strings: BTreeMap<String, String>,
    clip: RigidClip,
}

struct DrivenNodeDef {
    node: usize,
    connection: String,
    pivot: Vec3f,
    anchor: Vec3f,
    radius: f32,
    width: f32,
    visual: Option<VisualWheelMotion>,
}

/// A node's model-space matrix from the rest transforms alone.
fn node_world(mut node: usize, parents: &[Option<usize>], rests: &[NodeTrs]) -> Mat4f {
    let mut chain = vec![node];
    while let Some(p) = parents[node] {
        chain.push(p);
        node = p;
    }
    let mut m = Mat4f::identity();
    for idx in chain.iter().rev() {
        m = Mat4f::mul(&m, &trs_to_mat4(&rests[*idx]));
    }
    m
}

/// `node`'s transform RELATIVE to `owner` (identity when they are the same),
/// i.e. everything strictly below the animated node — the part carries it
/// baked into its vertices, because only the animated node itself moves.
fn node_local_under(
    node: usize,
    owner: usize,
    parents: &[Option<usize>],
    rests: &[NodeTrs],
) -> Mat4f {
    let mut chain = Vec::new();
    let mut at = node;
    while at != owner {
        chain.push(at);
        match parents[at] {
            Some(p) => at = p,
            None => break,
        }
    }
    let mut m = Mat4f::identity();
    for idx in chain.iter().rev() {
        m = Mat4f::mul(&m, &trs_to_mat4(&rests[*idx]));
    }
    m
}

/// One glTF sampler channel, sampled onto `trs` at time `t`. Same key-pair
/// straddle and interpolation as the skinned lane's `Channel::apply_at`.
fn apply_rigid_channel(path: u8, times: &[f32], values: &[f32], t: f32, trs: &mut NodeTrs) {
    if times.is_empty() {
        return;
    }
    let (k0, k1, f) = match times.iter().position(|kt| *kt > t) {
        Some(0) => (0, 0, 0.0),
        None => (times.len() - 1, times.len() - 1, 0.0),
        Some(k) => {
            let (t0, t1) = (times[k - 1], times[k]);
            let span = t1 - t0;
            (k - 1, k, if span > 0.0 { (t - t0) / span } else { 0.0 })
        }
    };
    let lanes = if path == 1 { 4 } else { 3 };
    let get = |k: usize, lane: usize| values.get(k * lanes + lane).copied().unwrap_or(0.0);
    match path {
        1 => {
            let q = |k: usize| Quat {
                x: get(k, 0),
                y: get(k, 1),
                z: get(k, 2),
                w: values.get(k * 4 + 3).copied().unwrap_or(1.0),
            };
            trs.r = quat_nlerp(q(k0), q(k1), f);
        }
        _ => {
            let v = Vec3f {
                x: get(k0, 0) + (get(k1, 0) - get(k0, 0)) * f,
                y: get(k0, 1) + (get(k1, 1) - get(k0, 1)) * f,
                z: get(k0, 2) + (get(k1, 2) - get(k0, 2)) * f,
            };
            if path == 0 {
                trs.t = v;
            } else {
                trs.s = v;
            }
        }
    }
}

/// The clip named exactly like `name` that drives `node`, sampled at the
/// union of its channels' key times.
///
/// The same-name rule is the whole recognition test on the animation side:
/// an unrelated clip (a spinning fan, an idle) never captures a node, so a
/// file the importer did not author for this lane behaves as it always did.
fn sampled_node_clip(
    json: &Val,
    acc: &Accessors,
    name: &str,
    node: usize,
    rest: NodeTrs,
) -> Result<Option<RigidClip>, String> {
    for a in json.get("animations").map(|a| a.arr()).unwrap_or(&[]) {
        if a.get("name").and_then(Val::str) != Some(name) {
            continue;
        }
        let samplers = a.get("samplers").map(|s| s.arr()).unwrap_or(&[]);
        let mut chans: Vec<(u8, Vec<f32>, Vec<f32>)> = Vec::new();
        for ch in a.get("channels").map(|c| c.arr()).unwrap_or(&[]) {
            let Some(target) = ch.get("target") else {
                continue;
            };
            if target.get("node").and_then(Val::usize) != Some(node) {
                continue;
            }
            let path = match target.get("path").and_then(Val::str) {
                Some("translation") => 0u8,
                Some("rotation") => 1,
                Some("scale") => 2,
                // Morph weights are not a rigid motion; nothing to drive.
                _ => continue,
            };
            let Some(si) = ch.get("sampler").and_then(Val::usize) else {
                continue;
            };
            let Some(s) = samplers.get(si) else { continue };
            let Some(input) = s.get("input").and_then(Val::usize) else {
                continue;
            };
            let Some(output) = s.get("output").and_then(Val::usize) else {
                continue;
            };
            let (times, _) = acc.read_f32(input)?;
            let (values, _) = acc.read_f32(output)?;
            if times.is_empty() {
                continue;
            }
            chans.push((path, times, values));
        }
        if chans.is_empty() {
            continue;
        }
        let mut times: Vec<f32> = chans.iter().flat_map(|c| c.1.iter().copied()).collect();
        times.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
        times.dedup();
        let keys = times
            .iter()
            .map(|t| {
                let mut trs = rest;
                for (path, ts, vs) in &chans {
                    apply_rigid_channel(*path, ts, vs, *t, &mut trs);
                }
                trs
            })
            .collect();
        return Ok(Some(RigidClip { times, keys,hierarchy:None }));
    }
    Ok(None)
}

/// Nodes carrying `extras.states` AND a same-named clip. Anything else —
/// unknown extras, unnamed clips, a single state — is not an anim node and
/// flattens into the static stream exactly as before.
fn collect_anim_nodes(
    json: &Val,
    acc: &Accessors,
    node_vals: &[Val],
    rests: &[NodeTrs],
) -> Result<Vec<AnimNodeDef>, String> {
    let mut out = Vec::new();
    for (ni, n) in node_vals.iter().enumerate() {
        let Some(extras) = n.get("extras") else {
            continue;
        };
        let Some(states_val) = extras.get("states") else {
            continue;
        };
        let states: Vec<String> = states_val
            .arr()
            .iter()
            .filter_map(|v| v.str().map(str::to_string))
            .collect();
        // One state is a pose, not an animation.
        if states.len() < 2 {
            continue;
        }
        let Some(name) = n.get("name").and_then(Val::str) else {
            continue;
        };
        let name = name.to_string();
        let Some(clip) = sampled_node_clip(json, acc, &name, ni, rests[ni])? else {
            continue;
        };
        let default = extras
            .get("default")
            .and_then(Val::str)
            .and_then(|d| states.iter().position(|s| s == d))
            .unwrap_or(0);
        let kind = extras.get("kind").and_then(Val::str).map(str::to_string);
        let mut numbers = BTreeMap::new();
        let mut strings = BTreeMap::new();
        for (key, value) in extras.obj() {
            if matches!(key.as_str(), "states" | "default" | "kind") {
                continue;
            }
            match value {
                Val::Num(v) => {
                    numbers.insert(key.clone(), *v as f32);
                }
                Val::Str(v) => {
                    strings.insert(key.clone(), v.clone());
                }
                _ => {}
            }
        }
        out.push(AnimNodeDef {
            node: ni,
            name,
            states,
            default,
            kind,
            numbers,
            strings,
            clip,
        });
    }
    let existing=out.iter().map(|def|def.node).collect::<Vec<_>>();
    for(node,hierarchy)in crate::asset_rigid::automatic_clips(json,acc,rests,&existing)?{
        let name=node_vals[node].get("name").and_then(Val::str).map(str::to_string).unwrap_or_else(||format!("node_{node}"));
        out.push(AnimNodeDef{node,name,states:vec!["start".into(),"end".into()],default:0,kind:Some("asset-animation".into()),numbers:BTreeMap::new(),strings:BTreeMap::new(),
            clip:RigidClip{times:hierarchy.times.clone(),keys:Vec::new(),hierarchy:Some(hierarchy)}});
    }
    Ok(out)
}

fn extras_vec3(extras: &Val, name: &str) -> Option<Vec3f> {
    let value = extras.get(name)?;
    Some(Vec3f {
        x: value.idx(0).and_then(Val::f64)? as f32,
        y: value.idx(1).and_then(Val::f64)? as f32,
        z: value.idx(2).and_then(Val::f64)? as f32,
    })
}

/// Nodes carrying the generic externally-driven vehicle-wheel contract.
/// Source node names are intentionally ignored; `connection` is the only
/// stable handle that survives import.
fn collect_driven_nodes(node_vals: &[Val]) -> Result<Vec<DrivenNodeDef>, String> {
    let mut out = Vec::new();
    for (node, value) in node_vals.iter().enumerate() {
        let Some(extras) = value.get("extras") else {
            continue;
        };
        if extras.get("kind").and_then(Val::str) != Some("vehicle_wheel") {
            continue;
        }
        let connection = extras
            .get("connection")
            .and_then(Val::str)
            .filter(|s| !s.is_empty())
            .ok_or("vehicle wheel missing connection")?
            .to_string();
        if out.iter().any(|part: &DrivenNodeDef| part.connection == connection) {
            return Err(format!("duplicate driven part connection {connection}"));
        }
        let pivot = extras_vec3(extras, "pivot")
            .ok_or_else(|| format!("vehicle wheel {connection} has invalid pivot"))?;
        let anchor = extras_vec3(extras, "anchor")
            .ok_or_else(|| format!("vehicle wheel {connection} has invalid anchor"))?;
        let radius = extras
            .get("radius")
            .and_then(Val::f64)
            .unwrap_or(0.0) as f32;
        let width = extras
            .get("width")
            .and_then(Val::f64)
            .unwrap_or(0.0) as f32;
        let finite = [
            pivot.x, pivot.y, pivot.z, anchor.x, anchor.y, anchor.z, radius, width,
        ]
        .iter()
        .all(|v| v.is_finite());
        if !finite || radius <= 0.0 || width <= 0.0 {
            return Err(format!("vehicle wheel {connection} has invalid dimensions"));
        }
        let visual = extras.get("visual").map(|value| {
            let number = |name| value.get(name).and_then(Val::f64)
                .ok_or_else(|| format!("vehicle wheel {connection} has invalid visual {name}"));
            let visual = VisualWheelMotion {
                steer_gain: number("steer_gain")?,
                steer_max: number("steer_max")?,
                compression: number("compression")?,
                droop: number("droop")?,
            };
            if !visual.is_valid() {
                return Err(format!("vehicle wheel {connection} has out-of-range visual motion limits"));
            }
            Ok(visual)
        }).transpose()?;
        out.push(DrivenNodeDef {
            node,
            connection,
            pivot,
            anchor,
            radius,
            width,
            visual,
        });
    }
    Ok(out)
}

/// One sub-mesh under construction: the packed stream plus the per-primitive
/// spans a texture split needs. Shared by the anim-part and sky lanes, which
/// pack geometry the same way and differ only in what they do with it.
struct PartStream {
    vertices: Vec<f32>,
    indices: Vec<u32>,
    uvs: Vec<[f32; 2]>,
    spans: Vec<PrimSpan>,
    vert_total: usize,
    min: Vec3f,
    max: Vec3f,
}

impl PartStream {
    fn new() -> Self {
        Self {
            vertices: Vec::new(),
            indices: Vec::new(),
            uvs: Vec::new(),
            spans: Vec::new(),
            vert_total: 0,
            min: Vec3f { x: f32::MAX, y: f32::MAX, z: f32::MAX },
            max: Vec3f { x: f32::MIN, y: f32::MIN, z: f32::MIN },
        }
    }

    fn is_drawable(&self) -> bool {
        !self.vertices.is_empty() && self.indices.len() >= 3
    }

    /// The stream's draw layers, guaranteed non-empty for a drawable stream:
    /// a one-image part still needs a layer to upload and draw through.
    fn layers(&self, json: &Val, bin: &[u8], material_names: &[Arc<str>]) -> Vec<StaticDrawLayer> {
        let mut layers =
            split_draw_layers(&self.vertices, &self.indices, &self.uvs, &self.spans, json, bin, material_names);
        if layers.is_empty() {
            let span = self.spans.first();
            layers.push(StaticDrawLayer {
                name: Arc::default(),
                vertices: self.vertices.clone(),
                indices: self.indices.clone(),
                uvs: self.uvs.clone(),
                texture_png: span.and_then(|s| gltf_embedded_png(json, bin, s.image)),
                detail_png: span
                    .and_then(|s| s.detail_image)
                    .and_then(|i| gltf_embedded_png(json, bin, i)),
                detail_scale: span.map(|s| s.detail_scale).unwrap_or([0.0, 0.0]),
                pbr: span.map(|s| s.pbr(json, bin)).unwrap_or_default(),
            });
        }
        layers
    }
}

/// The two primitive packers share the model's lane policy and conflict diagnostics.
#[derive(Default)]
struct AoLaneUsage {
    atlas: bool,
    morphs: bool,
    reported_band: bool,
    reported_bytes: bool,
}

enum PrimitiveLane<'a> {
    Neutral,
    Morph(usize),
    Band(Vec<f32>),
    MaterialBytes { bytes: &'a [u8], stride: usize },
}

impl PrimitiveLane<'_> {
    fn pack(&self, vertex: usize) -> f32 {
        match self {
            Self::Neutral => 0.0,
            Self::Morph(offset) => (offset + vertex) as f32,
            Self::Band(uv) => pack_ao_uv(uv.get(vertex * 2).copied().unwrap_or(0.0),
                uv.get(vertex * 2 + 1).copied().unwrap_or(0.0)),
            Self::MaterialBytes { bytes, stride } => {
                let start = vertex * stride;
                f32::from_bits(u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap()))
            }
        }
    }
}

impl AoLaneUsage {
    fn primitive<'a>(&mut self, acc: &Accessors<'a>, prim: &Val, attrs: &Val, count: usize,
        source_offset: usize) -> Result<PrimitiveLane<'a>, String> {
        let bytes = attrs.get("_MATERIAL_BYTES").map(|attr| material_byte_view(acc, attr, count)).transpose()?;
        let band = prim.get("material").and_then(Val::usize).is_some_and(|i| gltf_material_has_band(acc.json, i));
        let owner = if self.atlas { Some("its AO atlas") } else if self.morphs { Some("morph indices") } else { None };
        if let Some(owner) = owner {
            if band && !self.reported_band {
                self.reported_band = true;
                makepad_draw::log!("model: a worn road primitive's band left off: the model's AO lane carries {}", owner);
            }
        }
        if let Some(owner) = owner.or(band.then_some("a road band")) {
            if bytes.is_some() && !self.reported_bytes {
                self.reported_bytes = true;
                makepad_draw::log!("model: _MATERIAL_BYTES left off: the AO lane carries {}", owner);
            }
        }
        if self.morphs { return Ok(PrimitiveLane::Morph(source_offset)); }
        if self.atlas { return Ok(PrimitiveLane::Neutral); }
        if band {
            return Ok(match attrs.get("TEXCOORD_1").and_then(Val::usize) {
                Some(a) => PrimitiveLane::Band(acc.read_f32(a)?.0),
                None => PrimitiveLane::Neutral,
            });
        }
        Ok(match bytes {
            Some((bytes, stride)) => PrimitiveLane::MaterialBytes { bytes, stride },
            None => PrimitiveLane::Neutral,
        })
    }
}

/// Borrow the raw vertex elements, including any interleaving, after checking the
/// complete range against its buffer view. No float conversion touches the payload.
fn material_byte_view<'a>(acc: &Accessors<'a>, attr: &Val, count: usize) -> Result<(&'a [u8], usize), String> {
    fn uint(value: &Val) -> Option<usize> {
        value.f64().filter(|n| *n >= 0.0 && *n < usize::MAX as f64 && n.fract() == 0.0).map(|n| n as usize)
    }
    let index = uint(attr).ok_or("_MATERIAL_BYTES: invalid accessor index")?;
    let a = acc.json.get("accessors").and_then(|v| v.idx(index)).ok_or("_MATERIAL_BYTES: missing accessor")?;
    if a.get("type").and_then(Val::str) != Some("VEC4") || a.get("componentType").and_then(uint) != Some(5121)
        || !matches!(a.get("normalized"), None | Some(Val::Bool(false))) {
        return Err("_MATERIAL_BYTES: expected non-normalized VEC4 UNSIGNED_BYTE".into());
    }
    if a.get("count").and_then(uint) != Some(count) { return Err("_MATERIAL_BYTES: count differs from POSITION".into()); }
    if a.get("sparse").is_some() { return Err("_MATERIAL_BYTES: sparse accessors unsupported".into()); }
    let view = a.get("bufferView").and_then(uint).and_then(|i| acc.json.get("bufferViews")?.idx(i))
        .ok_or("_MATERIAL_BYTES: missing bufferView")?;
    if view.get("buffer").and_then(uint) != Some(0) { return Err("_MATERIAL_BYTES: expected embedded buffer".into()); }
    let optional = |v: &Val, key, default| v.get(key).map_or(Ok(default), |n| uint(n).ok_or("_MATERIAL_BYTES: invalid offset or stride"));
    let start = optional(view, "byteOffset", 0)?;
    let length = view.get("byteLength").and_then(uint).ok_or("_MATERIAL_BYTES: invalid view length")?;
    let bytes = acc.bin.get(start..).and_then(|v| v.get(..length)).ok_or("_MATERIAL_BYTES: view exceeds buffer")?;
    let bytes = bytes.get(optional(a, "byteOffset", 0)?..).ok_or("_MATERIAL_BYTES: offset exceeds view")?;
    let stride = optional(view, "byteStride", 4)?;
    if stride < 4 || (count > 0 && (bytes.len() < 4 || count - 1 > (bytes.len() - 4) / stride)) {
        return Err("_MATERIAL_BYTES: vertex elements exceed view or overlap".into());
    }
    Ok((bytes, stride))
}

/// Pack one mesh node's primitives into `out`, placed by `place`.
///
/// The same packing the static stream does, without baking occlusion: geometry that
/// leaves the level stream (a door, a sky surface) is either moving or unlit,
/// and in both cases a baked occlusion term would be a lie. `place` is the
/// matrix baked into the vertices — the node's transform relative to whatever
/// will carry it at draw time.
fn pack_node_stream(
    json: &Val,
    acc: &Accessors,
    node: &Val,
    place: &Mat4f,
    mirrored: bool,
    out: &mut PartStream,
    lanes: &mut AoLaneUsage,
) -> Result<(), String> {
    let node_index=json.get("nodes").map(Val::arr).unwrap_or(&[]).iter().position(|n|std::ptr::eq(n,node)).unwrap_or(0);
    if !crate::asset_morph::active_nodes(json)?.get(node_index).copied().unwrap_or(false){return Ok(())}
    let Some(mesh_index) = node.get("mesh").and_then(Val::usize) else {
        return Ok(());
    };
    let mesh = json
        .get("meshes")
        .and_then(|m| m.idx(mesh_index))
        .ok_or("bad mesh index")?;
    let has_morphs = lanes.morphs;
    for (primitive_index,prim) in mesh.get("primitives").map(|p| p.arr()).unwrap_or(&[]).iter().enumerate() {
        let source_offset=if has_morphs{crate::asset_morph::vertex_offset(json,node_index,primitive_index)}else{0};
        let attrs = prim
            .get("attributes")
            .ok_or("primitive without attributes")?;
        let tint = prim
            .get("material")
            .and_then(Val::usize)
            .and_then(|mi| json.get("materials").and_then(|m| m.idx(mi)))
            .and_then(|m| m.get("pbrMetallicRoughness"))
            .and_then(|p| p.get("baseColorFactor"))
            .map(|f| {
                [
                    f.idx(0).and_then(Val::f64).unwrap_or(1.0) as f32,
                    f.idx(1).and_then(Val::f64).unwrap_or(1.0) as f32,
                    f.idx(2).and_then(Val::f64).unwrap_or(1.0) as f32,
                ]
            })
            .unwrap_or([1.0, 1.0, 1.0]);
        let pos_acc = attrs
            .get("POSITION")
            .and_then(Val::usize)
            .ok_or("primitive without POSITION")?;
        let (pos, _) = acc.read_f32(pos_acc)?;
        let normal = attrs
            .get("NORMAL")
            .and_then(Val::usize)
            .map(|a| acc.read_f32(a))
            .transpose()?
            .map(|(v, _)| v);
        let uv = attrs
            .get("TEXCOORD_0")
            .and_then(Val::usize)
            .map(|a| acc.read_f32(a))
            .transpose()?
            .map(|(v, _)| v);
        let vcolor = attrs
            .get("COLOR_0")
            .and_then(Val::usize)
            .map(|a| acc.read_f32(a))
            .transpose()?;
        let base = out.vert_total as u32;
        let count = pos.len() / 3;
        // Node streams historically carry just the morph index or zero. Resolve
        // competing uses when a primitive asks for the material-byte lane.
        let lane = if attrs.get("_MATERIAL_BYTES").is_some() {
            lanes.primitive(acc, prim, attrs, count, source_offset)?
        } else if has_morphs {
            PrimitiveLane::Morph(source_offset)
        } else {
            PrimitiveLane::Neutral
        };
        let prim_v0 = out.vert_total;
        let prim_i0 = out.indices.len();
        for i in 0..count {
            let g = |src: &Option<Vec<f32>>, lanes: usize, lane: usize, dflt: f32| {
                src.as_ref()
                    .and_then(|v| v.get(i * lanes + lane).copied())
                    .unwrap_or(dflt)
            };
            let p = mat4_mul_point(
                place,
                Vec3f {
                    x: pos[i * 3],
                    y: pos[i * 3 + 1],
                    z: pos[i * 3 + 2],
                },
            );
            let mut nrm = affine_normal(
                place,
                Vec3f {
                    x: g(&normal, 3, 0, 0.0),
                    y: g(&normal, 3, 1, 1.0),
                    z: g(&normal, 3, 2, 0.0),
                },
            );
            let len = (nrm.x * nrm.x + nrm.y * nrm.y + nrm.z * nrm.z).sqrt();
            if len > 1.0e-8 {
                nrm.x /= len;
                nrm.y /= len;
                nrm.z /= len;
            }
            out.min.x = out.min.x.min(p.x);
            out.min.y = out.min.y.min(p.y);
            out.min.z = out.min.z.min(p.z);
            out.max.x = out.max.x.max(p.x);
            out.max.y = out.max.y.max(p.y);
            out.max.z = out.max.z.max(p.z);
            let (ox, oy) = oct_encode(nrm);
            let vt = match &vcolor {
                Some((values, lanes)) => [
                    tint[0] * values.get(i * lanes).copied().unwrap_or(1.0),
                    tint[1] * values.get(i * lanes + 1).copied().unwrap_or(1.0),
                    tint[2] * values.get(i * lanes + 2).copied().unwrap_or(1.0),
                ],
                None => tint,
            };
            let tex_uv = [g(&uv, 2, 0, 0.0), g(&uv, 2, 1, 0.0)];
            out.uvs.push(tex_uv);
            out.vertices.extend_from_slice(&[
                p.x,
                p.y,
                p.z,
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(tex_uv[0], tex_uv[1]),
                makepad_draw::pack_unorm8x4(vt[0], vt[1], vt[2], vcolor.as_ref().filter(|(_,lanes)|*lanes==4).and_then(|(v,_)|v.get(i*4+3)).copied().unwrap_or(1.0)),
                lane.pack(i),
            ]);
        }
        if let Some(idx_acc) = prim.get("indices").and_then(Val::usize) {
            let (idx, _) = acc.read_f32(idx_acc)?;
            if mirrored {
                for tri in idx.chunks_exact(3) {
                    out.indices.extend_from_slice(&[
                        base + tri[0] as u32,
                        base + tri[2] as u32,
                        base + tri[1] as u32,
                    ]);
                }
            } else {
                out.indices.extend(idx.iter().map(|v| base + *v as u32));
            }
        } else if mirrored {
            for t in (0..count as u32).step_by(3) {
                out.indices
                    .extend_from_slice(&[base + t, base + t + 2, base + t + 1]);
            }
        } else {
            out.indices.extend((0..count as u32).map(|i| base + i));
        }
        out.vert_total += count;
        if count > 0 {
            let (detail_image, detail_scale) = gltf_prim_detail(json, prim);
            let (metallic, roughness, orm_image) = gltf_prim_pbr(json, prim);
            out.spans.push(PrimSpan {
                stand_in: false,
                material: prim.get("material").and_then(Val::usize),
                band: matches!(lane, PrimitiveLane::Band(_)),
                placed: matches!(lane, PrimitiveLane::MaterialBytes { .. }),
                image: gltf_prim_image_index(json, prim),
                detail_image,
                detail_scale,
                metallic,
                roughness,
                orm_image,
                v0: prim_v0,
                v1: out.vert_total,
                i0: prim_i0,
                i1: out.indices.len(),
                liquid: false,
            });
        }
    }
    Ok(())
}

/// Whole-chain handedness determines winding, independently of the inverse
/// transpose used for authored normals.
fn node_is_mirrored(node: usize, parents: &[Option<usize>], rests: &[NodeTrs]) -> bool {
    let m = node_world(node, parents, rests).v;
    let det = m[0] * (m[5] * m[10] - m[6] * m[9]) - m[4] * (m[1] * m[10] - m[2] * m[9])
        + m[8] * (m[1] * m[6] - m[2] * m[5]);
    det < 0.0
}

// ---------------------------------------------------------------- sky

/// Is this node a sky surface? See [`SkyPart`] for the contract.
fn sky_projection_of(node: &Val) -> Option<SkyProjection> {
    let extras = node.get("extras")?;
    let marked = extras.get("kind").and_then(Val::str) == Some("sky")
        || node.get("name").and_then(Val::str) == Some("sky");
    if !marked {
        return None;
    }
    // An unknown projection is NOT a sky: a newer importer must degrade to
    // ordinary geometry rather than have this engine invent a mapping.
    SkyProjection::from_name(extras.get("projection").and_then(Val::str)?)
}

/// The layer images for a sky node: `extras.layers` (glTF texture indices)
/// when the importer is explicit, else the node's primitives' materials in
/// primitive order, deduped by image.
fn sky_layer_images(json: &Val, bin: &[u8], node: &Val, extras: &Val) -> Vec<Vec<u8>> {
    let resolve = |ti: usize| -> usize {
        json.get("textures")
            .and_then(|t| t.idx(ti))
            .and_then(|t| t.get("source"))
            .and_then(Val::usize)
            // A file that names images directly still works.
            .unwrap_or(ti)
    };
    let mut sources: Vec<usize> = Vec::new();
    if let Some(layers) = extras.get("layers") {
        for l in layers.arr() {
            if let Some(ti) = l.usize() {
                sources.push(resolve(ti));
            }
        }
    }
    if sources.is_empty() {
        if let Some(mesh) = node
            .get("mesh")
            .and_then(Val::usize)
            .and_then(|mi| json.get("meshes").and_then(|m| m.idx(mi)))
        {
            for prim in mesh.get("primitives").map(|p| p.arr()).unwrap_or(&[]) {
                let image = gltf_prim_image_index(json, prim);
                if !sources.contains(&image) {
                    sources.push(image);
                }
            }
        }
    }
    sources
        .into_iter()
        .filter_map(|i| gltf_embedded_png(json, bin, i))
        .collect()
}

/// Merge every sky node in the file into one part. Sky faces are baked into
/// MODEL space like the static stream (they never move); what makes them
/// different is only how they are SHADED.
fn build_sky_part(
    json: &Val,
    acc: &Accessors,
    bin: &[u8],
    node_vals: &[Val],
    rests: &[NodeTrs],
    parents: &[Option<usize>],
    owner_of: &[bool],
    lanes: &mut AoLaneUsage,
) -> Result<Option<SkyPart>, String> {
    let mut stream = PartStream::new();
    // (projection, repeat, speeds, offset, texture, v_span)
    let mut params: Option<(SkyProjection, f32, Vec<f32>, f32, Option<String>, f32)> = None;
    let mut images: Vec<Vec<u8>> = Vec::new();
    for (node_index, n) in node_vals.iter().enumerate() {
        if !owner_of.get(node_index).copied().unwrap_or(false) {
            continue;
        }
        let place = node_world(node_index, parents, rests);
        let mirrored = node_is_mirrored(node_index, parents, rests);
        pack_node_stream(json, acc, n, &place, mirrored, &mut stream, lanes)?;
        // The first node that carries a projection sets the sky; the rest
        // contribute geometry. A map has many sky brushes but one sky.
        if params.is_some() {
            continue;
        }
        let Some(projection) = sky_projection_of(n) else {
            continue;
        };
        let Some(extras) = n.get("extras") else {
            continue;
        };
        let repeat = extras
            .get("repeat")
            .and_then(Val::f64)
            .map(|v| v as f32)
            .filter(|v| *v > 0.0)
            .unwrap_or(1.0);
        let speeds: Vec<f32> = extras
            .get("speeds")
            .map(|s| {
                s.arr()
                    .iter()
                    .filter_map(|v| v.f64().map(|f| f as f32))
                    .collect()
            })
            .unwrap_or_default();
        let offset = extras
            .get("offset")
            .and_then(Val::f64)
            .map(|v| v as f32)
            .unwrap_or(0.0);
        let texture = extras.get("texture").and_then(Val::str).map(str::to_string);
        let v_span = extras
            .get("v_span")
            .and_then(Val::f64)
            .map(|v| v as f32)
            .filter(|v| *v > 0.0)
            .unwrap_or(SKY_DEFAULT_V_SPAN);
        images = sky_layer_images(json, bin, n, extras);
        params = Some((projection, repeat, speeds, offset, texture, v_span));
    }
    let Some((projection, repeat, speeds, offset, texture, v_span)) = params else {
        return Ok(None);
    };
    if !stream.is_drawable() {
        return Ok(None);
    }
    Ok(Some(SkyPart {
        projection,
        images,
        repeat,
        speeds,
        offset,
        texture,
        v_span,
        vertices: stream.vertices,
        indices: stream.indices,
        min: stream.min,
        max: stream.max,
    }))
}

/// Pack every mesh node owned by an animated node into that part's own
/// stream, in the animated node's local space.
///
/// Deliberately a second pass rather than a branch inside the static loop:
/// the static path bakes world transforms, rebuilds normals and lays out AO
/// charts, and none of that applies to geometry that moves. Keeping the two
/// apart is also what makes the parity guarantee cheap to see — with no
/// animated nodes this function is never entered.
#[allow(clippy::too_many_arguments)]
fn build_anim_parts(
    json: &Val,
    acc: &Accessors,
    bin: &[u8],
    node_vals: &[Val],
    rests: &[NodeTrs],
    parents: &[Option<usize>],
    defs: Vec<AnimNodeDef>,
    owner_of: &[Option<usize>],
    material_names: &[Arc<str>],
    lanes: &mut AoLaneUsage,
) -> Result<Vec<AnimPart>, String> {
    let mut out = Vec::with_capacity(defs.len());
    for (part_index, def) in defs.into_iter().enumerate() {
        let mut stream = PartStream::new();
        for (node_index, n) in node_vals.iter().enumerate() {
            if owner_of.get(node_index).copied().flatten() != Some(part_index) {
                continue;
            }
            // Everything strictly BELOW the animated node is baked in; the
            // node's own transform is what the clip replaces per frame.
            let local = node_local_under(node_index, def.node, parents, rests);
            let mirrored = node_is_mirrored(node_index, parents, rests);
            pack_node_stream(json, acc, n, &local, mirrored, &mut stream, lanes)?;
        }
        // A marked node with no geometry under it is a trigger volume, not a
        // moving part — nothing to draw and nothing to collide with.
        if !stream.is_drawable() {
            continue;
        }
        let layers = stream.layers(json, bin, material_names);
        out.push(AnimPart {
            name: def.name,
            states: def.states,
            default: def.default,
            kind: def.kind,
            numbers: def.numbers,
            strings: def.strings,
            parent: parents[def.node]
                .map(|p| node_world(p, parents, rests))
                .unwrap_or_else(Mat4f::identity),
            rest: rests[def.node],
            clip: def.clip,
            vertices: stream.vertices,
            indices: stream.indices,
            layers,
            min: stream.min,
            max: stream.max,
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn build_driven_parts(
    json: &Val,
    acc: &Accessors,
    bin: &[u8],
    node_vals: &[Val],
    rests: &[NodeTrs],
    parents: &[Option<usize>],
    defs: Vec<DrivenNodeDef>,
    owner_of: &[Option<usize>],
    material_names: &[Arc<str>],
    lanes: &mut AoLaneUsage,
) -> Result<Vec<DrivenPart>, String> {
    let mut out = Vec::with_capacity(defs.len());
    for (part_index, def) in defs.into_iter().enumerate() {
        let mut stream = PartStream::new();
        for (node_index, node) in node_vals.iter().enumerate() {
            if owner_of.get(node_index).copied().flatten() != Some(part_index) {
                continue;
            }
            let local = node_local_under(node_index, def.node, parents, rests);
            let mirrored = node_is_mirrored(node_index, parents, rests);
            pack_node_stream(json, acc, node, &local, mirrored, &mut stream, lanes)?;
        }
        if !stream.is_drawable() {
            // A distance level that hides the part's geometry (an LOD owner
            // without its mesh) leaves it out of this level only: its pivot
            // and drive stay with the full-detail model, which the owning
            // object queries and poses. Anything else is an authoring error.
            let hidden = node_vals.iter().enumerate().any(|(node_index, node)| {
                owner_of.get(node_index).copied().flatten() == Some(part_index)
                    && node.get("mesh").is_none()
                    && node.get("extensions").and_then(|e| e.get("MSFT_lod")).is_some()
            });
            if hidden {
                continue;
            }
            return Err(format!(
                "driven part {} has no drawable geometry",
                def.connection
            ));
        }
        let layers = stream.layers(json, bin, material_names);
        out.push(DrivenPart {
            connection: def.connection.into(),
            pivot: def.pivot,
            anchor: def.anchor,
            radius: def.radius,
            width: def.width,
            visual: def.visual,
            parent: parents[def.node]
                .map(|p| node_world(p, parents, rests))
                .unwrap_or_else(Mat4f::identity),
            rest: rests[def.node],
            vertices: stream.vertices,
            indices: stream.indices,
            layers,
            min: stream.min,
            max: stream.max,
        });
    }
    Ok(out)
}

fn materials_have_lightmap(json: &Val) -> bool {
    let Some(mats) = json.get("materials") else {
        return false;
    };
    for m in mats.arr() {
        if m.get("extras").and_then(|e| e.get("lightmapTexture")).is_some() {
            return true;
        }
    }
    false
}

fn gltf_prim_detail(json: &Val, prim: &Val) -> (Option<usize>, [f32; 2]) {
    let mat = prim
        .get("material")
        .and_then(Val::usize)
        .and_then(|mi| json.get("materials").and_then(|m| m.idx(mi)));
    let extra = match mat.and_then(|m| m.get("extras")) {
        Some(e) => e,
        None => return (None, [0.0, 0.0]),
    };
    let det = match extra.get("detailTexture") {
        Some(d) => d,
        None => return (None, [0.0, 0.0]),
    };
    let ti = match det.get("index").and_then(Val::usize) {
        Some(i) => i,
        None => return (None, [0.0, 0.0]),
    };
    let src = json
        .get("textures")
        .and_then(|t| t.idx(ti))
        .and_then(|t| t.get("source"))
        .and_then(Val::usize);
    let sx = det
        .get("scale")
        .and_then(|s| s.idx(0))
        .and_then(Val::f64)
        .unwrap_or(1.0) as f32;
    let sy = det
        .get("scale")
        .and_then(|s| s.idx(1))
        .and_then(Val::f64)
        .unwrap_or(sx as f64) as f32;
    (src, [sx, sy])
}

fn first_detail_layer(
    layers: &[StaticDrawLayer],
    spans: &[PrimSpan],
    json: &Val,
    bin: &[u8],
) -> (Option<Vec<u8>>, [f32; 2]) {
    if let Some(layer) = layers.iter().find(|l| l.detail_png.is_some()) {
        return (layer.detail_png.clone(), layer.detail_scale);
    }
    if let Some(span) = spans.iter().find(|s| s.detail_image.is_some()) {
        let png = span
            .detail_image
            .and_then(|i| gltf_embedded_png(json, bin, i));
        return (png, span.detail_scale);
    }
    (None, [0.0, 0.0])
}

fn gltf_prim_image_index(json: &Val, prim: &Val) -> usize {
    prim.get("material")
        .and_then(Val::usize)
        .and_then(|mi| json.get("materials").and_then(|m| m.idx(mi)))
        .and_then(|m| m.get("pbrMetallicRoughness"))
        .and_then(|p| p.get("baseColorTexture"))
        .and_then(|t| t.get("index"))
        .and_then(Val::usize)
        .and_then(|ti| {
            json.get("textures")
                .and_then(|t| t.idx(ti))
                .and_then(|t| t.get("source"))
                .and_then(Val::usize)
        })
        .unwrap_or(0)
}

/// The PNG a GLB embeds as its base colour: the first material's
/// `baseColorTexture` image, else image 0. For callers that bind the
/// texture themselves (the skinned lane ignores glTF materials by design) and
/// receive only bytes — a model streamed from an asset store has no pack
/// `colormap.png` beside it; its atlas is inside the GLB.
pub fn embedded_base_color_png(glb: &[u8]) -> Option<Vec<u8>> {
    if glb.len() < 12 || &glb[0..4] != b"glTF" {
        return None;
    }
    let mut json_chunk: Option<&[u8]> = None;
    let mut bin_chunk: &[u8] = &[];
    let mut at = 12;
    while at + 8 <= glb.len() {
        let len = u32::from_le_bytes(glb[at..at + 4].try_into().ok()?) as usize;
        let kind = &glb[at + 4..at + 8];
        let data = glb.get(at + 8..at + 8 + len)?;
        match kind {
            b"JSON" => json_chunk = Some(data),
            b"BIN\0" => bin_chunk = data,
            _ => {}
        }
        at += 8 + len + (4 - len % 4) % 4;
    }
    let json = JsonParser::parse(json_chunk?).ok()?;
    let image = gltf_used_material_image(&json);
    gltf_embedded_png(&json, bin_chunk, image)
}

/// The base-colour image of the first material a mesh primitive actually
/// references (a GLB may carry unreferenced materials ahead of it), else of
/// materials[0], else image 0.
fn gltf_used_material_image(json: &Val) -> usize {
    let meshes = json.get("meshes").map(Val::arr).unwrap_or_default();
    let first_prim = meshes
        .iter()
        .flat_map(|mesh| mesh.get("primitives").map(Val::arr).unwrap_or_default())
        .find(|p| p.get("material").and_then(Val::usize).is_some());
    match first_prim {
        Some(prim) => gltf_prim_image_index(json, prim),
        None => json
            .get("materials")
            .and_then(|m| m.idx(0))
            .and_then(|m| m.get("pbrMetallicRoughness"))
            .and_then(|p| p.get("baseColorTexture"))
            .and_then(|t| t.get("index"))
            .and_then(Val::usize)
            .and_then(|ti| json.get("textures").and_then(|t| t.idx(ti)).and_then(|t| t.get("source")).and_then(Val::usize))
            .unwrap_or(0),
    }
}

/// The `uri` scheme of an image stored once outside the GLB and shared by
/// every model that names it (level products' material images). The host
/// resolves the key ([`set_shared_image_resolver`]).
pub const SHARED_IMAGE_SCHEME: &str = "makepad-image:";
static SHARED_IMAGE_RESOLVER: std::sync::OnceLock<fn(&str) -> Option<Vec<u8>>> = std::sync::OnceLock::new();
/// How this process finds a shared image's bytes by key (worker threads call
/// it, once per model naming the image: the bytes it returns are the copy
/// the model keeps).
pub fn set_shared_image_resolver(resolve: fn(&str) -> Option<Vec<u8>>) {
    let _ = SHARED_IMAGE_RESOLVER.set(resolve);
}

pub(crate) fn gltf_embedded_png(json: &Val, bin: &[u8], image_index: usize) -> Option<Vec<u8>> {
    let image = json.get("images").and_then(|i| i.idx(image_index))?;
    if let Some(key) = image.get("uri").and_then(Val::str).and_then(|u| u.strip_prefix(SHARED_IMAGE_SCHEME)) {
        return SHARED_IMAGE_RESOLVER.get().and_then(|resolve| resolve(key));
    }
    let bv = image.get("bufferView").and_then(Val::usize)?;
    let view = json.get("bufferViews").and_then(|v| v.idx(bv))?;
    let offset = view.get("byteOffset").and_then(Val::usize).unwrap_or(0);
    let length = view.get("byteLength").and_then(Val::usize)?;
    bin.get(offset..offset + length).map(<[u8]>::to_vec)
}

fn split_draw_layers(
    vertices: &[f32],
    indices: &[u32],
    raw_uv: &[[f32; 2]],
    prim_spans: &[PrimSpan],
    json: &Val,
    bin: &[u8],
    material_names: &[Arc<str>],
) -> Vec<StaticDrawLayer> {
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    struct LayerKey {
        surface: Option<usize>,
        image: usize,
        detail: i32,
        sx: u32,
        sy: u32,
        /// Material split for SHINY spans only: (metallic, roughness, ORM
        /// image). A matte span hashes to `None` no matter what its factors
        /// say, so every model that existed before the PBR lane produces
        /// byte-identical layers — the split can only ever be caused by a
        /// material an author deliberately made specular, where merging a
        /// chrome bumper with a rubber tyre would be the actual bug.
        pbr: Option<(u32, u32, usize)>,
    }
    // Surface materials that differ only in their base colour (which the
    // vertex tint already carries) share a layer: a script model declares
    // one material per colour of trim, and each was a draw of its own.
    // Anything with images, fur, a far stand-in or a plate keeps its own.
    let mut canonical: BTreeMap<usize, usize> = BTreeMap::new();
    {
        let mut seen: Vec<(Vec<u32>, usize)> = Vec::new();
        let mut materials: Vec<usize> = prim_spans.iter().filter_map(|s| s.material).collect();
        materials.sort_unstable();
        materials.dedup();
        for i in materials {
            let Some(sig) = plain_surface_signature(json, bin, i) else { continue };
            let first = match seen.iter().find(|(s, _)| *s == sig) {
                Some((_, first)) => *first,
                None => { seen.push((sig, i)); i }
            };
            canonical.insert(i, first);
        }
    }
    let key_of = |s: &PrimSpan| LayerKey {
        surface: s.material.filter(|i| gltf_material_is_surface(json,*i)).map(|i| canonical.get(&i).copied().unwrap_or(i)),
        image: s.image,
        detail: s.detail_image.map(|i| i as i32).unwrap_or(-1),
        sx: s.detail_scale[0].to_bits(),
        sy: s.detail_scale[1].to_bits(),
        pbr: s.is_shiny().then(|| {
            (
                s.metallic.to_bits(),
                s.roughness.to_bits(),
                s.orm_image.map(|i| i + 1).unwrap_or(0),
            )
        }),
    };
    let mut by_img = BTreeMap::new();
    let has_liquid = prim_spans.iter().any(|s| s.liquid);
    for span in prim_spans {
        if span.v1 <= span.v0 || span.i1 <= span.i0 || span.liquid {
            continue;
        }
        let v_end = (span.v1 * MODEL_VERTEX_FLOATS).min(vertices.len());
        let v_start = (span.v0 * MODEL_VERTEX_FLOATS).min(v_end);
        if v_end <= v_start {
            continue;
        }
        let (verts, inds, uvs, first, sole_material) = by_img.entry(key_of(span))
            .or_insert_with(|| (Vec::new(), Vec::new(), Vec::new(), span, span.material));
        // The first span supplies the shading. Only a material shared by every span can name the layer.
        if span.material != first.material {
            *sole_material = None;
        }
        let base = (verts.len() / MODEL_VERTEX_FLOATS) as u32;
        verts.extend_from_slice(&vertices[v_start..v_end]);
        if span.v1 <= raw_uv.len() {
            uvs.extend_from_slice(&raw_uv[span.v0..span.v1]);
        }
        for &idx in &indices[span.i0.min(indices.len())..span.i1.min(indices.len())] {
            inds.push(idx - span.v0 as u32 + base);
        }
    }
    // One layer draws as the merged stream — unless liquids must be left
    // out of it, which only the split layers do.
    if by_img.len() <= 1 && !has_liquid {
        return Vec::new();
    }
    let mut layers = Vec::with_capacity(by_img.len());
    for (_key, (verts, inds, uvs, span, sole_material)) in by_img {
        if inds.len() < 3 || verts.len() < MODEL_VERTEX_FLOATS * 3 {
            continue;
        }
        layers.push(StaticDrawLayer {
            name: sole_material.and_then(|i| material_names.get(i)).cloned().unwrap_or_default(),
            vertices: verts,
            indices: inds,
            uvs,
            texture_png: gltf_embedded_png(json, bin, span.image),
            detail_png: span
                .detail_image
                .and_then(|i| gltf_embedded_png(json, bin, i)),
            detail_scale: span.detail_scale,
            pbr: span.pbr(json, bin),
        });
    }
    if layers.len() <= 1 {
        Vec::new()
    } else {
        layers
    }
}

/// Everything but the base colour of an untextured surface material, for
/// merging layers; `None` when it has anything a colour cannot stand in for.
fn plain_surface_signature(json: &Val, bin: &[u8], index: usize) -> Option<Vec<u32>> {
    let s = gltf_material_surface(json, bin, index)?;
    let material = json.get("materials")?.idx(index)?;
    // Glass, sheet and coat terms keep their own layer: a colour cannot stand in.
    let mut optics = PbrMaterial::default();
    gltf_material_optics(json, index, &mut optics);
    if optics.has_optics() { return None; }
    let textured = material.get("pbrMetallicRoughness").is_some_and(|p| p.get("baseColorTexture").is_some() || p.get("metallicRoughnessTexture").is_some())
        || material.get("extras").is_some_and(|e| e.get("makepadMips").is_some());
    // A lamp keeps its own layer too: its emission changes per copy.
    if textured || s.fur.is_some() || s.normal_png.is_some() || s.occlusion_png.is_some() || s.emissive_png.is_some() || s.impostor > 0.0 || s.plate || s.msdf.is_some() || s.lamp.is_some() {
        return None;
    }
    let factor = |key: &str| material.get("pbrMetallicRoughness").and_then(|p| p.get(key)).and_then(Val::f64).unwrap_or(1.0) as f32;
    let (metallic, roughness) = (factor("metallicFactor"), factor("roughnessFactor"));
    Some(vec![
        s.emissive[0].to_bits(), s.emissive[1].to_bits(), s.emissive[2].to_bits(), s.alpha_mode as u32, s.alpha_cutoff.to_bits(),
        s.base_alpha.to_bits(), s.double_sided as u32, s.triplanar.to_bits(), s.wind.to_bits(), s.clearcoat.to_bits(),
        s.flake.to_bits(), s.rim.to_bits(), s.crown as u32, metallic.to_bits(), roughness.to_bits(),
    ])
}

/// How parallel two faces must be for a shared corner to smooth between
/// them. cos(35 degrees): a Kenney corner bevel meets its wall at 45+, so
/// bevel-to-wall goes hard; a cylinder's segments meet well inside it and
/// stay round.
const HARD_EDGE_DOT: f32 = 0.819;

/// Replace authored vertex normals with angle-thresholded corner normals,
/// un-indexing the mesh so every triangle corner can carry its own.
///
/// Per corner: the area-weighted average of the face normals of every face
/// sharing that POSITION (welded, so duplicated vertices count) that lies
/// within `HARD_EDGE_DOT` of this corner's own face. Area weighting keeps a
/// sliver from tipping a big wall's normal; the threshold is what turns the
/// authored corner smoothing into hard edges without flattening genuine
/// curves.
/// `authored` rides along untouched (the pre-rebuild normals, per vertex):
/// the un-indexing must keep it parallel to `pos` so the AO baker's
/// orientation tie-break can still read the artist's facing per corner.
#[allow(clippy::too_many_arguments)]
fn resolve_corner_normals(
    pos: &mut Vec<Vec3f>,
    nrm: &mut Vec<Vec3f>,
    authored: &mut Vec<Vec3f>,
    uv: &mut Vec<[f32; 2]>,
    tint: &mut Vec<[f32; 3]>,
    indices: &mut Vec<u32>,
    min: Vec3f,
    max: Vec3f,
) {
    let tri_count = indices.len() / 3;
    if tri_count == 0 {
        return;
    }
    // Unnormalised cross products: length is 2x the face's area, which is
    // exactly the weight the average wants.
    let mut fnorm = Vec::with_capacity(tri_count);
    for t in 0..tri_count {
        let (a, b, c) = (
            pos[indices[t * 3] as usize],
            pos[indices[t * 3 + 1] as usize],
            pos[indices[t * 3 + 2] as usize],
        );
        let (e1, e2) = (
            Vec3f { x: b.x - a.x, y: b.y - a.y, z: b.z - a.z },
            Vec3f { x: c.x - a.x, y: c.y - a.y, z: c.z - a.z },
        );
        fnorm.push(Vec3f {
            x: e1.y * e2.z - e1.z * e2.y,
            y: e1.z * e2.x - e1.x * e2.z,
            z: e1.x * e2.y - e1.y * e2.x,
        });
    }
    let unit = |v: Vec3f| {
        let l = (v.x * v.x + v.y * v.y + v.z * v.z).sqrt();
        if l < 1.0e-12 {
            None
        } else {
            Some(Vec3f { x: v.x / l, y: v.y / l, z: v.z / l })
        }
    };

    let span = (max.x - min.x)
        .max(max.y - min.y)
        .max(max.z - min.z)
        .max(1.0e-5);
    let inv_eps = 1.0 / (span * 1.0e-5);
    let quant = |p: Vec3f| {
        (
            (p.x * inv_eps).round() as i64,
            (p.y * inv_eps).round() as i64,
            (p.z * inv_eps).round() as i64,
        )
    };
    let mut at_position: std::collections::HashMap<(i64, i64, i64), Vec<u32>> =
        std::collections::HashMap::with_capacity(pos.len());
    for t in 0..tri_count {
        for k in 0..3 {
            at_position
                .entry(quant(pos[indices[t * 3 + k] as usize]))
                .or_default()
                .push(t as u32);
        }
    }

    let mut out_pos = Vec::with_capacity(tri_count * 3);
    let mut out_nrm = Vec::with_capacity(tri_count * 3);
    let mut out_authored = Vec::with_capacity(tri_count * 3);
    let mut out_uv = Vec::with_capacity(tri_count * 3);
    let mut out_tint = Vec::with_capacity(tri_count * 3);
    for t in 0..tri_count {
        let face = unit(fnorm[t]);
        for k in 0..3 {
            let vi = indices[t * 3 + k] as usize;
            // Degenerate face: no orientation of its own, keep the authored
            // normal — it rasterises nothing either way.
            let n = match face {
                None => nrm[vi],
                Some(f) => {
                    let mut acc = Vec3f { x: 0.0, y: 0.0, z: 0.0 };
                    for &ot in &at_position[&quant(pos[vi])] {
                        if let Some(of) = unit(fnorm[ot as usize]) {
                            if of.x * f.x + of.y * f.y + of.z * f.z > HARD_EDGE_DOT {
                                let w = fnorm[ot as usize];
                                acc.x += w.x;
                                acc.y += w.y;
                                acc.z += w.z;
                            }
                        }
                    }
                    unit(acc).unwrap_or(f)
                }
            };
            out_pos.push(pos[vi]);
            out_nrm.push(n);
            out_authored.push(authored[vi]);
            out_uv.push(uv[vi]);
            out_tint.push(tint[vi]);
        }
    }
    *indices = (0..(tri_count * 3) as u32).collect();
    *pos = out_pos;
    *nrm = out_nrm;
    *authored = out_authored;
    *uv = out_uv;
    *tint = out_tint;
}

/// Atlas uv into one f32 vertex lane as unorm16x2.
///
/// NOT `pack_pair_f16`. An f16's spacing near 1.0 is 2^-10 — one whole texel
/// of a 1024 atlas — so packing uvs as f16 snapped every vertex's uv by up to
/// half a texel in an arbitrary direction. On charts a few texels across that
/// warped the sampled field visibly: occlusion drifted off its crease and
/// every facade wore a slightly different smear. A unorm16 is uniform 1/65535
/// across [0,1] — 1/64th of a texel — and the atlas uv is by construction in
/// [0,1], which is the case f16 is the wrong tool for.
///
/// The shader unpacks with `unpack4u8` (little-endian bytes b0..b3) as
/// `(b0 + 256*b1) / 257` per axis — exact, because 255 * 257 = 65535.
pub fn pack_ao_uv(u: f32, v: f32) -> f32 {
    let q = |x: f32| (x.clamp(0.0, 1.0) * 65535.0 + 0.5) as u32;
    f32::from_bits(q(u) | (q(v) << 16))
}

/// Inverse of [`pack_ao_uv`]: recover the two halves the GPU will see.
///
/// Exists so a test can read back exactly what the shader fetches. Decoding
/// the SHIPPED bytes rather than keeping the pre-pack floats is the point — a
/// uv that survives in `f32` but lands wrong once packed is a real defect that
/// comparing against the unpacked value would hide.
pub fn unpack_ao_uv(packed: f32) -> [f32; 2] {
    let bits = packed.to_bits();
    [
        (bits & 0xFFFF) as f32 / 65535.0,
        (bits >> 16) as f32 / 65535.0,
    ]
}

/// Magic + version. Bumped whenever the vertex layout changes, so a stale
/// sidecar is IGNORED rather than silently sampled with the wrong stride.
const AOMESH_MAGIC: &[u8; 8] = b"AOMESH\x03\x00";

impl StaticModel {
    /// Serialise a baked model to its sidecar bytes.
    ///
    /// # Why a sidecar exists at all
    ///
    /// Baking un-indexes the mesh and assigns each triangle a patch in the
    /// pack's atlas, so the vertex list the tool produced and the UVs it wrote
    /// are two halves of one artefact. The runtime cannot re-derive either —
    /// it does not bake, and the atlas coordinates depend on the packing order
    /// of every OTHER model in the pack. Shipping the geometry next to the
    /// atlas is what makes the two agree by construction instead of by luck.
    pub fn to_aomesh(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.vertices.len() * 4 + self.indices.len() * 4 + 64);
        b.extend_from_slice(AOMESH_MAGIC);
        let uri = self.texture_uri.as_deref().unwrap_or("");
        for n in [
            self.vertices.len() as u32,
            self.indices.len() as u32,
            self.parts.len() as u32,
            uri.len() as u32,
        ] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        let put3 = |v: Vec3f, b: &mut Vec<u8>| {
            for f in [v.x, v.y, v.z] {
                b.extend_from_slice(&f.to_le_bytes());
            }
        };
        put3(self.min, &mut b);
        put3(self.max, &mut b);
        for f in &self.vertices {
            b.extend_from_slice(&f.to_le_bytes());
        }
        for i in &self.indices {
            b.extend_from_slice(&i.to_le_bytes());
        }
        for (lo, hi) in &self.parts {
            put3(*lo, &mut b);
            put3(*hi, &mut b);
        }
        b.extend_from_slice(uri.as_bytes());
        // Ground AO trails the uri so every offset before it is unchanged:
        // presence flag, then rect + plane, grid dims, pixel rows.
        match &self.ground_ao {
            None => b.extend_from_slice(&0u32.to_le_bytes()),
            Some(g) => {
                b.extend_from_slice(&1u32.to_le_bytes());
                for f in [g.x0, g.z0, g.x1, g.z1, g.y] {
                    b.extend_from_slice(&f.to_le_bytes());
                }
                b.extend_from_slice(&(g.w as u32).to_le_bytes());
                b.extend_from_slice(&(g.h as u32).to_le_bytes());
                b.extend_from_slice(&g.pixels);
            }
        }
        b
    }

    /// Parse sidecar bytes. `None` for anything unrecognised, truncated or of
    /// a different version — the caller falls back to the plain `.glb`, which
    /// renders correctly just without AO.
    pub fn from_aomesh(bytes: &[u8]) -> Option<StaticModel> {
        if bytes.len() < 8 + 16 + 24 || &bytes[..8] != AOMESH_MAGIC {
            return None;
        }
        // Nested fns rather than closures: several of these read the same
        // cursor, and closures capturing it would borrow-conflict.
        fn rd_u32(b: &[u8], o: &mut usize) -> u32 {
            let v = u32::from_le_bytes(b[*o..*o + 4].try_into().unwrap());
            *o += 4;
            v
        }
        fn rd_f32(b: &[u8], o: &mut usize) -> f32 {
            let v = f32::from_le_bytes(b[*o..*o + 4].try_into().unwrap());
            *o += 4;
            v
        }
        fn rd_v3(b: &[u8], o: &mut usize) -> Vec3f {
            Vec3f {
                x: rd_f32(b, o),
                y: rd_f32(b, o),
                z: rd_f32(b, o),
            }
        }

        let mut o = 8;
        let (nv, ni, np, nu) = (
            rd_u32(bytes, &mut o) as usize,
            rd_u32(bytes, &mut o) as usize,
            rd_u32(bytes, &mut o) as usize,
            rd_u32(bytes, &mut o) as usize,
        );
        if nv % MODEL_VERTEX_FLOATS != 0 || ni % 3 != 0 {
            return None;
        }
        // Every subsequent read is bounds-checked ONCE, here, so the readers
        // above can index directly.
        if bytes.len() < 24 + 24 + nv * 4 + ni * 4 + np * 24 + nu {
            return None;
        }
        let min = rd_v3(bytes, &mut o);
        let max = rd_v3(bytes, &mut o);
        let mut vertices = Vec::with_capacity(nv);
        for _ in 0..nv {
            vertices.push(rd_f32(bytes, &mut o));
        }
        let mut indices = Vec::with_capacity(ni);
        for _ in 0..ni {
            indices.push(rd_u32(bytes, &mut o));
        }
        let mut parts = Vec::with_capacity(np);
        for _ in 0..np {
            let lo = rd_v3(bytes, &mut o);
            parts.push((lo, rd_v3(bytes, &mut o)));
        }
        let texture_uri = if nu == 0 {
            None
        } else {
            Some(String::from_utf8(bytes[o..o + nu].to_vec()).ok()?)
        };
        o += nu;
        // Ground AO block. Bounds-checked stepwise — unlike the header
        // section it was not covered by the single check above.
        let ground_ao = {
            if bytes.len() < o + 4 {
                return None;
            }
            if rd_u32(bytes, &mut o) == 0 {
                None
            } else {
                if bytes.len() < o + 5 * 4 + 2 * 4 {
                    return None;
                }
                let (x0, z0, x1, z1, y) = (
                    rd_f32(bytes, &mut o),
                    rd_f32(bytes, &mut o),
                    rd_f32(bytes, &mut o),
                    rd_f32(bytes, &mut o),
                    rd_f32(bytes, &mut o),
                );
                let w = rd_u32(bytes, &mut o) as usize;
                let h = rd_u32(bytes, &mut o) as usize;
                if w == 0 || h == 0 || w > 4096 || h > 4096 || bytes.len() < o + w * h {
                    return None;
                }
                let pixels = bytes[o..o + w * h].to_vec();
                Some(crate::ao_atlas::GroundAo { x0, z0, x1, z1, y, w, h, pixels })
            }
        };
        // A sidecar whose indices point outside its own vertex list would be a
        // GPU read out of bounds, so it is rejected here rather than trusted.
        let vert_count = nv / MODEL_VERTEX_FLOATS;
        if indices.iter().any(|&i| i as usize >= vert_count) {
            return None;
        }
        Some(StaticModel {
            vertices,
            indices,
            texture_uri,
            // Sidecars carry their pack atlas by URI; embedded textures are
            // a generated-GLB concern and are not serialized. The same goes
            // for the material: an .aomesh is a Kenney-pack bake product, and
            // the default (1/1, no map) is not shiny, so a sidecar-loaded prop
            // keeps the diffuse shader exactly as it always has.
            texture_png: None,
            min,
            max,
            parts,
            ground_ao,
            draw_layers: Vec::new(),
            material_name: Arc::default(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            // The sidecar is an AO-bake product for stock props; a model with
            // moving parts is a level, which never goes through that tool.
            // Carrying them would mean versioning the format for a lane that
            // does not use it.
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None,
            liquids: Vec::new(),
            liquid_ranges: Vec::new(),
            pbr: PbrMaterial::default(),
        })
    }
}

#[cfg(test)]
mod sidecar_tests {
    use super::*;

    fn sample() -> StaticModel {
        StaticModel {
            material_name: Arc::default(),
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None,
            liquids: Vec::new(),
            liquid_ranges: Vec::new(),
            vertices: (0..MODEL_VERTEX_FLOATS as u32 * 3).map(|i| i as f32 * 0.25).collect(),
            indices: vec![0, 1, 2],
            texture_uri: Some("Textures/colormap.png".into()),
            texture_png: None,
            min: Vec3f { x: -1.0, y: 0.0, z: -2.0 },
            max: Vec3f { x: 1.0, y: 3.0, z: 2.0 },
            parts: vec![(
                Vec3f { x: -1.0, y: 0.0, z: -2.0 },
                Vec3f { x: 1.0, y: 3.0, z: 2.0 },
            )],
            draw_layers: Vec::new(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            ground_ao: Some(crate::ao_atlas::GroundAo {
                x0: -1.1,
                z0: -2.1,
                x1: 1.1,
                z1: 2.1,
                y: 0.0,
                w: 3,
                h: 2,
                pixels: vec![200, 150, 255, 255, 130, 255],
            }),
            pbr: PbrMaterial::default(),
        }
    }

    /// The sidecar is the ONLY carrier of baked AO UVs, so anything it loses
    /// in the round trip is AO the game never sees.
    #[test]
    fn a_sidecar_round_trips_every_field() {
        let m = sample();
        let back = StaticModel::from_aomesh(&m.to_aomesh()).expect("round trip");
        assert_eq!(back.vertices, m.vertices, "vertex floats changed");
        assert_eq!(back.indices, m.indices);
        assert_eq!(back.texture_uri, m.texture_uri);
        assert_eq!(back.parts.len(), m.parts.len());
        assert_eq!(back.min.y, m.min.y);
        assert_eq!(back.max.z, m.max.z);
        let (g, gb) = (m.ground_ao.as_ref().unwrap(), back.ground_ao.as_ref().unwrap());
        assert_eq!(gb.pixels, g.pixels, "ground AO pixels changed");
        assert_eq!((gb.w, gb.h), (g.w, g.h));
        assert_eq!(gb.x0, g.x0);
        assert_eq!(gb.y, g.y);
    }

    /// A stale or corrupt sidecar must be REJECTED, not half-read. Loading one
    /// with the wrong stride would sample the atlas through nonsense UVs, and
    /// out-of-range indices would be a GPU read past the vertex buffer.
    #[test]
    fn junk_is_rejected_rather_than_half_read() {
        assert!(StaticModel::from_aomesh(b"").is_none(), "empty accepted");
        assert!(StaticModel::from_aomesh(b"not-a-mesh-at-all").is_none(), "bad magic accepted");

        let good = sample().to_aomesh();
        assert!(
            StaticModel::from_aomesh(&good[..good.len() - 8]).is_none(),
            "truncated sidecar accepted"
        );

        let mut wrong_version = good.clone();
        wrong_version[6] = 0xFF;
        assert!(StaticModel::from_aomesh(&wrong_version).is_none(), "old version accepted");

        let mut bad_index = sample();
        bad_index.indices = vec![0, 1, 99];
        assert!(
            StaticModel::from_aomesh(&bad_index.to_aomesh()).is_none(),
            "index past the end of the vertex list accepted"
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn material_optics_import_without_a_metallic_roughness_block() {
        let json = r#"{"materials":[
            {"extensions":{
                "KHR_materials_transmission":{"transmissionFactor":0.75},
                "KHR_materials_ior":{"ior":1.33},
                "KHR_materials_volume":{"thicknessFactor":0.5,"attenuationColor":[0.5,0.25,1.0],"attenuationDistance":2.0},
                "KHR_materials_diffuse_transmission":{"diffuseTransmissionFactor":0.4,"diffuseTransmissionColorFactor":[0.2,0.8,0.1]}},
             "extras":{"makepadShading":{"clearcoat_roughness":0.3}}},
            {"extensions":{
                "KHR_materials_transmission":{"transmissionFactor":0.0},
                "KHR_materials_clearcoat":{"clearcoatRoughnessFactor":0.6}},
             "extras":{"makepadShading":{"clearcoat_roughness":0.3}}},
            {}]}"#;
        let parsed = JsonParser::parse(json.as_bytes()).unwrap();
        let material = |index| gltf_pbr_material(&parsed, &[], Some(index), (1.0, 1.0, None), true, false);
        let glass = material(0);
        assert_eq!((glass.transmission, glass.ior, glass.thickness, glass.attenuation_distance), (0.75, 1.33, 0.5, 2.0));
        assert_eq!(glass.attenuation_color, vec3f(0.5, 0.25, 1.0));
        assert_eq!((glass.subsurface, glass.subsurface_color), (0.4, vec3f(0.2, 0.8, 0.1)));
        assert_eq!(glass.clearcoat_roughness, 0.3, "the extras coat without the extension");
        let coated = material(1);
        assert_eq!((coated.transmission, coated.clearcoat_roughness), (0.0, 0.6), "the extension comes first");
        assert_eq!(material(2).clearcoat_roughness, 0.03);
    }

    #[test]
    fn crown_extras_keep_normal_modes_separate_when_layers_merge() {
        let positions = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let bin: Vec<u8> = positions.into_iter().flat_map(f32::to_le_bytes).collect();
        let json = r#"{"asset":{"version":"2.0"},
            "nodes":[{"mesh":0}],
            "meshes":[{"primitives":[
                {"attributes":{"POSITION":0},"material":0},
                {"attributes":{"POSITION":0},"material":1},
                {"attributes":{"POSITION":0},"material":2}]}],
            "materials":[
                {"extras":{"makepadSurface":true}},
                {"extras":{"makepadSurface":true,"makepadShading":{"crown":0.5}}},
                {"extras":{"makepadSurface":true,"makepadShading":{"crown":1.0}}}],
            "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}],
            "bufferViews":[{"buffer":0,"byteOffset":0,"byteLength":36}],
            "buffers":[{"byteLength":36}]}"#;
        let parsed = JsonParser::parse(json.as_bytes()).unwrap();
        for (index, crown) in [(0, false), (1, false), (2, true)] {
            assert_eq!(gltf_material_surface(&parsed, &bin, index).unwrap().crown, crown, "crown is enabled only above 0.5 on material {index}");
        }
        let model = StaticModel::parse_glb(&glb_from(json.into(), bin)).unwrap();
        assert_eq!(model.draw_layers.len(), 2, "crown and card normals must keep separate draws");
        for crown in [false, true] {
            let layer = model.draw_layers.iter().find(|l| l.pbr.surface.as_ref().unwrap().crown == crown).unwrap();
            assert_eq!(layer.indices.len(), if crown { 3 } else { 6 }, "only matching normal modes merge");
        }
    }

    #[test]
    fn msdf_extras_roundtrip_colours_and_plate_geometry() {
        let shading = makepad_gltf::GlbShading {
            msdf: 1.0, plate: 1.0, msdf_fill: [0.25, 0.5, 0.75, 0.5],
            msdf_border: [0.75, 0.125, 0.25, 1.0], msdf_border_width: 3.0, msdf_range: 8.0,
            msdf_plate_cells: Some([0.5, 0.1, 0.0, 0.1]), ..Default::default()
        };
        let material = makepad_gltf::GlbPbrMaterial {
            fur: None, shading: Some(shading), base_color: [0.1, 0.1, 0.1, 1.0], metallic: 0.0, roughness: 0.6,
            normal_scale: 1.0, occlusion_strength: 1.0, emissive: [0.0; 3], emissive_strength: 1.0,
            alpha_mode: "MASK".into(), alpha_cutoff: 0.5, double_sided: false,
            base_color_texture: None, metallic_roughness_texture: None, normal_texture: None,
            occlusion_texture: None, emissive_texture: None,
        };
        let mesh = makepad_gltf::write_glb_mesh(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2]);
        let glb = makepad_gltf::augment_glb_pbr(&mesh, &[material], &[makepad_gltf::GlbPbrPrimitive {
            mesh: 0, primitive: 0, material: 0, colors: Vec::new(), tangents: Vec::new(),
        }]).unwrap();
        let len = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
        let json = JsonParser::parse(&glb[20..20 + len]).unwrap();
        let index = json.get("meshes").unwrap().idx(0).unwrap().get("primitives").unwrap().idx(0).unwrap().get("material").unwrap().usize().unwrap();
        let surface = gltf_material_surface(&json, &[], index).unwrap();
        let msdf = surface.msdf.unwrap();
        assert_eq!(msdf.fill, shading.msdf_fill.map(|v|v as f32));
        assert_eq!(msdf.border, shading.msdf_border.map(|v|v as f32));
        assert_eq!((msdf.border_width, msdf.range), (3.0, 8.0));
        assert_eq!(msdf.plate_cells, shading.msdf_plate_cells.map(|c|c.map(|v|v as f32)));
        assert!(matches!(surface.base_semantic(), crate::material_surface::PixelSemantic::Data));
        assert_eq!((surface.alpha_mode, surface.alpha_cutoff), (1, 0.5));
        for (mode, expected) in [("OPAQUE", 0), ("MASK", 1), ("BLEND", 2)] {
            let json = JsonParser::parse(format!(r#"{{"materials":[{{"alphaMode":"{mode}","extras":{{"makepadSurface":true}}}}]}}"#).as_bytes()).unwrap();
            let old = gltf_material_surface(&json, &[], 0).unwrap();
            assert!(old.msdf.is_none());
            assert_eq!(old.alpha_mode, expected);
        }
    }

    #[test]
    fn driven_wheel_visual_metadata_is_optional_and_validated() {
        let node = |visual: &str| JsonParser::parse(format!(
            r#"{{"extras":{{"kind":"vehicle_wheel","connection":"wheel_front_left","pivot":[0,0,0],"anchor":[1,0,2],"radius":0.35,"width":0.24{visual}}}}}"#
        ).as_bytes()).unwrap();
        let legacy = collect_driven_nodes(&[node("")]).unwrap();
        assert!(legacy[0].visual.is_none());
        let valid = collect_driven_nodes(&[node(r#", "visual":{"steer_gain":0.55,"steer_max":0.32,"compression":0.08,"droop":0.10}"#)]).unwrap();
        assert_eq!(valid[0].visual.unwrap().pose(0.8,-0.4),(0.32,-0.10));
        assert_eq!(legacy[0].anchor,valid[0].anchor);
        assert_eq!(legacy[0].radius,valid[0].radius);
        for visual in [
            "null", "{}",
            r#"{"steer_gain":0.55,"steer_max":0.32,"compression":0.08}"#,
            r#"{"steer_gain":2,"steer_max":0.32,"compression":0.08,"droop":0.10}"#,
            r#"{"steer_gain":0.55,"steer_max":-0.32,"compression":0.08,"droop":0.10}"#,
            r#"{"steer_gain":0.55,"steer_max":1.3,"compression":0.08,"droop":0.10}"#,
            r#"{"steer_gain":0.55,"steer_max":0.32,"compression":-0.08,"droop":0.10}"#,
            r#"{"steer_gain":0.55,"steer_max":0.32,"compression":0.08,"droop":6}"#,
        ] {
            let result = collect_driven_nodes(&[node(&format!(",\"visual\":{visual}"))]);
            assert!(result.is_err(),"accepted invalid visual metadata {visual}");
        }
    }

    /// A single-triangle GLB built in code, so the parser is covered without
    /// requiring the downloaded catalogue.
    fn tiny_glb(with_node_translation: bool) -> Vec<u8> {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in positions {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let node = if with_node_translation {
            r#"{"mesh":0,"translation":[10.0,0.0,0.0]}"#
        } else {
            r#"{"mesh":0}"#
        };
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{node}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}}}}]}}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}}],
            "bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{}}}],
            "buffers":[{{"byteLength":{}}}],
            "images":[{{"uri":"Textures/colormap.png"}}]}}"#,
            bin.len(),
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bin);
        out
    }

    /// How the door node of [`rooms_and_door_glb`] is marked up.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Door {
        /// A plain node: geometry flattens into the level like any wall.
        Plain,
        /// The importer's contract: `extras.states` + a same-named clip.
        Animated,
        /// Extras and an animation the parser has no contract for. The
        /// parity case — this must behave exactly like `Plain`.
        Unknown,
        /// HALF the contract: states, but no clip named like the node. An
        /// importer mismatch, and it must fall back to plain geometry
        /// rather than to a part that cannot move.
        StatesNoClip,
    }

    fn glb_from(json: String, bin: Vec<u8>) -> Vec<u8> {
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(b"JSON");
        out.extend_from_slice(&json_bytes);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(b"BIN\0");
        out.extend_from_slice(&bin);
        out
    }

    /// A bush (wide, short, standing on y = 0) with its far stand-in: the bake's square
    /// quad around the bush's centre reaches below the ground. A copy is grounded by the
    /// model's bounds, so the quad must not be in them, nor in the collider mesh (a tree's
    /// stand-in was a wall through it); it still draws, from its own layer. A model that is
    /// nothing but a stand-in keeps the stand-in's own bounds.
    #[test]
    fn a_far_stand_in_draws_but_is_not_part_of_the_body() {
        let body: [[f32; 3]; 12] = [
            [-2.0, 0.0, -2.0], [2.0, 0.0, -2.0], [0.0, 1.0, 0.0], [2.0, 0.0, -2.0], [2.0, 0.0, 2.0], [0.0, 1.0, 0.0],
            [2.0, 0.0, 2.0], [-2.0, 0.0, 2.0], [0.0, 1.0, 0.0], [-2.0, 0.0, 2.0], [-2.0, 0.0, -2.0], [0.0, 1.0, 0.0],
        ];
        let quad: [[f32; 3]; 6] = [[-2.0, -1.5, 0.0], [2.0, -1.5, 0.0], [2.0, 2.5, 0.0], [-2.0, -1.5, 0.0], [2.0, 2.5, 0.0], [-2.0, 2.5, 0.0]];
        let glb = |parts: &[&[[f32; 3]]], materials: &[&str]| {
            let mut bin = Vec::new();
            let (mut views, mut accessors, mut primitives) = (Vec::new(), Vec::new(), Vec::new());
            for (i, part) in parts.iter().enumerate() {
                views.push(format!(r#"{{"buffer":0,"byteOffset":{},"byteLength":{}}}"#, bin.len(), part.len() * 12));
                accessors.push(format!(r#"{{"bufferView":{i},"componentType":5126,"count":{},"type":"VEC3"}}"#, part.len()));
                primitives.push(format!(r#"{{"attributes":{{"POSITION":{i}}},"material":{i}}}"#));
                for p in part.iter() { for f in p { bin.extend_from_slice(&f.to_le_bytes()); } }
            }
            let json = format!(r#"{{"asset":{{"version":"2.0"}},"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{}]}}],"materials":[{}],"accessors":[{}],"bufferViews":[{}],"buffers":[{{"byteLength":{}}}]}}"#,
                primitives.join(","), materials.join(","), accessors.join(","), views.join(","), bin.len());
            glb_from(json, bin)
        };
        let leaves = r#"{"name":"leaves"}"#;
        let stand_in = r#"{"name":"stand-in","alphaMode":"MASK","extras":{"makepadShading":{"impostor":50.0}}}"#;
        let close = |a: Vec3f, b: [f32; 3]| (a.x - b[0]).abs() < 1e-6 && (a.y - b[1]).abs() < 1e-6 && (a.z - b[2]).abs() < 1e-6;

        let bush = StaticModel::parse_glb(&glb(&[&body, &quad], &[leaves, stand_in])).unwrap();
        assert!(close(bush.min, [-2.0, 0.0, -2.0]) && close(bush.max, [2.0, 1.0, 2.0]),
            "bounds are the body's, so a grounded copy stands on its base: {:?}..{:?}", bush.min, bush.max);
        assert_eq!(bush.parts.len(), 1, "the stand-in is no collider or occluder part");
        assert_eq!((bush.vertices.len() / MODEL_VERTEX_FLOATS, bush.indices.len()), (12, 12), "the merged (collision) mesh is the body's");
        assert!(bush.vertices.chunks_exact(MODEL_VERTEX_FLOATS).all(|v| v[1] >= 0.0), "no stand-in corner in the merged mesh");
        assert_eq!(bush.draw_layers.len(), 2, "the stand-in still draws, from its own layer");
        assert!(bush.draw_layers.iter().any(|l| l.indices.len() == 6 && l.pbr.surface.as_ref().is_some_and(|s| s.impostor > 0.0)),
            "the drawn stand-in layer keeps its two triangles");

        let alone = StaticModel::parse_glb(&glb(&[&quad], &[stand_in])).unwrap();
        assert!(close(alone.min, [-2.0, -1.5, 0.0]) && close(alone.max, [2.0, 2.5, 0.0]),
            "a model that is only a stand-in keeps its bounds: {:?}..{:?}", alone.min, alone.max);
        assert_eq!(alone.indices.len(), 6, "and its mesh");
    }

    /// Two rooms and a door, the shape the classic-map importer exports:
    /// the door node's REST transform is the open pose (lifted 3 up) and the
    /// clip runs closed (t=0, on the floor) to open (t=1, lifted).
    pub(crate) fn rooms_and_door_glb(door: Door) -> Vec<u8> {
        // Room A, room B, door — one triangle each, so the streams are easy
        // to count.
        let room_a: [f32; 9] = [0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0, 4.0, 0.0];
        let room_b: [f32; 9] = [8.0, 0.0, 0.0, 12.0, 0.0, 0.0, 8.0, 4.0, 0.0];
        let door_tri: [f32; 9] = [5.0, 0.0, 0.0, 7.0, 0.0, 0.0, 5.0, 3.0, 0.0];
        let times: [f32; 2] = [0.0, 1.0];
        let moves: [f32; 6] = [0.0, 0.0, 0.0, 0.0, 3.0, 0.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in room_a.iter().chain(&room_b).chain(&door_tri).chain(&times).chain(&moves) {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        let door_node = match door {
            Door::Plain => r#"{"name":"door_1","mesh":2,"translation":[0.0,3.0,0.0]}"#.to_string(),
            Door::Animated => concat!(
                r#"{"name":"door_1","mesh":2,"translation":[0.0,3.0,0.0],"#,
                r#""extras":{"states":["closed","open"],"default":"open","#,
                r#""kind":"door","axis":"y","travel":3.0}}"#
            )
            .to_string(),
            Door::Unknown => concat!(
                r#"{"name":"door_1","mesh":2,"translation":[0.0,3.0,0.0],"#,
                r#""extras":{"tag":"scenery","weight":2.0}}"#
            )
            .to_string(),
            Door::StatesNoClip => concat!(
                r#"{"name":"door_1","mesh":2,"translation":[0.0,3.0,0.0],"#,
                r#""extras":{"states":["closed","open"],"default":"open"}}"#
            )
            .to_string(),
        };
        let animations = match door {
            Door::Plain => String::new(),
            // The decoy clip drives the SAME node with the same channel but
            // under a different name, which is the whole recognition test.
            Door::Animated | Door::Unknown | Door::StatesNoClip => format!(
                r#""animations":[{{"name":"{}","samplers":[{{"input":3,"output":4,"interpolation":"LINEAR"}}],"channels":[{{"sampler":0,"target":{{"node":2,"path":"translation"}}}}]}}],"#,
                if door == Door::Animated { "door_1" } else { "spin" }
            ),
        };
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"name":"room_a","mesh":0}},{{"name":"room_b","mesh":1}},{door_node}],
            "meshes":[
              {{"primitives":[{{"attributes":{{"POSITION":0}}}}]}},
              {{"primitives":[{{"attributes":{{"POSITION":1}}}}]}},
              {{"primitives":[{{"attributes":{{"POSITION":2}}}}]}}],
            {animations}
            "accessors":[
              {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":2,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":3,"componentType":5126,"count":2,"type":"SCALAR"}},
              {{"bufferView":4,"componentType":5126,"count":2,"type":"VEC3"}}],
            "bufferViews":[
              {{"buffer":0,"byteOffset":0,"byteLength":36}},
              {{"buffer":0,"byteOffset":36,"byteLength":36}},
              {{"buffer":0,"byteOffset":72,"byteLength":36}},
              {{"buffer":0,"byteOffset":108,"byteLength":8}},
              {{"buffer":0,"byteOffset":116,"byteLength":24}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            bin.len()
        );
        glb_from(json, bin)
    }

    /// The importer's door contract, end to end: the door leaves the level's
    /// static stream and comes back as a part the game can drive.
    #[test]
    fn a_marked_door_node_becomes_an_anim_part() {
        let m = StaticModel::parse_glb(&rooms_and_door_glb(Door::Animated)).unwrap();
        assert_eq!(m.anim_parts.len(), 1, "one door");
        // The two rooms only — the door's triangle is NOT in the level.
        assert_eq!(m.vertex_count(), 6);
        assert_eq!(m.triangle_count(), 2);

        let part = &m.anim_parts[0];
        assert_eq!(part.name, "door_1");
        assert_eq!(part.states, vec!["closed".to_string(), "open".to_string()]);
        assert_eq!(part.default, 1, "extras.default names the open state");
        assert_eq!(part.kind.as_deref(), Some("door"));
        assert_eq!(part.strings.get("axis").map(String::as_str), Some("y"));
        assert_eq!(part.numbers.get("travel").copied(), Some(3.0));
        assert_eq!(part.vertices.len(), 3 * MODEL_VERTEX_FLOATS);
        assert_eq!(part.indices.len(), 3);
        assert_eq!(part.layers.len(), 1, "a part always has a layer to draw");
        assert_eq!(part.layers[0].indices.len(), 3);

        // The clip: t=0 is closed (on the floor), t=end is open (lifted 3).
        assert!((part.duration() - 1.0).abs() < 1.0e-6);
        assert!((part.state_time(0) - 0.0).abs() < 1.0e-6);
        assert!((part.state_time(1) - 1.0).abs() < 1.0e-6);
        let closed = part.transform_at(part.state_time(0));
        let open = part.transform_at(part.state_time(1));
        assert!(closed.v[13].abs() < 1.0e-6, "closed sits at y=0");
        assert!((open.v[13] - 3.0).abs() < 1.0e-6, "open is lifted 3");
        // Half way is half way: the state machine's whole premise.
        assert!((part.transform_at(0.5).v[13] - 1.5).abs() < 1.0e-6);
        // The file's rest pose IS the default (open) pose.
        assert!((part.rest_transform().v[13] - 3.0).abs() < 1.0e-6);
        // Local bounds are the door's own, unmoved by the rest transform.
        assert!((part.min.y - 0.0).abs() < 1.0e-6 && (part.max.y - 3.0).abs() < 1.0e-6);
        // The model's bounds still cover the door where it rests.
        assert!(m.max.y >= 5.99, "door bounds fold in: {}", m.max.y);
        // One slab is one collider.
        let boxes = part.collider_boxes();
        assert!(!boxes.is_empty());
        assert!(boxes.iter().all(|(lo, hi)| hi.x > lo.x && hi.y > lo.y));
    }

    /// Generic glTF clips target node IDs and remain playable without a
    /// game-specific node/name convention; unknown extras are ignored.
    #[test]
    fn unknown_extras_do_not_hide_a_generic_node_clip() {
        let plain = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
        let animated = StaticModel::parse_glb(&rooms_and_door_glb(Door::Unknown)).unwrap();
        assert!(plain.anim_parts.is_empty());
        assert_eq!(animated.anim_parts.len(),1);
        let part=&animated.anim_parts[0];
        assert_eq!(part.kind.as_deref(),Some("asset-animation"));
        assert_eq!(animated.indices.len()+part.indices.len(),plain.indices.len());
        assert!((part.transform_at(0.5).v[13]-1.5).abs()<1e-6);
        assert_eq!(animated.min.y,plain.min.y);
        assert_eq!(animated.max.y,plain.max.y);
    }

    /// Unmatched game states do not claim a generic glTF animation. The
    /// ordinary node-targeted clip remains independently playable.
    #[test]
    fn unmatched_states_fall_back_to_the_generic_node_clip() {
        let animated = StaticModel::parse_glb(&rooms_and_door_glb(Door::StatesNoClip)).unwrap();
        assert_eq!(animated.anim_parts.len(),1);
        let part=&animated.anim_parts[0];
        assert_eq!(part.kind.as_deref(),Some("asset-animation"));
        assert!(part.clip.hierarchy.is_some());
        assert!((part.transform_at(1.0).v[13]-3.0).abs()<1e-6);
    }

    /// A room plus a `sky` node, the shape the classic-map importer exports.
    /// `projection` of `None` marks the node with no projection at all;
    /// `layers` picks one or two textured primitives on the sky mesh.
    pub(crate) fn room_and_sky_glb(projection: Option<&str>, layers: usize) -> Vec<u8> {
        let room: [f32; 9] = [0.0, 0.0, 0.0, 4.0, 0.0, 0.0, 0.0, 4.0, 0.0];
        let sky_a: [f32; 9] = [0.0, 8.0, 0.0, 4.0, 8.0, 0.0, 0.0, 12.0, 0.0];
        let sky_b: [f32; 9] = [4.0, 8.0, 0.0, 8.0, 8.0, 0.0, 4.0, 12.0, 0.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in room.iter().chain(&sky_a).chain(&sky_b) {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        // Stand-in PNGs: the parser carries image bytes through verbatim and
        // only the GPU upload decodes them, so a marker string proves which
        // image landed in which layer far more legibly than a real PNG.
        let (png_a, png_b) = (b"sky-image-a".as_slice(), b"sky-image-b".as_slice());
        let a_at = bin.len();
        bin.extend_from_slice(png_a);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let b_at = bin.len();
        bin.extend_from_slice(png_b);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let extras = match projection {
            Some(p) => format!(
                r#","extras":{{"kind":"sky","projection":"{p}","repeat":4,"texture":"SKY1","speeds":[8.0,16.0],"offset":0.25}}"#
            ),
            None => String::new(),
        };
        let sky_prims = if layers > 1 {
            r#"{"attributes":{"POSITION":1},"material":0},{"attributes":{"POSITION":2},"material":1}"#
        } else {
            r#"{"attributes":{"POSITION":1},"material":0}"#
        };
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"name":"room","mesh":0}},{{"name":"sky","mesh":1{extras}}}],
            "meshes":[
              {{"primitives":[{{"attributes":{{"POSITION":0}}}}]}},
              {{"primitives":[{sky_prims}]}}],
            "materials":[
              {{"pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}}}}}},
              {{"pbrMetallicRoughness":{{"baseColorTexture":{{"index":1}}}}}}],
            "textures":[{{"source":0}},{{"source":1}}],
            "images":[
              {{"bufferView":3,"mimeType":"image/png"}},
              {{"bufferView":4,"mimeType":"image/png"}}],
            "accessors":[
              {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":2,"componentType":5126,"count":3,"type":"VEC3"}}],
            "bufferViews":[
              {{"buffer":0,"byteOffset":0,"byteLength":36}},
              {{"buffer":0,"byteOffset":36,"byteLength":36}},
              {{"buffer":0,"byteOffset":72,"byteLength":36}},
              {{"buffer":0,"byteOffset":{a_at},"byteLength":{}}},
              {{"buffer":0,"byteOffset":{b_at},"byteLength":{}}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            png_a.len(),
            png_b.len(),
            bin.len()
        );
        glb_from(json, bin)
    }

    /// The importer's sky contract: the faces leave the level's stream and
    /// come back as a part the sky shader draws by view direction.
    #[test]
    fn a_sky_node_leaves_the_static_stream() {
        let m = StaticModel::parse_glb(&room_and_sky_glb(Some("cylinder"), 1)).unwrap();
        let sky = m.sky.as_ref().expect("sky part");
        assert_eq!(sky.projection, SkyProjection::Cylinder);
        assert_eq!(sky.repeat, 4.0);
        assert_eq!(sky.texture.as_deref(), Some("SKY1"));
        assert_eq!(sky.speeds, vec![8.0, 16.0]);
        assert_eq!(sky.offset, 0.25, "the map's static sky phase");
        assert_eq!(sky.v_span, SKY_DEFAULT_V_SPAN);
        assert_eq!(sky.images.len(), 1);
        assert_eq!(sky.images[0], b"sky-image-a");
        // The room alone is the level; the sky face is not walked on, lit or
        // shadowed with it.
        assert_eq!(m.vertex_count(), 3);
        assert_eq!(sky.vertices.len(), 3 * MODEL_VERTEX_FLOATS);
        assert_eq!(sky.triangle_count(), 1);
        // Its bounds still count toward the model's, or it culls with a hole.
        assert!(m.max.y >= 11.99, "sky bounds fold in: {}", m.max.y);
        assert!((sky.max.y - 12.0).abs() < 1.0e-5);
    }

    /// Quake's sky is two layers, and which is which is the whole effect:
    /// layer order is primitive order.
    #[test]
    fn a_quake_sky_keeps_both_layers_in_primitive_order() {
        let m = StaticModel::parse_glb(&room_and_sky_glb(Some("quake_scroll"), 2)).unwrap();
        let sky = m.sky.as_ref().expect("sky part");
        assert_eq!(sky.projection, SkyProjection::QuakeScroll);
        assert_eq!(sky.images.len(), 2);
        assert_eq!(sky.images[0], b"sky-image-a");
        assert_eq!(sky.images[1], b"sky-image-b");
        assert_eq!(sky.vertices.len(), 6 * MODEL_VERTEX_FLOATS);
        // The layers counter-scroll from the map's phase: back 8 units a
        // second, front 16.
        assert_eq!(sky.scroll(0, 2.0), 0.25 + 16.0);
        assert_eq!(sky.scroll(1, 2.0), 0.25 + 32.0);
        assert_eq!(sky.scroll(2, 2.0), 0.25, "a missing layer only ever sits at the phase");
    }

    /// PARITY. A projection this engine has no mapping for must leave the
    /// faces as ordinary geometry — a newer importer degrades, it never gets
    /// a sky painted with the wrong maths.
    #[test]
    fn an_unknown_or_absent_projection_stays_static() {
        let plain = StaticModel::parse_glb(&room_and_sky_glb(None, 1)).unwrap();
        assert!(plain.sky.is_none());
        assert_eq!(plain.vertex_count(), 6, "sky faces flatten in");

        let future = StaticModel::parse_glb(&room_and_sky_glb(Some("octahedral"), 1)).unwrap();
        assert!(future.sky.is_none(), "unknown projection is not a sky");
        let bits = |m: &StaticModel| -> Vec<u32> {
            m.vertices.iter().map(|f| f.to_bits()).collect()
        };
        assert_eq!(bits(&plain), bits(&future));
        assert_eq!(plain.indices, future.indices);
    }

    /// The direction mapping itself — the half a GPU cannot be asked about
    /// in a test, and the half that renders a plausible-looking WRONG sky
    /// when it drifts.
    #[test]
    fn a_doom_sky_wraps_four_times_and_stretches_over_the_band() {
        let m = StaticModel::parse_glb(&room_and_sky_glb(Some("cylinder"), 1)).unwrap();
        let sky = m.sky.as_ref().unwrap();
        let dir = |x: f32, y: f32, z: f32| Vec3f { x, y, z };

        // A quarter turn of the compass is a QUARTER of the image at
        // repeat 1, and a whole image at repeat 4 — which is exactly why
        // Doom's 256-wide strip reads as detailed rather than smeared.
        let ahead = sky.direction_uv(dir(0.0, 0.0, 1.0), 0, 0.0);
        let right = sky.direction_uv(dir(1.0, 0.0, 0.0), 0, 0.0);
        // Both carry the map's static phase; what matters is the SPAN
        // between them — a quarter turn is a whole image at repeat 4.
        assert!((ahead[0] - 0.25).abs() < 1.0e-5, "{ahead:?}");
        assert!((right[0] - 1.25).abs() < 1.0e-5, "repeat 4: {right:?}");
        // The horizon is the middle row wherever you face.
        assert!((ahead[1] - 0.5).abs() < 1.0e-5 && (right[1] - 0.5).abs() < 1.0e-5);

        // Vertically the image spans a BAND: v_span 0.5 puts the top of the
        // image at +45 degrees, and everything above it clamps there rather
        // than repeating the sky upside down over the player.
        let up45 = sky.direction_uv(dir(0.0, 1.0, 1.0), 0, 0.0);
        assert!(up45[1].abs() < 1.0e-5, "45 up is the top row: {up45:?}");
        let zenith = sky.direction_uv(dir(0.0, 1.0, 0.0), 0, 0.0);
        assert_eq!(zenith[1], 0.0, "straight up clamps");
        let nadir = sky.direction_uv(dir(0.0, -1.0, 0.0), 0, 0.0);
        assert_eq!(nadir[1], 1.0, "below the horizon clamps");
    }

    #[test]
    fn a_quake_sky_counter_scrolls_its_two_layers() {
        let m = StaticModel::parse_glb(&room_and_sky_glb(Some("quake_scroll"), 2)).unwrap();
        let sky = m.sky.as_ref().unwrap();
        let dir = Vec3f { x: 0.3, y: 0.6, z: 1.0 };
        // Same ray, same moment, different layers: the offset between them
        // is the whole effect — two identical clouds sliding apart.
        let back = sky.direction_uv(dir, 0, 1.0);
        let front = sky.direction_uv(dir, 1, 1.0);
        let delta = front[0] - back[0];
        assert!((delta - (16.0 - 8.0) * 0.0078125).abs() < 1.0e-6, "{delta}");
        // And a still clock is a still sky.
        let a = sky.direction_uv(dir, 1, 0.0);
        let b = sky.direction_uv(dir, 1, 0.0);
        assert_eq!(a, b);
    }

    #[test]
    fn an_equirect_sky_covers_the_whole_sphere() {
        let m = StaticModel::parse_glb(&room_and_sky_glb(Some("cube"), 1)).unwrap();
        let sky = m.sky.as_ref().unwrap();
        let dir = |x: f32, y: f32, z: f32| Vec3f { x, y, z };
        // Longitude round the middle of the image, latitude top to bottom.
        assert!((sky.direction_uv(dir(0.0, 0.0, 1.0), 0, 0.0)[0] - 0.75).abs() < 1.0e-5);
        assert!((sky.direction_uv(dir(1.0, 0.0, 0.0), 0, 0.0)[0] - 1.0).abs() < 1.0e-5);
        assert!((sky.direction_uv(dir(0.0, 0.0, 1.0), 0, 0.0)[1] - 0.5).abs() < 1.0e-5);
        // Poles stop a hair short so the wrap sampler cannot fetch the
        // opposite pole's row.
        assert!(sky.direction_uv(dir(0.0, 1.0, 0.0), 0, 0.0)[1] > 0.0);
        assert!(sky.direction_uv(dir(0.0, -1.0, 0.0), 0, 0.0)[1] < 1.0);
    }

    #[test]
    fn sky_projection_names_round_trip() {
        for name in ["cylinder", "quake_scroll", "cube"] {
            let p = SkyProjection::from_name(name).expect(name);
            assert_eq!(p.as_str(), name);
        }
        assert!(SkyProjection::from_name("cylindrical").is_none());
        // The shader branches on these codes; they must stay distinct and in
        // the order its comparisons assume.
        assert!(SkyProjection::Cylinder.code() < SkyProjection::QuakeScroll.code());
        assert!(SkyProjection::QuakeScroll.code() < SkyProjection::Cube.code());
    }

    /// A model with no sky node keeps `None` — and so does every fixture the
    /// older tests pin.
    #[test]
    fn plain_models_gain_no_sky() {
        for glb in [tiny_glb(false), rooms_and_door_glb(Door::Animated)] {
            assert!(StaticModel::parse_glb(&glb).unwrap().sky.is_none());
        }
    }

    /// The pre-existing fixtures must parse exactly as before: no anim parts,
    /// and the streams the older tests pin.
    #[test]
    fn plain_models_gain_no_anim_parts() {
        for glb in [tiny_glb(false), tiny_glb(true)] {
            let m = StaticModel::parse_glb(&glb).unwrap();
            assert!(m.anim_parts.is_empty());
            assert_eq!(m.vertex_count(), 3);
        }
    }

    #[test]
    fn splat_surface_parameters_parse_with_legacy_defaults() {
        let json = JsonParser::parse(br#"{"layers":[{"relief":0.04,"wet":0.6,"puddles":0.25}]}"#).unwrap();
        let splat = gltf_splat(&json, &[], &json).unwrap();
        assert_eq!((splat.layers[0].relief, splat.layers[0].wet, splat.layers[0].puddles), (0.04, 0.6, 0.25));
        assert_eq!((splat.width, splat.rows), (1.0, 1.0), "a single surface needs no weight grid");
        let old = JsonParser::parse(br#"{"layers":[{}]}"#).unwrap();
        let old = gltf_splat(&old, &[], &old).unwrap();
        assert_eq!((old.layers[0].relief, old.layers[0].wet, old.layers[0].puddles), (0.0, 0.0, 0.0));
        assert_eq!(old.layers[0].macro_variation, [0.0; 4], "no macro variation unless a layer asks");
        assert!(!old.layers[0].stochastic, "legacy layers keep repeat tiling");
        let varied = JsonParser::parse(br#"{"layers":[{"macro":[0.2,0.05,0.1,14]}]}"#).unwrap();
        assert_eq!(gltf_splat(&varied, &[], &varied).unwrap().layers[0].macro_variation, [0.2, 0.05, 0.1, 14.0]);
        let tiling = JsonParser::parse(br#"{"layers":[{"tiling":"stochastic"},{"tiling":"repeat"}]}"#).unwrap();
        let tiling = gltf_splat(&tiling, &[], &tiling).unwrap();
        assert!(tiling.layers[0].stochastic, "stochastic tiling enables hex-tiled reads");
        assert!(!tiling.layers[1].stochastic, "explicit repeat keeps ordinary tiling");
    }

    #[test]
    fn material_bytes_reach_the_shader_lane_bit_exact() {
        let patterns = [[0; 4], [255; 4], [0, 0, 0xc0, 0x7f], [1, 0, 0x80, 0x7f],
            [0, 0, 0, 0x80], [1, 0, 0, 0], [13, 49, 129, 253]];
        let positions = [[0., 0., 0.], [1., 0., 0.], [1., 1., 0.], [0., 1., 0.],
            [-1., 1., 0.], [-1., 0., 0.], [0., -1., 0.]];
        let part = makepad_gltf::GlbTexturedPart {
            positions: &positions, indices: &[0, 1, 2, 0, 3, 4, 0, 5, 6], normals: None, uvs: &[],
            material_bytes: Some(&patterns), colors: None, base_color_png: b"base", base_color_factor: None,
            lightmap_png: Some(b"light"), lightmap_uvs: Some(&[[0.25, 0.75]; 7]), detail_png: None, detail_scale: [0.; 2],
        };
        let glb = makepad_gltf::write_glb_mesh_textured_parts(&[part], false);
        let chunks = makepad_gltf::split_glb(&glb).unwrap();
        let with = |from: &str, to: &str| {
            assert!(chunks.json.contains(from), "writer fixture contains {from}");
            glb_from(chunks.json.replace(from, to), chunks.bin.to_vec())
        };
        let check = |stream: &[f32]| {
            assert_eq!(stream.len(), positions.len() * MODEL_VERTEX_FLOATS, "every source vertex reaches the packed stream");
            for (position, bytes) in positions.iter().zip(patterns) {
                let v = stream.chunks_exact(MODEL_VERTEX_FLOATS).find(|v| &v[..3] == position)
                    .expect("source position present in packed stream");
                let bits = v[AO_LANE].to_bits();
                assert_eq!(bits, u32::from_le_bytes(bytes), "raw AO-lane bits at {position:?}");
                let decoded = [0, 8, 16, 24].map(|shift| {
                    let channel = ((bits >> shift) & 255u32) as f32 / 255.0;
                    (channel * 255.0).round() as u8
                });
                assert_eq!(decoded, bytes, "unpack4u8 channel order and values at {position:?}");
            }
        };
        check(&StaticModel::parse_glb(&glb).expect("valid raw byte stream").vertices);
        let sky = with(r#""mesh":0"#, r#""mesh":0,"extras":{"kind":"sky","projection":"cylinder"}"#);
        check(&StaticModel::parse_glb(&sky).unwrap().sky.expect("sky uses the node packer").vertices);

        for (from, to) in [(r#""type":"VEC4""#, r#""type":"VEC3""#),
            (r#""componentType":5121"#, r#""componentType":5123"#),
            (r#""componentType":5121"#, r#""componentType":5121,"normalized":true"#)] {
            let err = StaticModel::parse_glb(&with(from, to)).err().expect("invalid material accessor rejected");
            assert!(err.contains("_MATERIAL_BYTES"), "malformed attribute is named in {err}");
        }
        let json = JsonParser::parse(chunks.json.as_bytes()).unwrap();
        let acc = Accessors { json: &json, bin: chunks.bin };
        let prim = json.get("meshes").unwrap().idx(0).unwrap().get("primitives").unwrap().idx(0).unwrap();
        let mut atlas = AoLaneUsage { atlas: true, ..Default::default() };
        let lane = atlas.primitive(&acc, prim, prim.get("attributes").unwrap(), positions.len(), 0).unwrap();
        assert!(matches!(lane, PrimitiveLane::Neutral) && atlas.reported_bytes, "an atlas reserves the lane and reports the omitted bytes");
        let band = with(r#""lightmapTexture":"#, r#""makepadSplat":{"band":{}},"lightmapTexture":"#);
        let band = StaticModel::parse_glb(&band).unwrap();
        assert!(band.vertices.chunks_exact(MODEL_VERTEX_FLOATS).all(|v| v[AO_LANE].to_bits() == pack_ao_uv(0.25, 0.75).to_bits()),
            "a road band keeps its coordinates when the primitive also carries material bytes");
        let morph = with(r#""mode":4"#, r#""mode":4,"targets":[{}]"#);
        let morph = StaticModel::parse_glb(&morph).unwrap();
        for (i, v) in morph.vertices.chunks_exact(MODEL_VERTEX_FLOATS).enumerate() {
            assert_eq!(v[AO_LANE].to_bits(), (i as f32).to_bits(), "morph source index takes precedence at vertex {i}");
        }
    }

    #[test]
    fn parses_a_static_mesh_without_a_skin() {
        let m = StaticModel::parse_glb(&tiny_glb(false)).unwrap();
        assert_eq!(m.vertex_count(), 3);
        assert_eq!(m.triangle_count(), 1);
        assert_eq!(m.texture_uri.as_deref(), Some("Textures/colormap.png"));
        assert_eq!(m.vertices.len(), 3 * MODEL_VERTEX_FLOATS);
        assert!(m.draw_layers.is_empty(), "one image is still a single draw");
    }

    #[test]
    fn parse_glb_keeps_one_draw_layer_per_embedded_image() {
        let positions_a: [[f32; 3]; 3] = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let positions_b: [[f32; 3]; 3] = [[2.0, 0.0, 0.0], [3.0, 0.0, 0.0], [2.0, 1.0, 0.0]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        let indices = [0u32, 1, 2];
        let glb = makepad_gltf::write_glb_mesh_textured_parts(
            &[
                makepad_gltf::GlbTexturedPart {
                    material_bytes: None,
                    positions: &positions_a,
                    uvs: &uvs,
                    indices: &indices,
                    base_color_png: b"png-layer-a",
                    normals: None,
                    base_color_factor: None,
                    colors: None,
                    lightmap_png: None,
                    lightmap_uvs: None,
                    detail_png: None,
                    detail_scale: [1.0, 1.0],
                },
                makepad_gltf::GlbTexturedPart {
                    material_bytes: None,
                    positions: &positions_b,
                    uvs: &uvs,
                    indices: &indices,
                    base_color_png: b"png-layer-b",
                    normals: None,
                    base_color_factor: None,
                    colors: None,
                    lightmap_png: None,
                    lightmap_uvs: None,
                    detail_png: None,
                    detail_scale: [1.0, 1.0],
                },
            ],
            true,
        );
        let m = StaticModel::parse_glb(&glb).expect("two-part glb");
        assert_eq!(m.draw_layers.len(), 2, "each embedded image is its own draw");
        let pngs: Vec<_> = m
            .draw_layers
            .iter()
            .filter_map(|l| l.texture_png.as_deref())
            .collect();
        assert!(pngs.contains(&b"png-layer-a".as_slice()));
        assert!(pngs.contains(&b"png-layer-b".as_slice()));
        assert_eq!(
            m.draw_layers.iter().map(|l| l.indices.len()).sum::<usize>(),
            6
        );
    }

    /// COLOR_0 vertex colors (float VEC3, the trellis/gltf-writer shape)
    /// multiply into the packed tint lane.
    #[test]
    fn color0_multiplies_into_vertex_tint() {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let colors: [f32; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.5, 1.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in positions {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        for f in colors {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"mesh":0}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0,"COLOR_0":1}}}}]}}],
            "accessors":[
              {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":1,"componentType":5126,"count":3,"type":"VEC3"}}],
            "bufferViews":[
              {{"buffer":0,"byteOffset":0,"byteLength":36}},
              {{"buffer":0,"byteOffset":36,"byteLength":36}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);

        let m = StaticModel::parse_glb(&glb).unwrap();
        assert_eq!(m.vertex_count(), 3);
        // No material -> tint 1.0; the packed colour lane is the vertex
        // colour itself. pack_unorm8x4 order: r | g<<8 | b<<16 | ao<<24.
        let unpack = |v: f32| {
            let bits = v.to_bits();
            [
                (bits & 255) as f32 / 255.0,
                ((bits >> 8) & 255) as f32 / 255.0,
                ((bits >> 16) & 255) as f32 / 255.0,
            ]
        };
        let c0 = unpack(m.vertices[5]);
        let c2 = unpack(m.vertices[2 * MODEL_VERTEX_FLOATS + 5]);
        assert!((c0[0] - 1.0).abs() < 0.01 && c0[1] < 0.01 && c0[2] < 0.01, "{c0:?}");
        assert!(
            (c2[0] - 0.5).abs() < 0.01 && (c2[1] - 0.5).abs() < 0.01 && (c2[2] - 1.0).abs() < 0.01,
            "{c2:?}"
        );
    }

    /// A GLB whose materials[0] is an unreferenced palette (the script-model
    /// writer's shape) draws with the texture of the material its primitive
    /// USES: sampling materials[0]'s placeholder drew single-material script
    /// models white.
    #[test]
    fn single_material_models_take_the_used_materials_texture() {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
        let palette: &[u8] = b"PALETTE-PNG-BYTES";
        let leaf: &[u8] = b"LEAF-PNG-BYTES!!";
        let mut bin: Vec<u8> = Vec::new();
        for f in positions {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        let (p0, p1) = (bin.len(), bin.len() + palette.len());
        bin.extend_from_slice(palette);
        bin.extend_from_slice(leaf);
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"mesh":0}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"material":1}}]}}],
            "materials":[
              {{"pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}}}}}},
              {{"pbrMetallicRoughness":{{"baseColorTexture":{{"index":1}}}}}}],
            "textures":[{{"source":0}},{{"source":1}}],
            "images":[{{"bufferView":1,"mimeType":"image/png"}},{{"bufferView":2,"mimeType":"image/png"}}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}}],
            "bufferViews":[
              {{"buffer":0,"byteOffset":0,"byteLength":36}},
              {{"buffer":0,"byteOffset":{p0},"byteLength":{}}},
              {{"buffer":0,"byteOffset":{p1},"byteLength":{}}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            palette.len(),
            leaf.len(),
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);

        let m = StaticModel::parse_glb(&glb).unwrap();
        assert!(m.draw_layers.is_empty(), "one material is one layer: the main texture draws it");
        assert_eq!(m.texture_png.as_deref(), Some(leaf));
        assert_eq!(embedded_base_color_png(&glb).as_deref(), Some(leaf));
    }

    /// Script-model materials (every one a surface) that differ only in
    /// their colour share one draw layer, each part keeping its colour in
    /// the vertex tint; a different finish, or an emissive, stays apart.
    #[test]
    fn surfaces_differing_only_in_colour_share_a_layer() {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in positions {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        let material = |name: &str, rgb: &str, rough: f32, extra: &str| format!(
            r#"{{"name":"{name}","pbrMetallicRoughness":{{"baseColorFactor":[{rgb},1],"roughnessFactor":{rough},"metallicFactor":0}}{extra},"extras":{{"makepadSurface":true}}}}"#);
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"mesh":0}}],
            "meshes":[{{"primitives":[
              {{"attributes":{{"POSITION":0}},"material":0}},
              {{"attributes":{{"POSITION":0}},"material":1}},
              {{"attributes":{{"POSITION":0}},"material":2}},
              {{"attributes":{{"POSITION":0}},"material":3}}]}}],
            "materials":[{},{},{},{}],
            "accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}}],
            "bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":36}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            material("Dark trim", "0.1,0.1,0.1", 0.9, ""),
            material("Light trim", "0.8,0.8,0.8", 0.9, ""),
            material("Gloss", "0.1,0.1,0.1", 0.5, ""),
            material("Lamp", "0.9,0.1,0.1", 0.9, r#","emissiveFactor":[1,0,0]"#),
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);

        let m = StaticModel::parse_glb(&glb).unwrap();
        let tris: Vec<usize> = m.draw_layers.iter().map(|l| l.indices.len() / 3).collect();
        assert_eq!(tris.len(), 3, "dark and light matte merge; the glossy and the lamp stay apart: {tris:?}");
        assert!(tris.contains(&2));
        // The merged layer still carries both colours in its vertex tint.
        let merged = m.draw_layers.iter().find(|l| l.indices.len() == 6).unwrap();
        assert!(merged.name.is_empty(), "a layer containing both trim materials cannot be addressed by name");
        let reds: std::collections::BTreeSet<u32> = merged.vertices.chunks_exact(MODEL_VERTEX_FLOATS).map(|v| v[5].to_bits() & 0xff).collect();
        assert_eq!(reds.len(), 2, "two tints in one layer");
    }

    /// A splat terrain (level terrain_mesh → level glb): an opaque base part
    /// and an alpha-masked overlay part over the SAME triangles with the
    /// splat weight in COLOR_0 alpha. The overlay must become its own layer
    /// AFTER the base, keep its MASK surface and carry the weight per vertex,
    /// and both keep the terrain's triplanar scale.
    #[test]
    fn splat_overlays_parse_as_masked_layers_after_their_base() {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let mut bin: Vec<u8> = Vec::new();
        for f in positions {
            bin.extend_from_slice(&f.to_le_bytes());
        }
        // COLOR_0 as normalized ubyte VEC4: white, alpha 0.7 (weight 0.45).
        for _ in 0..3 {
            bin.extend_from_slice(&[255, 255, 255, 179]);
        }
        let png_at = bin.len();
        let png: &[u8] = b"TERRAIN-PNG!";
        bin.extend_from_slice(png);
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},
            "nodes":[{{"mesh":0}}],
            "meshes":[{{"primitives":[
              {{"attributes":{{"POSITION":0}},"material":0}},
              {{"attributes":{{"POSITION":0,"COLOR_0":1}},"material":1}}]}}],
            "materials":[
              {{"name":"Rock","pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}},"roughnessFactor":1,"metallicFactor":0}},"extras":{{"makepadMips":true,"makepadTriplanar":0.25}}}},
              {{"name":"Moss","pbrMetallicRoughness":{{"baseColorTexture":{{"index":0}},"roughnessFactor":1,"metallicFactor":0}},"alphaMode":"MASK","alphaCutoff":0.5,"extras":{{"makepadMips":true,"makepadTriplanar":0.25}}}}],
            "textures":[{{"source":0}}],
            "images":[{{"bufferView":2,"mimeType":"image/png"}}],
            "accessors":[
              {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
              {{"bufferView":1,"componentType":5121,"normalized":true,"count":3,"type":"VEC4"}}],
            "bufferViews":[
              {{"buffer":0,"byteOffset":0,"byteLength":36}},
              {{"buffer":0,"byteOffset":36,"byteLength":12}},
              {{"buffer":0,"byteOffset":{png_at},"byteLength":{}}}],
            "buffers":[{{"byteLength":{}}}]}}"#,
            png.len(),
            bin.len()
        );
        let mut json_bytes = json.into_bytes();
        while json_bytes.len() % 4 != 0 {
            json_bytes.push(b' ');
        }
        while bin.len() % 4 != 0 {
            bin.push(0);
        }
        let mut glb = Vec::new();
        glb.extend_from_slice(b"glTF");
        glb.extend_from_slice(&2u32.to_le_bytes());
        let total = 12 + 8 + json_bytes.len() + 8 + bin.len();
        glb.extend_from_slice(&(total as u32).to_le_bytes());
        glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"JSON");
        glb.extend_from_slice(&json_bytes);
        glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        glb.extend_from_slice(b"BIN\0");
        glb.extend_from_slice(&bin);

        let m = StaticModel::parse_glb(&glb).unwrap();
        assert_eq!(m.draw_layers.len(), 2);
        assert_eq!(m.draw_layers[0].name.as_ref(), "Rock");
        assert_eq!(m.draw_layers[1].name.as_ref(), "Moss");
        let modes: Vec<_> = m.draw_layers.iter().map(|l| l.pbr.surface.as_ref().map(|s| s.alpha_mode)).collect();
        assert_eq!(modes, vec![Some(0), Some(1)], "base first, the MASK overlay after it");
        let alpha = |l: &StaticDrawLayer| l.vertices.chunks_exact(MODEL_VERTEX_FLOATS).map(|v| (v[5].to_bits() >> 24) as u8).collect::<Vec<_>>();
        assert_eq!(alpha(&m.draw_layers[1]), vec![179; 3], "the splat weight rides the colour lane");
        // Terrain asks for world-position triplanar texturing (cliffs).
        for l in &m.draw_layers {
            assert_eq!(l.pbr.surface.as_ref().map(|s| s.triplanar), Some(0.25));
        }
    }

    /// The node transform must be folded into the vertices, not dropped —
    /// dropping it is why a prop would silently render at the origin.
    #[test]
    fn node_transform_is_baked_into_vertices() {
        let m = StaticModel::parse_glb(&tiny_glb(true)).unwrap();
        assert!(
            (m.min.x - 10.0).abs() < 1.0e-5,
            "translation not baked: min.x = {}",
            m.min.x
        );
        assert!((m.max.x - 11.0).abs() < 1.0e-5);
    }

    #[test]
    fn rejects_non_glb_input() {
        assert!(StaticModel::parse_glb(b"not a gltf at all").is_err());
        assert!(StaticModel::parse_glb(&[]).is_err());
    }

    /// A house is walls + roof + door frame, so its collider must be several
    /// boxes with the doorway left as a GAP. One AABB would make the door
    /// solid, which is the difference between a building and a rock.
    #[test]
    fn collider_parts_keep_structure_and_drop_trim() {
        let model = StaticModel {
            material_name: Arc::default(),
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None,
            liquids: Vec::new(),
            liquid_ranges: Vec::new(),
            vertices: Vec::new(),
            indices: Vec::new(),
            texture_uri: None,
            texture_png: None,
            min: Vec3f { x: -2.0, y: 0.0, z: -2.0 },
            max: Vec3f { x: 2.0, y: 3.0, z: 2.0 },
            parts: vec![
                // Two wall slabs either side of a doorway.
                (Vec3f { x: -2.0, y: 0.0, z: -2.0 }, Vec3f { x: -0.5, y: 3.0, z: 2.0 }),
                (Vec3f { x: 0.5, y: 0.0, z: -2.0 }, Vec3f { x: 2.0, y: 3.0, z: 2.0 }),
                // A door handle: substantial in no axis, must be dropped.
                (Vec3f { x: -0.4, y: 1.2, z: 1.9 }, Vec3f { x: -0.3, y: 1.3, z: 2.0 }),
            ],
            draw_layers: Vec::new(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            ground_ao: None,
            pbr: PbrMaterial::default(),
        };
        let parts = model.collider_parts();
        assert_eq!(parts.len(), 2, "expected two walls, got {parts:?}");
        // And the doorway between them really is open.
        let gap = parts.iter().all(|(a, b)| !(a.x < 0.0 && b.x > 0.0));
        assert!(gap, "a collider spans the doorway: {parts:?}");
    }

    /// A gallows is four POSTS and some beams. Posts are thin in x and z —
    /// the old "substantial in two axes" rule filed them as trim, and the
    /// player ran clean through the legs of every pole-built prop. A post
    /// (tall, starts at the ground) must survive; a high hanging rod (a
    /// lintel bracket) is still trim.
    #[test]
    fn collider_parts_keep_posts_and_drop_hanging_trim() {
        let model = StaticModel {
            material_name: Arc::default(),
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None,
            liquids: Vec::new(),
            liquid_ranges: Vec::new(),
            vertices: Vec::new(),
            indices: Vec::new(),
            texture_uri: None,
            texture_png: None,
            min: Vec3f { x: -2.0, y: 0.0, z: -2.0 },
            max: Vec3f { x: 2.0, y: 3.0, z: 2.0 },
            parts: vec![
                // A leg: 0.2 × 2.4 × 0.2, starting on the ground.
                (Vec3f { x: -1.9, y: 0.0, z: -1.9 }, Vec3f { x: -1.7, y: 2.4, z: -1.7 }),
                // A hanging rod up top, same girth: trim, must drop.
                (Vec3f { x: 0.0, y: 2.5, z: 0.0 }, Vec3f { x: 0.2, y: 2.9, z: 0.2 }),
            ],
            draw_layers: Vec::new(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            ground_ao: None,
            pbr: PbrMaterial::default(),
        };
        let parts = model.collider_parts();
        assert_eq!(parts.len(), 1, "the leg survives, the rod does not: {parts:?}");
        assert!(parts[0].0.y < 0.1, "the survivor is the ground-standing leg");
    }

    /// Low-res by design: a prop with many primitives must not produce a
    /// collider per screw. The biggest boxes carry the shape.
    #[test]
    fn collider_parts_are_capped() {
        let mut parts = Vec::new();
        for i in 0..40 {
            let x = i as f32 * 0.5;
            parts.push((
                Vec3f { x, y: 0.0, z: 0.0 },
                Vec3f { x: x + 2.0, y: 2.0, z: 2.0 },
            ));
        }
        let model = StaticModel {
            material_name: Arc::default(),
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None,
            liquids: Vec::new(),
            liquid_ranges: Vec::new(),
            vertices: Vec::new(),
            indices: Vec::new(),
            texture_uri: None,
            texture_png: None,
            min: Vec3f { x: 0.0, y: 0.0, z: 0.0 },
            max: Vec3f { x: 22.0, y: 2.0, z: 2.0 },
            parts,
            draw_layers: Vec::new(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            ground_ao: None,
            pbr: PbrMaterial::default(),
        };
        assert!(model.collider_parts().len() <= 8);
    }

    /// A road tile is paint plus kerb plus sidewalk, and only the paint is
    /// drivable. Its collider has to say so.
    ///
    /// The tile is thinner than one voxel cell, so the grid holds a single
    /// layer of columns and each column's height lives ONLY in its tight
    /// bounds. Merging the carriageway columns in with the kerb columns
    /// raised the whole tile to kerb height, and a car parked on a street
    /// stood 7 cm over the asphalt it is drawn on — the reported "the kenney
    /// car wheels are like 5 cm above the road", with the suspension exact
    /// and the road wrong.
    #[test]
    fn a_flat_tile_collides_at_its_carriageway_not_its_kerb() {
        // A Kenney city road tile, to the millimetre: 1 x 0.02 x 1, bottom at
        // 0, carriageway at 0.01 over |z| < 0.4, sidewalk at 0.02 outside it.
        // A SHELL, like the real art — no interior triangles anywhere.
        let mut v: Vec<f32> = Vec::new();
        let mut idx: Vec<u32> = Vec::new();
        let mut quad = |a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]| {
            let base = (v.len() / MODEL_VERTEX_FLOATS) as u32;
            for p in [a, b, c, d] {
                v.extend_from_slice(&p);
                v.extend(std::iter::repeat(0.0).take(MODEL_VERTEX_FLOATS - 3));
            }
            idx.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        };
        let (lo, hi) = (-0.5f32, 0.5f32);
        let (kerb, road, top) = (0.4f32, 0.01f32, 0.02f32);
        // Bottom.
        quad([lo, 0.0, lo], [hi, 0.0, lo], [hi, 0.0, hi], [lo, 0.0, hi]);
        // Carriageway top.
        quad([lo, road, -kerb], [hi, road, -kerb], [hi, road, kerb], [lo, road, kerb]);
        // Sidewalk tops.
        for (z0, z1) in [(lo, -kerb), (kerb, hi)] {
            quad([lo, top, z0], [hi, top, z0], [hi, top, z1], [lo, top, z1]);
            // Kerb face, sidewalk edge down to the paint.
            let zk = if z0 == lo { -kerb } else { kerb };
            quad([lo, road, zk], [hi, road, zk], [hi, top, zk], [lo, top, zk]);
        }
        // Outer walls, full thickness.
        for z in [lo, hi] {
            quad([lo, 0.0, z], [hi, 0.0, z], [hi, top, z], [lo, top, z]);
        }
        for x in [lo, hi] {
            quad([x, 0.0, lo], [x, 0.0, hi], [x, top, hi], [x, top, lo]);
        }
        let boxes = voxel_boxes(
            &v,
            &idx,
            Vec3f { x: lo, y: 0.0, z: lo },
            Vec3f { x: hi, y: top, z: hi },
        );
        assert!(!boxes.is_empty(), "a road tile with no collider at all");

        // Sample the tile across its width. Every point of the carriageway
        // must be drivable, and drivable AT THE PAINT — a wheel resting on
        // 0.02 there is resting on a kerb spread over the road.
        let surface_at = |x: f32, z: f32| -> Option<f32> {
            boxes
                .iter()
                .filter(|(a, b)| x >= a.x && x <= b.x && z >= a.z && z <= b.z)
                .map(|(_, b)| b.y)
                .fold(None, |acc: Option<f32>, y| Some(acc.map_or(y, |a| a.max(y))))
        };
        for z in [-0.35f32, -0.2, 0.0, 0.2, 0.35] {
            let y = surface_at(0.0, z).unwrap_or_else(|| panic!("no collider over the road at z={z}"));
            assert!(
                (y - road).abs() < 1.0e-4,
                "the carriageway collides at {y} instead of the paint at {road} (z={z})"
            );
        }
        // The sidewalk is still there to stand on, at its own height.
        for z in [-0.45f32, 0.45] {
            let y = surface_at(0.0, z).unwrap_or_else(|| panic!("no collider over the sidewalk at z={z}"));
            assert!(
                (y - top).abs() < 1.0e-4,
                "the sidewalk collides at {y}, not at {top} (z={z})"
            );
        }
        // Solid down to the tile's own floor: a raycast from above has to
        // stop, and a mover must not fall through the paint.
        assert!(
            boxes.iter().all(|(a, _)| a.y.abs() < 1.0e-4),
            "a tile collider that does not reach its own base: {boxes:?}"
        );
    }
}
