//! The world's generic items (KERNELS.md §3.2) on the renderer's model
//! lanes. A host makes geometry resident once ([`Renderer::register_geometry`],
//! keyed by the `GeometryId` its items name); each frame, every Mesh and
//! Instances item becomes model instances drawn by the same lanes, shadows
//! and clustered lights as a game's props. A (geometry, material) pair is
//! one uploaded model, built on first use: the base colour rides the
//! instance tint, so only the rest of the material keys it. Unlit, blended,
//! masked and IBL items draw through built-in Splash materials
//! (custom_material.rs); a Splash material is drawn by the program a host
//! installed under [`splash_material_name`].
//!
//! Lines, points and cards are the host's (render-lines, the compositor):
//! the model lanes do not draw them. Kernel-written buffers resolve through
//! [`Renderer::resolve_buffer`] (makepad-render-kernels).
use super::*;
use crate::custom_material::DrawSceneCustom;
use crate::material_surface::MaterialSurface;
use makepad_render_material::{HookMask, HookSet, MaterialDesc};
use makepad_scene::{
    BaseKind, Blend, BufferRef, GeometryId, GeometryRef, InstanceSource, ItemFlags, ItemKind, LayoutId, LightingModel,
    MaterialFrame, MaterialKind, Side, TextureRef,
};
use crate::material_surface::{PixelSemantic, PreparedTexture};
use std::collections::HashMap;
use std::sync::Arc;

/// Packed instance records of [`TransformTint`] (`InstanceSource::Packed`
/// with this layout).
pub const LAYOUT_TRANSFORM_TINT: LayoutId = LayoutId(1);

/// One instance of `LAYOUT_TRANSFORM_TINT`: a column-major model matrix, a
/// linear RGBA tint (alpha is the instance's opacity) and a glow: light the
/// copy gives off in its own colour (the material's base colour times the
/// tint, times `glow`), added to the material's emission, so one copy of a
/// thousand can shine into the bloom.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct TransformTint {
    pub transform: Mat4f,
    pub tint: Vec4f,
    pub glow: f32,
}

impl TransformTint {
    /// Floats per record.
    pub const FLOATS: usize = 21;

    /// The records as the packed floats an `InstanceSource::Packed` holds.
    pub fn floats(records: &[TransformTint]) -> &[f32] {
        // repr(C) of 21 f32s with f32 alignment: no padding.
        const _: () = assert!(std::mem::size_of::<TransformTint>() == TransformTint::FLOATS * 4 && std::mem::align_of::<TransformTint>() == 4);
        unsafe { std::slice::from_raw_parts(records.as_ptr() as *const f32, records.len() * TransformTint::FLOATS) }
    }

    /// Packed floats read back as records (a trailing partial record is
    /// left out).
    pub fn records(floats: &[f32]) -> &[TransformTint] {
        unsafe { std::slice::from_raw_parts(floats.as_ptr() as *const TransformTint, floats.len() / TransformTint::FLOATS) }
    }
}

/// The custom-material name a host installs a Splash program under.
pub fn splash_material_name(program: makepad_scene::MaterialProgramId) -> String {
    format!("program:{}", program.0)
}

/// Model-space triangles with per-vertex normal, uv and linear colour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GeometryData {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub uvs: Vec<[f32; 2]>,
    /// Linear RGBA, 0..1; empty = white.
    pub colors: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
}

impl GeometryData {
    pub fn validate(&self) -> Result<(), String> {
        let n = self.positions.len();
        if n == 0 || self.indices.is_empty() || self.indices.len() % 3 != 0 {
            return Err("geometry needs vertices and whole triangles".into());
        }
        if self.normals.len() != n || (!self.uvs.is_empty() && self.uvs.len() != n) || (!self.colors.is_empty() && self.colors.len() != n) {
            return Err("normals, uvs and colours must match the positions".into());
        }
        if self.indices.iter().any(|&i| i as usize >= n) {
            return Err("an index is past the vertex count".into());
        }
        if self.positions.iter().flatten().chain(self.normals.iter().flatten()).any(|v| !v.is_finite()) {
            return Err("positions and normals must be finite".into());
        }
        Ok(())
    }

