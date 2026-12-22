//! A host may request a stand-in after installing the full mesh. Share the
//! installed image chains and read only that mesh's immutable CPU streams.

use super::*;
use crate::fast_gi::voxels::MeshImage;
use crate::impostor::{bake_layers, Layer};
use crate::material_surface::{MaterialSurface, PixelSemantic, PreparedSurface, PreparedTexture, UploadedSurface};
use makepad_draw::makepad_platform::HostBuf;
use std::sync::Arc;

struct Resident {
    name: String,
    slot: usize,
    geometry: GeometryId,
}

impl Resident {
    fn resolve(&mut self, renderer: &Renderer) -> Option<usize> {
        let matches = |(name, model): &(String, LoadedModel)| {
            self.name == *name && self.geometry == model.geometry.geometry_id() && model.stand_in.is_none()
        };
        if !renderer.static_models.get(self.slot).is_some_and(matches) {
            // Removing another model can shift the slot while this one bakes.
            self.slot = renderer.static_models.iter().position(matches)?;
        }
        Some(self.slot)
    }
}

enum BaseImage {
    Pixels(usize, usize, HostBuf<u32>),
    /// The same compact block image used for GI, including the retained
    /// tail of a chain whose CPU copy was released after GPU upload.
    Fallback(MeshImage),
}

struct SourceLayer {
    vertices: Vec<f32>,
    indices: Vec<u32>,
    surface: Option<Arc<MaterialSurface>>,
    image: BaseImage,
}

impl SourceLayer {
    fn image(&self) -> Option<ImageBuffer> {
        let (w, h, pixels) = match &self.image {
            BaseImage::Pixels(w, h, data) => (*w, *h, data.get(..w.checked_mul(*h)?)?),
            BaseImage::Fallback(image) => image.texels()?,
        };
        let mut image = ImageBuffer::default();
        image.width = w;
        image.height = h;
        image.data = pixels.to_vec();
        Some(image)
    }
}

/// Initially just an installation's identity. Only models that ask for
/// a stand-in need to copy any geometry.
pub struct ImpostorSource {
    resident: Resident,
    layers: Vec<SourceLayer>,
    index: usize,
}

/// The three ready-to-upload atlases and the model-space bounding sphere.
pub struct PreparedImpostor {
    resident: Resident,
    albedo: PreparedTexture,
    surface: PreparedSurface,
    center: [f32; 3],
    radius: f32,
}

/// Uploaded alongside the existing mesh, awaiting a batch of model edits.
pub struct UploadedImpostor {
    resident: Resident,
    albedo: Texture,
    surface: UploadedSurface,
    keys: [u64; 4],
    center: [f32; 3],
    radius: f32,
}

impl UploadedImpostor {
    fn stage(&self, cx: &mut Cx, staged: bool) {
        for texture in [&self.albedo, &self.surface.normal, &self.surface.occlusion] {
            texture.set_staged_upload(cx, staged);
        }
    }
}

impl ImpostorSource {
    pub(in crate::renderer) fn new(name: &str, slot: usize, geometry: GeometryId) -> Self {
        Self { resident: Resident { name: name.into(), slot, geometry }, layers: Vec::new(), index: 0 }
    }

    pub fn name(&self) -> &str { &self.resident.name }

    /// Copy at most 64 KiB of geometry. True when all layers are ready for
    /// the worker. No GPU readback, image decoding or mip generation here.
    pub fn copy_chunk(&mut self, cx: &mut Cx, renderer: &Renderer) -> Result<bool, &'static str> {
        let slot = self.resident.resolve(renderer).ok_or("model replaced")?;
        let model = &renderer.static_models[slot].1;
        let (geometry, texture, material) = if self.index == 0 {
            (&model.geometry, &model.texture, &model.material)
        } else {
            let Some((g, t, _, _, m)) = model.extra_draws.get(self.index - 1) else { return Ok(true) };
            (g, t, m)
        };
        if self.layers.len() == self.index {
            let image = match texture.get_format(cx) {
                TextureFormat::VecMipBGRAu8_32 { width, height, data: Some(data), .. } =>
                    BaseImage::Pixels(*width, *height, data.clone()),
                _ => BaseImage::Fallback(MeshImage::from_texture(cx, texture).ok_or("base texture unavailable")?),
            };
            self.layers.push(SourceLayer { vertices: Vec::new(), indices: Vec::new(), image,
                surface: material.surface.as_ref().map(|s| s.definition.clone()) });
        }
        let dst = &mut self.layers[self.index];
        let (indices, vertices) = geometry.cpu_buffers(cx);
        let vertices = vertices.as_f32().ok_or("vertex data unavailable")?;
        let indices = indices.as_u32().ok_or("index data unavailable")?;
        let mut words = 16 * 1024;
        fn copy<T: Copy>(to: &mut Vec<T>, from: &[T], words: &mut usize) -> Result<bool, &'static str> {
            if to.is_empty() { to.try_reserve_exact(from.len()).map_err(|_| "insufficient space to copy the mesh")?; }
            let remaining = from.get(to.len()..).ok_or("geometry changed")?;
            let n = (*words).min(remaining.len());
            to.extend_from_slice(&remaining[..n]);
            *words -= n;
            Ok(to.len() == from.len())
        }
        if copy(&mut dst.vertices, vertices, &mut words)? && copy(&mut dst.indices, indices, &mut words)? {
            self.index += 1;
        }
        Ok(self.index > model.extra_draws.len())
    }

    /// Run on a worker once `copy_chunk` has finished.
    pub fn prepare(self, distance: f32, cell: usize) -> Option<PreparedImpostor> {
        if !distance.is_finite() || distance <= 0.0 { return None; }
        let mut layers = Vec::new();
        for layer in &self.layers {
            layers.push(Layer::new(&layer.vertices, &layer.indices, None, Some(layer.image()?), layer.surface.as_deref())?);
        }
        let baked = bake_layers(layers, cell)?;
        let texture = |pixels: &[u8], side, semantic| {
            Some(PreparedTexture::prepare(ImageBuffer::new(pixels, side, side).ok()?, semantic))
        };
        let surface = PreparedSurface {
            definition: MaterialSurface { impostor: distance, alpha_mode: 1, double_sided: true, crown: baked.crown, ..Default::default() },
            normal: texture(&baked.normal, baked.size / 2, PixelSemantic::Normal)?,
            occlusion: texture(&baked.depth, baked.size / 2, PixelSemantic::Data16)?,
            emissive: texture(&[0, 0, 0, 255], 1, PixelSemantic::Color)?,
            splat: None,
        };
        Some(PreparedImpostor { resident: self.resident, center: baked.center, radius: baked.radius,
            albedo: texture(&baked.albedo, baked.size, PixelSemantic::MaskedColor)?, surface })
    }
}

impl LoadedModel {
    fn add_stand_in(&mut self, stand_in: StandIn, card: std::rc::Rc<Geometry>, albedo: Texture, material: LayerMaterial) {
        self.stand_in = Some(stand_in);
        self.extra_draws.push((card, albedo, self.detail.clone(), [0.0; 2], material));
        // As with an embedded stand-in, the shader uses the PBR/foliage layout.
        self.wants_pbr = true;
    }
}

impl Renderer {
    /// Observe only the new static installs in this batch. The caller
    /// chooses which, if any, have a requested follow-up.
    pub fn collect_impostor_candidates(&mut self, install: impl FnOnce(&mut Self)) -> Vec<ImpostorSource> {
        let previous = self.impostor_installs.replace(Vec::new());
        install(self);
        std::mem::replace(&mut self.impostor_installs, previous).unwrap_or_default()
    }

    /// A model may still be drawing its mesh while the stand-in pipeline warms.
    pub fn impostors_ready(&self) -> bool {
        !self.pbr_materials_enabled || self.impostor_shader.is_some() || !self.a_resident_layer(|s| s.definition.impostor > 0.0)
    }

    /// Upload the mip chains as each bake finishes, even when the host
    /// groups the model edits to rebuild its static casters only once.
    pub fn stage_impostor(&mut self, cx: &mut Cx, mut prepared: PreparedImpostor) -> Option<UploadedImpostor> {
        prepared.resident.resolve(self)?;
        let uploaded = UploadedImpostor {
            resident: prepared.resident, center: prepared.center, radius: prepared.radius,
            keys: [prepared.albedo.hash, prepared.surface.normal.hash, prepared.surface.occlusion.hash, prepared.surface.emissive.hash],
            albedo: prepared.albedo.upload_cached(cx, &mut self.texture_cache),
            surface: prepared.surface.upload_cached(cx, &mut self.texture_cache),
        };
        uploaded.stage(cx, true);
        Some(uploaded)
    }