    /// The model lanes' packed vertices (`geom.GameMeshVertexAo`) and bounds.
    pub fn pack(&self) -> (Vec<f32>, Vec3f, Vec3f) {
        let mut vertices = Vec::with_capacity(self.positions.len() * crate::model::MODEL_VERTEX_FLOATS);
        let (mut min, mut max) = (vec3f(f32::MAX, f32::MAX, f32::MAX), vec3f(f32::MIN, f32::MIN, f32::MIN));
        for (i, p) in self.positions.iter().enumerate() {
            let n = self.normals[i];
            let (ox, oy) = crate::skin::oct_encode(vec3f(n[0], n[1], n[2]));
            let uv = self.uvs.get(i).copied().unwrap_or([0.0, 0.0]);
            let c = self.colors.get(i).copied().unwrap_or([1.0; 4]);
            // The lanes read vertex colour as sRGB bytes (to_lin in the
            // shader): encode the linear colour.
            let s = |v: f32| if v <= 0.0031308 { v.max(0.0) * 12.92 } else { 1.055 * v.min(1.0).powf(1.0 / 2.4) - 0.055 };
            vertices.extend_from_slice(&[
                p[0], p[1], p[2],
                makepad_draw::pack_pair_f16(ox, oy),
                makepad_draw::pack_pair_f16(uv[0], uv[1]),
                makepad_draw::pack_unorm8x4(s(c[0]), s(c[1]), s(c[2]), c[3].clamp(0.0, 1.0)),
                crate::model::pack_ao_uv(0.0, 0.0),
            ]);
            min = vec3f(min.x.min(p[0]), min.y.min(p[1]), min.z.min(p[2]));
            max = vec3f(max.x.max(p[0]), max.y.max(p[1]), max.z.max(p[2]));
        }
        (vertices, min, max)
    }
}

/// The built-in Splash materials items draw through, by what they need.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Builtin {
    unlit: bool,
    blend: u8,
    ibl: bool,
}

impl Builtin {
    fn name(self) -> &'static str {
        match (self.unlit, self.blend == 2, self.ibl) {
            (false, false, false) => "__item",
            (false, false, true) => "__item_ibl",
            (false, true, false) => "__item_over",
            (false, true, true) => "__item_over_ibl",
            (true, false, false) => "__item_unlit",
            (true, false, true) => "__item_unlit_ibl",
            (true, true, false) => "__item_unlit_over",
            (true, true, true) => "__item_unlit_over_ibl",
        }
    }
}

/// The custom program an item draws through.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ItemProgram {
    Builtin(Builtin),
    Splash(makepad_scene::MaterialProgramId),
}

#[derive(Default)]
pub(super) struct ItemState {
    geometries: HashMap<GeometryId, Arc<GeometryData>>,
    /// (geometry, material key) -> the uploaded model's id.
    models: HashMap<(GeometryId, u64), Arc<str>>,
    /// Built-in custom materials that failed to build (not retried).
    failed: Vec<Builtin>,
    /// How many item instances this frame appended to `placed_models`.
    pub(super) appended: usize,
    /// The light each appended instance gives off (linear, added to its
    /// material's emission on the PBR lane), in `placed_models`' order.
    pub(super) glow: Vec<Vec3f>,
    /// The custom materials this frame's items draw through.
    used_custom: Vec<Arc<str>>,
    /// The names custom materials are installed under, each made once.
    program_names: HashMap<ItemProgram, Arc<str>>,
    /// Last frame's item instances, whose strings the next frame's take over.
    spare: Vec<ModelInstance>,
    /// Scratch of `push_item_instances`.
    pushed: Vec<ModelInstance>,
    pub(super) recorded_pass: Option<DrawPassId>,
    /// This frame drew an item through another lane than its own because
    /// its own lane's pipeline was not ready.
    pub(super) fallback: bool,
    /// Items this frame the model lanes do not draw (lines, points, cards,
    /// models, unresolved buffers), for a host's diagnostics.
    pub(super) skipped: usize,
    /// Images materials name (RGBA8, sRGB for colour), by reference.
    images: HashMap<TextureRef, (usize, usize, Arc<Vec<u8>>)>,
    /// Their mipped forms, by use.
    prepared: HashMap<(TextureRef, u8), Arc<PreparedTexture>>,
    /// ORM maps with a separate occlusion map packed into red, mipped, by
    /// (metallic-roughness map, occlusion map).
    packed_orm: HashMap<(Option<TextureRef>, TextureRef), Arc<PreparedTexture>>,
}

impl ItemState {
    fn program_name(&mut self, program: ItemProgram) -> Arc<str> {
        self.program_names.entry(program).or_insert_with(|| match program {
            ItemProgram::Builtin(b) => b.name().into(),
            ItemProgram::Splash(id) => splash_material_name(id).into(),
        }).clone()
    }
}