    /// Attach only to the same installations. Keep the hero geometry,
    /// physical bounds, picking, colliders and lightmap sources unchanged.
    pub fn install_impostors(&mut self, cx: &mut Cx, uploads: impl IntoIterator<Item = UploadedImpostor>) -> usize {
        let mut installed = Vec::new();
        for mut upload in uploads {
            // A chain still pending will upload in full on its first draw.
            upload.stage(cx, false);
            let Some(slot) = upload.resident.resolve(self) else { continue };
            self.attach_impostor(cx, slot, upload);
            installed.push(slot);
        }
        // The host may have filtered out stale results after staging.
        self.prune_texture_cache();
        if !installed.is_empty() {
            self.model_asset_revision = self.model_asset_revision.wrapping_add(1);
            self.model_lod_chains_dirty = true;
            // A card adds a layer with the same placement and instance
            // layout. Visibility selects it from the live model each frame.
            let names: std::collections::HashSet<_> = installed.iter().map(|&i| self.static_models[i].0.as_str()).collect();
            let placed = self.placed_models.live().any(|(_, m)| !m.dynamic && names.contains(m.model.as_str()));
            if placed { self.rebuild_csm_static_casters(); }
        }
        installed.len()
    }

    fn attach_impostor(&mut self, cx: &mut Cx, slot: usize, mut upload: UploadedImpostor) {
        // Another model may have pruned the cache between staging and
        // attachment. Rejoin it under the original worker-computed keys.
        let surface = &mut upload.surface;
        let textures = [&mut upload.albedo, &mut surface.normal, &mut surface.occlusion, &mut surface.emissive];
        for (key, texture) in upload.keys.into_iter().zip(textures) {
            *texture = self.texture_cache.entry(key).or_insert_with(|| texture.clone()).clone();
        }
        let root = &mut self.static_models[slot].1;
        let [x, y, z] = upload.center;
        let r = upload.radius;
        let mut vertices = Vec::new();
        for (u, v) in [(-r, r), (-r, -r), (r, -r), (r, r)] {
            vertices.extend([x + u, y + v, z, 0.0, pack_pair_f16(u, v), f32::from_bits(u32::MAX), 0.0]);
        }
        let geometry = Geometry::new(cx);
        geometry.update(cx, vec![0, 1, 2, 2, 3, 0], vertices);
        let geometry = std::rc::Rc::new(geometry);
        let stand_in = StandIn { centre: vec3f(x, y, z), distance: upload.surface.definition.impostor };
        let material = LayerMaterial {
            name: Arc::from("impostor"), surface: Some(upload.surface), cluster_bounds: None, traced_required: None,
            metallic: 0.0, roughness: 0.9, orm: root.material.orm.clone(), orm_on: false, mag_nearest: false,
            cutout: true, optics: MaterialOptics::default(),
        };
        // The switch lies within whichever distance level draws there, so
        // every level without a stand-in of its own shares the card.
        let levels = root.lods.iter_mut().map(|(_, level)| level).filter(|level| level.stand_in.is_none());
        for model in levels {
            model.add_stand_in(stand_in, geometry.clone(), upload.albedo.clone(), material.clone());
        }
        root.add_stand_in(stand_in, geometry, upload.albedo, material);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_lightmap::CasterBand;

    fn card() -> PreparedStaticPreview {
        let mut vertices = Vec::new();
        for (x, y) in [(-1., 0.), (1., 0.), (0., 2.)] {
            vertices.extend([x, y, 0., 0., 0., f32::from_bits(u32::MAX), 0.]);
        }
        let (min, max) = (vec3f(-1., 0., 0.), vec3f(1., 2., 0.));
        let material = MaterialSurface { alpha_mode: 1, crown: true, ..Default::default() };
        let mut prepared = PreparedStaticPreview::prepare(StaticModel {
            vertices, indices: vec![0, 1, 2], min, max, parts: vec![(min, max)],
            texture_uri: None, texture_png: None, detail_png: None, detail_scale: [1.0; 2], ground_ao: None,
            pbr: crate::model::PbrMaterial { surface: Some(Arc::new(material)), ..Default::default() },
            draw_layers: Vec::new(), material_name: Default::default(), prelit: false,
            anim_parts: Vec::new(), driven_parts: Vec::new(), sky: None, liquids: Vec::new(), liquid_ranges: Vec::new(),
        }).unwrap();
        // A shared vertex stream can include other layers' vertices.
        prepared.main.vertices.resize(2400 * crate::model::MODEL_VERTEX_FLOATS, 0.);
        prepared
    }

    #[test]
    fn a_model_with_distance_levels_shares_its_stand_in_with_each() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        let mut sources = renderer.collect_impostor_candidates(|r| {
            let tree = card().with_lods(vec![(24., card()), (60., card())]).unwrap();
            let uploaded = r.upload_static_preview(&mut cx, tree);
            r.install_uploaded_static("tree", uploaded);
        });
        let mut source = sources.pop().expect("a levelled model may have a stand-in");
        while !source.copy_chunk(&mut cx, &renderer).unwrap() {}
        let prepared = source.prepare(40., 16).unwrap();
        let upload = renderer.stage_impostor(&mut cx, prepared).unwrap();
        assert_eq!(renderer.install_impostors(&mut cx, [upload]), 1);
        let root = &renderer.static_models[0].1;
        let card = |model: &LoadedModel| {
            assert_eq!(model.stand_in.unwrap().distance, 40.);
            let cards: Vec<_> = model.extra_draws.iter().filter(|l| l.4.is_impostor()).map(|l| l.0.geometry_id()).collect();
            assert_eq!(cards.len(), 1);
            cards[0]
        };
        assert_eq!(root.lods.len(), 2);
        assert!(root.lods.iter().all(|(_, level)| card(level) == card(root)), "one card for all levels");
    }

    #[test]
    fn adding_a_stand_in_preserves_the_body_and_changes_the_shadow_layers() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        let sources = renderer.collect_impostor_candidates(|r| {
            for name in ["leaf", "other", "replaced"] {
                let uploaded = r.upload_static_preview(&mut cx, card());
                r.install_uploaded_static(name, uploaded);
            }
        });
        renderer.set_model_casts_shadow("leaf", true);
        renderer.set_models(vec![ModelInstance {
            model: "leaf".into(), dynamic: false, transform: Mat4f::identity(), depth_order: 0.,
            tint: vec4(1., 1., 1., 1.), color_adjust: vec4(0., 1., 1., 0.),
            custom_material: None, layer_materials: Vec::new(), part_poses: Vec::new(), lamps: Default::default(),
        }]);
        let old = renderer.static_models[0].1.clone();
        let mut uploads = Vec::new();
        for mut source in sources {
            assert!(!source.copy_chunk(&mut cx, &renderer).unwrap());
            assert!(source.copy_chunk(&mut cx, &renderer).unwrap());
            let prepared = source.prepare(40., 16).unwrap();
            assert!(prepared.surface.definition.crown);
            assert!(prepared.albedo.data.iter().any(|p| p >> 24 == crate::impostor::LEAF_ALPHA as u32));
            uploads.push(renderer.stage_impostor(&mut cx, prepared).unwrap());
        }
        assert!(renderer.static_models[0].1.stand_in.is_none());
        assert_eq!(uploads[0].albedo.texture_id(), uploads[1].albedo.texture_id());
        let keys = uploads[0].keys;
        let replacement = renderer.upload_static_preview(&mut cx, card());
        renderer.install_uploaded_static("replaced", replacement);
        let revision = renderer.model_asset_revision();
        assert_eq!(renderer.install_impostors(&mut cx, uploads), 2);
        assert!(keys.into_iter().all(|key| renderer.holds_texture(key)));
        assert_eq!(renderer.model_asset_revision(), revision + 1);
        assert!(renderer.static_models[2].1.stand_in.is_none());
        let model = &renderer.static_models[0].1;
        assert!(!old.same_shadow_layers(model));
        assert_eq!(model.geometry.geometry_id(), old.geometry.geometry_id());
        assert!(Arc::ptr_eq(&model.mesh_positions, &old.mesh_positions) && Arc::ptr_eq(&model.mesh_indices, &old.mesh_indices));
        assert_eq!(model.stand_in.unwrap().centre, vec3f(0., 1., 0.));
        assert_eq!(renderer.csm_static_casters.iter().map(|m| m.band).collect::<Vec<_>>(),
            vec![CasterBand::Mesh(40.), CasterBand::StandIn(40.)]);
        assert!(renderer.csm_static_casters[1].cutout.is_some());

        let world = World::default();
        let body = old.geometry.geometry_id();
        let mut local = Vec::new();
        renderer.collect_local_static_casters(&mut cx, &world, &mut local);
        assert_eq!(local.iter().map(|m| m.geometry).collect::<Vec<_>>(), [body]);
        let gi = renderer.gi_snapshot(&mut cx, &world, (Vec3f::all(-8.0), Vec3f::all(8.0)));
        assert_eq!(gi.triangles, 1, "the billboard must not voxelize");
        renderer.set_world_attachments(vec![renderer.placed_models.get(0).unwrap().clone()]);
        let mut movers = Vec::new();
        renderer.collect_lm_movers(&world, Vec3f::default(), 1.0, None, &mut Default::default(), &mut movers);
        assert_eq!(movers.iter().map(|m| m.geometry).collect::<Vec<_>>(), [body]);
    }
}