/// What of a material the uploaded model carries (the base colour is the
/// instance tint).
fn material_key(m: &MaterialFrame) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let f = |h: &mut std::collections::hash_map::DefaultHasher, v: f32| v.to_bits().hash(h);
    match &m.kind {
        MaterialKind::Pbr(p) => {
            0u8.hash(&mut h);
            for v in [p.metallic, p.roughness, p.emissive.x, p.emissive.y, p.emissive.z, p.clearcoat, p.flake, p.rim, p.normal_scale, p.occlusion_strength] {
                f(&mut h, v);
            }
            let (a, s) = (p.attenuation_color, p.subsurface_color);
            for v in [p.transmission, p.ior, p.thickness, a.x, a.y, a.z, p.attenuation_distance, p.subsurface, s.x, s.y, s.z, p.clearcoat_roughness] {
                f(&mut h, v);
            }
            for map in [p.base_map, p.normal_map, p.metal_rough_map, p.emissive_map, p.occlusion_map] {
                map.hash(&mut h);
            }
            for v in [p.porosity, p.wear] {
                v.map(f32::to_bits).hash(&mut h);
            }
        }
        MaterialKind::Unlit(u) => {
            1u8.hash(&mut h);
            u.map.hash(&mut h);
        }
        MaterialKind::Splash(s) => {
            2u8.hash(&mut h);
            s.program.0.hash(&mut h);
        }
    }
    (m.side == Side::Double).hash(&mut h);
    std::mem::discriminant(&m.blend).hash(&mut h);
    match m.blend {
        Blend::Mask { cutoff } => {
            f(&mut h, cutoff);
            f(&mut h, base_color(m).w);
        }
        // A blended material's alpha is the layer's (the lanes blend by it).
        Blend::Over | Blend::Add | Blend::Multiply | Blend::Screen => f(&mut h, base_color(m).w),
        Blend::Opaque => {}
    }
    h.finish()
}

/// One copy of an item: `spare`, an item instance of an earlier frame, rewritten.
fn item_instance(spare: Option<ModelInstance>, model: &str, custom: Option<(&str, Vec4f)>, transform: Mat4f, tint: Vec4f) -> ModelInstance {
    let mut inst = spare.unwrap_or_else(|| ModelInstance {
        model: String::new(),
        custom_material: None,
        layer_materials: Vec::new(),
        transform,
        tint,
        color_adjust: vec4(0.0, 1.0, 1.0, 0.0),
        dynamic: true,
        depth_order: 0.0,
        part_poses: Vec::new(),
        lamps: Default::default(),
    });
    inst.model.clear();
    inst.model.push_str(model);
    inst.custom_material = custom.map(|(custom, params)| {
        let mut name = inst.custom_material.take().map_or_else(String::new, |c| c.name);
        name.clear();
        name.push_str(custom);
        CustomMaterialInstance { name, params }
    });
    inst.transform = transform;
    inst.tint = tint;
    inst
}

fn base_color(m: &MaterialFrame) -> Vec4f {
    match &m.kind {
        MaterialKind::Pbr(p) => p.base_color,
        MaterialKind::Unlit(u) => u.color,
        MaterialKind::Splash(_) => vec4(1.0, 1.0, 1.0, 1.0),
    }
}

impl Renderer {
    /// Make a geometry resident under `id` (replacing an earlier one: its
    /// models are rebuilt on next use).
    pub fn register_geometry(&mut self, id: GeometryId, data: GeometryData) -> Result<(), String> {
        data.validate()?;
        self.items.geometries.insert(id, Arc::new(data));
        let stale: Vec<Arc<str>> = self.items.models.iter().filter(|((g, _), _)| *g == id).map(|(_, m)| m.clone()).collect();
        self.items.models.retain(|(g, _), _| *g != id);
        for model in stale {
            self.unload_model(&model);
        }
        Ok(())
    }

    pub fn unregister_geometry(&mut self, id: GeometryId) {
        self.items.geometries.remove(&id);
        let stale: Vec<Arc<str>> = self.items.models.iter().filter(|((g, _), _)| *g == id).map(|(_, m)| m.clone()).collect();
        self.items.models.retain(|(g, _), _| *g != id);
        for model in stale {
            self.unload_model(&model);
        }
    }

    pub fn has_geometry(&self, id: GeometryId) -> bool {
        self.items.geometries.contains_key(&id)
    }

    /// Make an image resident under `r` for the materials that name it
    /// (`base_map`, the glTF maps, an unlit `map`): `rgba` is width x
    /// height RGBA8, sRGB-encoded for colour maps, linear for data. A
    /// reference names one image: register a changed image under a new one.
    pub fn register_image(&mut self, r: TextureRef, width: usize, height: usize, rgba: Arc<Vec<u8>>) -> Result<(), String> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 || rgba.len() != width * height * 4 {
            return Err(format!("an image needs width x height x 4 bytes (1..8192 a side), got {width} x {height} and {} bytes", rgba.len()));
        }
        self.items.images.entry(r).or_insert((width, height, rgba));
        Ok(())
    }

    pub fn unregister_image(&mut self, r: TextureRef) {
        self.items.images.remove(&r);
        self.items.prepared.retain(|(k, _), _| *k != r);
        self.items.packed_orm.retain(|(orm, occlusion), _| *orm != Some(r) && *occlusion != r);
    }

    pub fn has_image(&self, r: TextureRef) -> bool {
        self.items.images.contains_key(&r)
    }

    /// A registered image, mipped for `semantic` (once per use).
    fn item_image(&mut self, r: TextureRef, semantic: PixelSemantic) -> Option<Arc<PreparedTexture>> {
        let key = (r, semantic as u8);
        if let Some(t) = self.items.prepared.get(&key) {
            return Some(t.clone());
        }
        let t = Arc::new(PreparedTexture::prepare(self.item_pixels(r)?, semantic));
        self.items.prepared.insert(key, t.clone());
        Some(t)
    }

    /// A registered image as 0xAARRGGBB words (the lanes sample them as
    /// BGRA), top row first at v = 0, as glTF's uv reads them.
    fn item_pixels(&self, r: TextureRef) -> Option<ImageBuffer> {
        let (width, height, rgba) = self.items.images.get(&r)?;
        let mut image = ImageBuffer::default();
        image.width = *width;
        image.height = *height;
        image.data = rgba.chunks_exact(4).map(|p| (p[3] as u32) << 24 | (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32).collect();
        Some(image)
    }

    /// A material's ORM map: `orm` (metallic-roughness) carrying `occlusion`
    /// in red, glTF's packing, which the lanes sample for all three. A
    /// separate occlusion map is packed in once per pair (texture_pack.rs
    /// `pack_occlusion_into_orm`; green and blue white without a
    /// metallic-roughness map); the same map for both is packed already.
    fn item_orm(&mut self, orm: Option<TextureRef>, occlusion: Option<TextureRef>) -> Option<Arc<PreparedTexture>> {
        let Some(occlusion) = occlusion.filter(|o| orm != Some(*o) && self.items.images.contains_key(o)) else {
            return orm.and_then(|r| self.item_image(r, PixelSemantic::Data));
        };
        if let Some(t) = self.items.packed_orm.get(&(orm, occlusion)) {
            return Some(t.clone());
        }
        let packed = crate::texture_pack::pack_occlusion_into_orm(orm.and_then(|r| self.item_pixels(r)).as_ref(), &self.item_pixels(occlusion)?);
        let t = Arc::new(PreparedTexture::prepare(packed, PixelSemantic::Data));
        self.items.packed_orm.insert((orm, occlusion), t.clone());
        Some(t)
    }

    pub(super) fn recorded_shader_ready(&self, cx: &Cx, id: DrawShaderId) -> bool {
        match self.items.recorded_pass {
            Some(pass) => cx.draw_shader_ready_in(id, pass),
            // A fresh renderer can borrow material draws before it records a view.
            None => cx.draw_shader_ready(id, self.hdr_output),
        }
    }

    /// Whether every custom material the last frame's items used, and the
    /// PBR lane, has its pipeline, and the world's environment is prepared:
    /// until then those items draw through the stock (matte) lane, and
    /// without the environment's lane texture (the analytic sky), so a
    /// locked-time host waits for this before it takes the frame. A lane's
    /// shader is the variant for last frame's features (variants.rs), the
    /// one it draws through. The environment prepares off the UI thread
    /// (`environment_pending`); the host's next draw adopts it. Under an
    /// environment the stock IBL program's pipeline is waited for too
    /// (`stock_ibl_ready`): until it exists shiny stock models draw on the
    /// analytic PBR lane. While a lamp casts shadows, the lamp shadows'
    /// depth pipelines are waited for too: until they exist its faces hold
    /// no casters.
    pub fn items_ready(&self, cx: &Cx) -> bool {
        if self.environment_pending() {
            return false;
        }
        // A material that is not installed (it did not build) draws through
        // the stock lane for good: nothing to wait for.
        let custom = self.used_item_shaders().all(|id| self.recorded_shader_ready(cx, id));
        // Shiny models draw matte (no emission, no maps) until the PBR
        // pipeline exists; it is made once a frame has any.
        let pbr = self.pbr_draw.as_ref().is_none_or(|d| d.skinned.draw_vars.draw_shader_id.is_some_and(|id| self.recorded_shader_ready(cx, id)));
        // Shadowed lamps render their faces without casters until the depth pipelines exist.
        custom && pbr && self.stock_ibl_ready(cx) && !self.clustered.shadows.draws_waiting(cx)
    }

    /// Whether this frame drew short of whole (the next frame draws it again): an item or
    /// model through a stock lane while its material's pipeline is made, a shiny model on the
    /// diffuse lane while the PBR pipeline is, or the lamps' shadow faces before their depth
    /// pipelines were made, or VFX while their draws or particle atlas were being made.
    pub fn drew_fallback(&self) -> bool {
        self.items.fallback || !self.clustered.shadows.settled()
    }

    fn used_item_shaders(&self) -> impl Iterator<Item = DrawShaderId> + '_ {
        self.items.used_custom.iter().filter_map(move |name| self.custom_draws.get(&**name)?.draw.draw_vars.draw_shader_id)
    }

    /// Whether the last draw needs recording again. A host composing several passes
    /// keeps their outstanding pipelines so it can retry once each pass can draw.
    pub fn record_item_fallback(&self, cx: &Cx, waiting: &mut Vec<(DrawPassId, DrawShaderId)>) -> bool {
        if self.items_ready(cx) {
            return self.drew_fallback();
        }
        if let Some(pass) = self.items.recorded_pass {
            let pbr = self.pbr_draw.as_ref().and_then(|d| d.skinned.draw_vars.draw_shader_id);
            let ibl = self.custom_draws.get(stock_ibl::STOCK_IBL_MATERIAL)
                .filter(|_| !self.stock_ibl_ready(cx)).and_then(|m| m.draw.draw_vars.draw_shader_id);
            for id in self.used_item_shaders().chain(pbr).chain(ibl) {
                if !cx.draw_shader_ready_in(id, pass) && !waiting.contains(&(pass, id)) {
                    waiting.push((pass, id));
                }
            }
        }
        true
    }

    /// What `items_ready` waits for, by name (empty: nothing), for a host's
    /// log when a wait goes on: the environment, a custom material, the PBR
    /// lane's shader or the stock IBL program's.
    pub fn items_waiting_on(&self, cx: &Cx) -> Vec<String> {
        let mut waits = Vec::new();
        if self.environment_pending() {
            waits.push(if self.environment_needs_draw() { "the environment (waits for a draw)" } else { "the environment (preparing)" }.to_string());
        }
        for name in &self.items.used_custom {
            if self.custom_draws.get(&**name).and_then(|m| m.draw.draw_vars.draw_shader_id).is_some_and(|id| !self.recorded_shader_ready(cx, id)) {
                waits.push(format!("material {name}'s pipeline"));
            }
        }
        if self.pbr_draw.as_ref().is_some_and(|d| !d.skinned.draw_vars.draw_shader_id.is_some_and(|id| self.recorded_shader_ready(cx, id))) {
            waits.push("the PBR lane's pipeline".to_string());
        }
        if !self.stock_ibl_ready(cx) {
            waits.push("the stock IBL program's pipeline".to_string());
        }
        if self.clustered.shadows.draws_waiting(cx) {
            waits.push("the lamp shadows' depth pipelines".to_string());
        }
        waits
    }

    /// Items the model lanes skipped last frame (lines, points, cards,
    /// models, unresolved kernel buffers).
    pub fn skipped_items(&self) -> usize {
        self.items.skipped
    }

    /// A kernel-written buffer's current records, when its producer
    /// published the generation the item names. makepad-render-kernels
    /// fills this in (its OutputRing, fenced on frame completion); until
    /// then kernel-written items are skipped.
    pub fn resolve_buffer(&mut self, _cx: &mut Cx, _buffer: &BufferRef) -> Option<(Vec<f32>, Vec<u32>)> {
        None
    }

    /// The uploaded model for a geometry under a material, built on first use.
    fn item_model(&mut self, cx: &mut Cx, geometry: GeometryId, material: &MaterialFrame, cast: bool) -> Option<Arc<str>> {
        let key = (geometry, material_key(material) ^ cast as u64);
        if let Some(model) = self.items.models.get(&key) {
            return Some(model.clone());
        }
        let data = self.items.geometries.get(&geometry)?.clone();
        let (vertices, min, max) = data.pack();
        let mut pbr = crate::model::PbrMaterial { metallic: 0.0, roughness: 1.0, ..Default::default() };
        let mut surface = MaterialSurface { double_sided: material.side == Side::Double, ..Default::default() };
        if let MaterialKind::Pbr(p) = &material.kind {
            pbr.metallic = p.metallic;
            pbr.roughness = p.roughness;
            surface.emissive = [p.emissive.x, p.emissive.y, p.emissive.z];
            surface.clearcoat = p.clearcoat;
            pbr.transmission = p.transmission;
            pbr.ior = p.ior;
            pbr.thickness = p.thickness;
            pbr.attenuation_color = p.attenuation_color;
            pbr.attenuation_distance = p.attenuation_distance;
            pbr.subsurface = p.subsurface;
            pbr.subsurface_color = p.subsurface_color;
            pbr.clearcoat_roughness = p.clearcoat_roughness;
            pbr.weathering = crate::shaders::weathering::weather_material(p.porosity, p.wear);
            surface.flake = p.flake;
            surface.rim = p.rim;
            surface.normal_scale = if p.normal_map.is_some() { p.normal_scale } else { 0.0 };
            // The occlusion rides the ORM map's red channel (`item_orm`):
            // without a resident occlusion map, red holds nothing to read.
            surface.occlusion_strength = if p.occlusion_map.is_some_and(|r| self.items.images.contains_key(&r)) { p.occlusion_strength } else { 0.0 };
        }
        match material.blend {
            Blend::Mask { cutoff } => {
                surface.alpha_mode = 1;
                surface.alpha_cutoff = cutoff;
                surface.base_alpha = base_color(material).w.clamp(0.0, 1.0);
            }
            // The lanes take a layer's opacity from its material, not the
            // instance tint.
            Blend::Over | Blend::Add | Blend::Multiply | Blend::Screen => {
                surface.alpha_mode = 2;
                surface.base_alpha = base_color(material).w.clamp(0.0, 1.0);
            }
            Blend::Opaque => {}
        }
        pbr.surface = Some(Arc::new(surface));
        let model = crate::model::StaticModel {
            material_name: Default::default(),
            vertices,
            indices: data.indices.clone(),
            texture_uri: None,
            texture_png: None,
            min,
            max,
            parts: vec![(min, max)],
            ground_ao: None,
            draw_layers: Vec::new(),
            detail_png: None,
            detail_scale: [0.0, 0.0],
            prelit: false,
            anim_parts: Vec::new(),
            driven_parts: Vec::new(),
            sky: None, liquids: Vec::new(), liquid_ranges: Vec::new(),
            pbr,
        };
        let id: Arc<str> = format!("item/{}/{:016x}", geometry.0, key.1).into();
        // The prepared path keeps the layer's surface (opacity, emission,
        // clear coat, sides), which the parsed-model path drops.
        let mut prepared = match PreparedStaticPreview::prepare(model) {
            Ok(p) => p,
            Err(e) => {
                log!("render: item geometry {} did not prepare: {e}", geometry.0);
                return None;
            }
        };
        // The material's maps, from the registered images (a map not
        // registered draws as its neutral image).
        let (base, normal, orm, emissive, occlusion) = match &material.kind {
            MaterialKind::Pbr(p) => (p.base_map, p.normal_map, p.metal_rough_map, p.emissive_map, p.occlusion_map),
            MaterialKind::Unlit(u) => (u.map, None, None, None, None),
            // A Splash program's first texture is its base map (`tex`).
            MaterialKind::Splash(sm) => (sm.textures.first().copied(), None, None, None, None),
        };
        let masked = matches!(material.blend, Blend::Mask { .. });
        if let Some(t) = base.and_then(|r| self.item_image(r, if masked { PixelSemantic::MaskedColor } else { PixelSemantic::Color })) {
            prepared.main.cutout = t.cutout();
            prepared.main.texture = t;
        }
        if let Some(t) = self.item_orm(orm, occlusion) {
            prepared.main.orm = t;
            prepared.main.orm_on = true;
        }
        let normal = normal.and_then(|r| self.item_image(r, PixelSemantic::Normal));
        let emissive = emissive.and_then(|r| self.item_image(r, PixelSemantic::Color));
        if let Some(s) = prepared.main.surface.as_mut() {
            if let Some(t) = normal {
                s.normal = (*t).clone();
            }
            if let Some(t) = emissive {
                s.emissive = (*t).clone();
            }
        }
        self.install_static_preview(cx, &id, prepared, false)?;
        self.set_model_casts_shadow(&id, cast);
        self.items.models.insert(key, id.clone());
        Some(id)
    }

    /// Forget the built-in materials that did not build (a live edit's
    /// reload walk: what did not build may build now).
    pub(super) fn item_materials_forget_failures(&mut self) {
        self.items.failed.clear();
    }

    /// The custom material an item draws through, installed on first use.
    fn item_custom(&mut self, cx: &mut Cx, material: &MaterialFrame, ibl: bool) -> Option<Arc<str>> {
        if let MaterialKind::Splash(s) = &material.kind {
            return Some(self.items.program_name(ItemProgram::Splash(s.program)));
        }
        let unlit = matches!(material.kind, MaterialKind::Unlit(_)) || material.lighting == LightingModel::Unlit;
        let blend = match material.blend {
            Blend::Over | Blend::Add | Blend::Multiply | Blend::Screen => 2,
            _ => 0,
        };
        let b = Builtin { unlit, blend, ibl: ibl && !unlit };
        if !b.unlit && b.blend == 0 && !b.ibl {
            return None;
        }
        let name = self.items.program_name(ItemProgram::Builtin(b));
        if self.custom_material_shader(&name).is_some() {
            return Some(name);
        }
        if self.items.failed.contains(&b) {
            return None;
        }
        let desc = MaterialDesc {
            kind: if b.unlit { BaseKind::Unlit } else { BaseKind::Pbr },
            blend: if b.blend == 2 { Blend::Over } else { Blend::Opaque },
            lighting: if b.unlit { LightingModel::Unlit } else { LightingModel::Lit },
            // The environment's reflection and fill, at the lane's scale
            // (`ibl_ctl`, written when the lane binds the program:
            // renderer/stock_ibl.rs); an item always fills from the map.
            ibl: b.ibl,
        };
        let built = cx.try_with_vm(|vm| DrawSceneCustom::build(vm, &desc, &HookSet::new(), HookMask::ALL, Vec4f::default()));
        match built {
            Some(Ok(m)) => {
                self.install_custom_material(name.to_string(), m);
                Some(name)
            }
            Some(Err(e)) => {
                log!("render: built-in item material {name} did not build: {e}");
                self.items.failed.push(b);
                None
            }
            None => None,
        }
    }

    /// Append this frame's item instances to the placed models (removed
    /// again by [`Self::pop_item_instances`]).
    pub(super) fn push_item_instances(&mut self, cx: &mut Cx, world: &World, pass: DrawPassId) {
        self.items.appended = 0;
        self.items.glow.clear();
        self.items.skipped = 0;
        self.items.used_custom.clear();
        self.items.recorded_pass = Some(pass);
        self.items.fallback = false;
        if world.items.is_empty() {
            return;
        }
        let ibl = self.ibl_texture().is_some();
        let mut out = std::mem::take(&mut self.items.pushed);
        for item in &world.items {
            if item.validate().is_err() {
                self.items.skipped += 1;
                continue;
            }
            let one;
            let (geometry, material, records) = match &item.kind {
                ItemKind::Mesh { geometry, material, transform } => {
                    one = [TransformTint { transform: *transform, tint: vec4(1.0, 1.0, 1.0, 1.0), glow: 0.0 }];
                    (*geometry, *material, &one[..])
                }
                ItemKind::Instances { geometry, material, source: InstanceSource::Packed { data, layout }, count } if *layout == LAYOUT_TRANSFORM_TINT => {
                    let records = TransformTint::records(data);
                    (*geometry, *material, &records[..records.len().min(*count as usize)])
                }
                _ => {
                    self.items.skipped += 1;
                    continue;
                }
            };
            let GeometryRef::Resident(geometry) = geometry else {
                self.items.skipped += 1;
                continue;
            };
            let Some(material) = world.material(material) else {
                self.items.skipped += 1;
                continue;
            };
            let cast = item.flags.contains(ItemFlags::CAST_SHADOW) && material.blend.is_opaque();
            let Some(model) = self.item_model(cx, geometry, material, cast) else {
                self.items.skipped += 1;
                continue;
            };
            let custom = self.item_custom(cx, material, ibl);
            if let Some(name) = &custom {
                if !self.items.used_custom.contains(name) {
                    self.items.used_custom.push(name.clone());
                }
            }
            let params = match &material.kind {
                MaterialKind::Unlit(u) => vec4(0.0, 0.0, 0.0, u.intensity.max(1.0e-6).log2()),
                MaterialKind::Splash(s) => s.uniforms[0],
                _ => Vec4f::default(),
            };
            let color = base_color(material);
            let unlit = matches!(material.kind, MaterialKind::Unlit(_));
            for &TransformTint { transform, tint, glow } in records {
                let lit = vec3f(color.x * tint.x, color.y * tint.y, color.z * tint.z);
                // An unlit copy is its colour: its glow brightens the colour
                // itself; a lit one's is emission on top of its shading.
                let (shade, emit) = if unlit { (lit * (1.0 + glow), vec3f(0.0, 0.0, 0.0)) } else { (lit, lit * glow) };
                self.items.glow.push(emit);
                let tint = vec4(shade.x, shade.y, shade.z, color.w * tint.w);
                out.push(item_instance(self.items.spare.pop(), &model, custom.as_deref().map(|name| (name, params)), transform, tint));
            }
        }
        self.items.appended = out.len();
        self.placed_models.append_items(&mut out);
        self.items.pushed = out;
    }

    pub(super) fn pop_item_instances(&mut self) {
        let keep = self.placed_models.len().saturating_sub(self.items.appended);
        self.placed_models.take_items(keep, &mut self.items.spare);
        self.items.appended = 0;
        self.items.glow.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tri() -> GeometryData {
        GeometryData {
            positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            uvs: vec![],
            colors: vec![],
            indices: vec![0, 1, 2],
        }
    }

    #[test]
    fn geometry_packs_to_the_model_layout_and_is_validated() {
        let (v, min, max) = tri().pack();
        assert_eq!(v.len(), 3 * crate::model::MODEL_VERTEX_FLOATS);
        assert_eq!((min, max), (vec3f(0.0, 0.0, 0.0), vec3f(1.0, 2.0, 0.0)));
        let mut bad = tri();
        bad.indices = vec![0, 1, 3];
        assert!(bad.validate().is_err());
        bad = tri();
        bad.normals.pop();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn the_base_colour_does_not_key_the_model_but_the_rest_does() {
        let pbr = |c: f32, r: f32| MaterialFrame { kind: MaterialKind::Pbr(makepad_scene::PbrParams { base_color: vec4(c, c, c, 1.0), roughness: r, ..Default::default() }), ..Default::default() };
        assert_eq!(material_key(&pbr(0.2, 0.5)), material_key(&pbr(0.9, 0.5)));
        assert_ne!(material_key(&pbr(0.2, 0.5)), material_key(&pbr(0.2, 0.6)));
        let mut double = pbr(0.2, 0.5);
        double.side = Side::Double;
        assert_ne!(material_key(&pbr(0.2, 0.5)), material_key(&double));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_program_name_is_made_once() {
        use crate::shaders::shader_registration_tests::allocations;
        let mut items = ItemState::default();
        let builtins = (0..8).map(|i| Builtin { unlit: i & 4 != 0, blend: (i & 2) as u8, ibl: i & 1 != 0 });
        let programs = builtins.clone().map(ItemProgram::Builtin).chain([ItemProgram::Splash(makepad_scene::MaterialProgramId(7))]);
        for b in builtins {
            let parts = [("_unlit", b.unlit), ("_over", b.blend == 2), ("_ibl", b.ibl)];
            let name = parts.iter().filter(|(_, on)| *on).fold("__item".to_string(), |name, (part, _)| name + part);
            let before = allocations::count();
            let made = b.name();
            assert_eq!(allocations::count(), before, "{name}: the name itself is static");
            assert_eq!(made, name);
            assert_eq!(*items.program_name(ItemProgram::Builtin(b)), *name);
        }
        assert_eq!(&*items.program_name(ItemProgram::Splash(makepad_scene::MaterialProgramId(7))), "program:7");
        let before = allocations::count();
        for program in programs {
            items.program_name(program);
        }
        assert_eq!(allocations::count(), before);
    }

    /// A frame's items take over the strings of the frame before: a world drawn again allocates
    /// nothing, whatever its copies, and draws the same instances.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_world_drawn_again_allocates_nothing() {
        use crate::shaders::shader_registration_tests::allocations;
        use makepad_scene::{GeometryRef, Item, MaterialId, MaterialProgramId, SplashMaterial};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_draw::script_mod(vm);
            crate::script_mod(vm);
        });
        let pass = DrawPass::new(&mut cx);
        let mut renderer = Renderer::default();
        let mut world = World::new();
        let splash = SplashMaterial { base: BaseKind::Pbr, program: MaterialProgramId(7), uniforms: [vec4(1.0, 2.0, 3.0, 4.0); 4], textures: Vec::new() };
        for (id, kind) in [(1, MaterialKind::Pbr(Default::default())), (2, MaterialKind::Splash(splash))] {
            let material = MaterialFrame { id: MaterialId(id), kind, ..Default::default() };
            // the uploaded model, without a GPU to upload it to
            renderer.items.models.insert((GeometryId(1), material_key(&material) ^ 1), format!("item/a_name_past_the_inline_size/{id}").into());
            world.set_material(material);
            let copies: Vec<_> = (0..200).map(|i| TransformTint { transform: Mat4f::identity(), tint: vec4(1.0, 0.5, 0.25, 1.0), glow: i as f32 }).collect();
            let geometry = GeometryRef::Resident(GeometryId(1));
            for i in 0..100 {
                let kind = if i == 0 {
                    let source = InstanceSource::Packed { data: TransformTint::floats(&copies).to_vec().into(), layout: LAYOUT_TRANSFORM_TINT };
                    ItemKind::Instances { geometry, material: MaterialId(id), source, count: copies.len() as u32 }
                } else {
                    ItemKind::Mesh { geometry, material: MaterialId(id), transform: Mat4f::identity() }
                };
                world.items.push(Item::new(kind));
            }
        }
        let mut frame = |renderer: &mut Renderer| {
            let before = allocations::count();
            renderer.push_item_instances(&mut cx, &world, pass.draw_pass_id());
            let pushed = renderer.items.appended;
            let first = renderer.placed_models.get(0).map(|m| (m.model.len(), m.custom_material.is_some(), m.tint));
            let last = renderer.placed_models.last().map(|m| (m.model.len(), m.custom_material.as_ref().map(|c| (c.name == "program:7", c.params)), m.tint));
            renderer.pop_item_instances();
            (allocations::count() - before, (pushed, renderer.items.skipped, first, last))
        };
        let (cold, drawn) = frame(&mut renderer);
        assert!(cold > 0, "premise: the first frame makes the strings");
        assert_eq!((drawn.0, drawn.1), (598, 0));
        assert_eq!(drawn.3.unwrap().1, Some((true, vec4(1.0, 2.0, 3.0, 4.0))));
        assert_eq!(frame(&mut renderer), (0, drawn), "the same world again");
    }
}
