//! GPU light-map/CSM/local-shadow casters and the per-frame bake passes; texture bindings.

use super::*;
use crate::gpu_lightmap::ShadowMask;
use super::prepared::UploadedSkinMaterial;

enum PrimitiveCasters { All, Fixed, Live }

impl PrimitiveCasters {
    fn includes(&self, fixed: bool) -> bool {
        match self {
            Self::All => true,
            Self::Fixed => fixed,
            Self::Live => !fixed,
        }
    }
}

/// How a layer casts: `None` casts nothing (blended surfaces, glass, a mask
/// that can never pass), `Some(None)` casts solid, `Some(Some(_))` casts its
/// cut-out.
pub(super) fn caster_coverage(texture: &Texture, layer: &LayerMaterial) -> Option<Option<ShadowMask>> {
    let Some(surface) = layer.surface.as_ref() else {
        return (!layer.optics.transmits()).then_some(None);
    };
    definition_coverage(texture, &surface.definition, layer.optics.transmits())
}

pub(super) fn definition_coverage(texture: &Texture, definition: &crate::material_surface::MaterialSurface, transmits: bool) -> Option<Option<ShadowMask>> {
    match definition.alpha_mode {
        1 => {
            // A distance field is no coverage map: the sun's caster reads it
            // itself (`GpuBakeMesh::msdf`), the other casters draw it solid.
            let factor = if definition.msdf.is_some() { 1.0 } else { definition.base_alpha };
            let cutoff = if definition.msdf.is_some() { 0.5 } else { definition.alpha_cutoff };
            if cutoff <= 0.0 {
                Some(None)
            } else if factor < cutoff {
                None
            } else {
                Some(Some(ShadowMask { texture: texture.clone(), cutoff, factor, tex_alpha: 1.0, vertex_alpha: 1.0 }))
            }
        }
        2 => None,
        _ => (!transmits).then_some(None),
    }
}

#[test]
fn local_shadow_registry_tracks_geometry_across_retirement_and_atlas_changes() {
    use crate::model::tests::{rooms_and_door_glb, Door};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let mut renderer = Renderer::default();
    renderer.set_clustered_lighting(true);
    renderer.set_gpu_lightmap_mode(crate::GpuLightmapMode::Realtime);
    let mut world = World::default();
    world.entities.push(Entity { id: 1, kind: BodyKind::Static, half: Vec3f::all(1.0), ..Default::default() });
    renderer.sync_world_primitives(&mut cx, &world);
    let model = StaticModel::parse_glb(&rooms_and_door_glb(Door::Plain)).unwrap();
    let ao = Cx::encode_rgba_as_png(1, 1, &[255; 4]).unwrap();
    let prepared = PreparedStaticPreview::prepare_with_sidecars(model, Some(&ao), None).unwrap();
    renderer.install_static_preview(&mut cx, "room", prepared.clone(), false).unwrap();
    let mut fixed = ModelInstance::on_body_authored("room".into(), 1.0, Vec3f::default(), &Mat4f::identity());
    fixed.dynamic = false;
    let mut moving = fixed.clone();
    moving.dynamic = true;
    renderer.set_models(vec![fixed.clone(), moving.clone()]);
    assert!(renderer.sync_local_static_casters(&mut cx, &world));
    let count = renderer.frame_local_statics.meshes.len();
    assert!(count >= 2, "placed layers and a world primitive");
    let first = renderer.frame_local_statics.meshes[0].geometry;
    moving.transform.v[12] += 7.0;
    renderer.set_models(vec![fixed, moving]);
    world.paint_rev += 1;
    assert!(!renderer.sync_local_static_casters(&mut cx, &world), "paint and motion keep the index");
    world.mark_render_dirty();
    renderer.sync_world_primitives(&mut cx, &world);
    assert!(!renderer.sync_local_static_casters(&mut cx, &world), "the same primitive and model keep the index");
    renderer.install_static_preview(&mut cx, "spare", prepared.clone(), false).unwrap();
    assert!(!renderer.sync_local_static_casters(&mut cx, &world), "an unrelated installation leaves the casters alone");
    let revision = renderer.bake_models_revision();
    renderer.install_static_preview(&mut cx, "room", prepared, false).unwrap();
    assert_eq!(renderer.bake_models_revision(), revision, "replacement preserves its lightmap chart");
    assert!(renderer.sync_local_static_casters(&mut cx, &world));
    assert_ne!(first, renderer.frame_local_statics.meshes[0].geometry, "replacement geometry is live");
    renderer.retire_placed_copy(0);
    assert!(renderer.sync_local_static_casters(&mut cx, &world));
    assert_eq!(renderer.frame_local_statics.meshes.len(), 1, "only the primitive remains");
    world.entities[0].pos.x = 9.0;
    world.render_rev += 1;
    renderer.sync_world_primitives(&mut cx, &world);
    assert!(renderer.sync_local_static_casters(&mut cx, &world));
    assert_eq!(renderer.frame_local_statics.meshes[0].transform.v[12], 9.0);
    renderer.set_clustered_lighting(false);
    assert!(renderer.sync_local_static_casters(&mut cx, &world));
    assert!(renderer.frame_local_statics.meshes.is_empty(), "the atlas path supplies primitives separately");
    renderer.enter_realm();
    assert!(renderer.frame_local_statics.key.is_none());
}

impl Renderer {
    pub(super) fn admit_traced_casters(&mut self, scene: crate::custom_material::TracedScene) {
        self.gpu_baker.traced_casters.clear();
        self.gpu_baker.traced_casters.extend(self.traced_programs.values()
            .filter_map(|p| p.sun(scene)).filter(|b| !b.borrow().groups.is_empty()).cloned());
    }

    /// Placed model replacement and changed primitive casters explicitly
    /// invalidate the index. Unrelated asset arrivals leave it in place.
    pub(super) fn sync_local_static_casters(&mut self, cx: &mut Cx, world: &World) -> bool {
        let environment = self.stage.shows_environment();
        let key = crate::local_shadows::StaticKey {
            models: self.bake_models_revision(),
            world: !self.world_atlas_required(),
            terrain: world.terrain.as_ref().filter(|_| environment).map(|t| t.revision),
            voxels: world.voxel.as_ref().filter(|_| environment).map(|_| self.gi_scene_key(world)[3]),
        };
        if self.frame_local_statics.key == Some(key) { return false; }
        let mut registry = std::mem::take(&mut self.frame_local_statics);
        self.collect_local_static_casters(cx, world, &mut registry.meshes);
        if key.world {
            registry.meshes.extend_from_slice(&self.csm_world_primitives);
        }
        registry.index(key);
        self.frame_local_statics = registry;
        self.clustered.shadows.static_rows.invalidate();
        true
    }

    /// Lamps see all opaque architecture, including charted layers owned by
    /// the world atlas. Terrain and voxel tiles retain their depth geometry.
    pub(super) fn collect_local_static_casters(&mut self, cx: &mut Cx, world: &World, out: &mut Vec<crate::gpu_lightmap::GpuBakeMesh>) {
        use crate::gpu_lightmap::GpuBakeMesh;
        out.clear();
        let mut by_id = std::collections::HashMap::with_capacity(self.static_models.len());
        for (id, model) in &self.static_models {
            by_id.entry(id.as_str()).or_insert(model);
        }
        for (_, inst) in self.placed_models.live().filter(|(_, i)| !i.dynamic) {
            if self.model_casts_shadow.get(&inst.model) == Some(&false) { continue; }
            let Some(&model) = by_id.get(inst.model.as_str()) else { continue; };
            if model.morph.is_some(){continue;}
            let Some(bounds) = model.fixed_shadow_bounds() else { continue };
            let model_box = crate::lightmap::world_bounds(&inst.transform, bounds);
            for (geometry, texture, material) in std::iter::once((&model.geometry, &model.texture, &model.material))
                .chain(model.extra_draws.iter().map(|(g, t, _, _, m)| (g, t, m))) {
                if material.traced_required.is_some() || material.is_impostor() { continue }
                let Some(coverage) = caster_coverage(texture, material) else { continue };
                let cutout = coverage.filter(|_| material.surface.as_ref().is_none_or(|s| s.definition.msdf.is_none()));
                let (min, max) = material.cluster_bounds.map_or(model_box, |b| crate::lightmap::world_bounds(&inst.transform, b));
                out.push(GpuBakeMesh {geometry:geometry.geometry_id(),transform:inst.transform,min,max, material: None, cutout, msdf: None, band: Default::default() });
            }
        }
        fn shadow_geometry(cx:&mut Cx,source:&Geometry,cached:&mut Option<Geometry>)->Option<GeometryId> {
            if cached.is_none() {
                let (indices,vertices)=source.cpu_buffers(cx);
                let vertices=vertices.as_f32()?;
                let indices=indices.as_u32()?.to_vec();
                let mut packed=Vec::with_capacity(vertices.len()/16*crate::model::MODEL_VERTEX_FLOATS);
                for v in vertices.chunks_exact(16) {
                    packed.extend_from_slice(&v[..3]);
                    packed.resize(packed.len()+crate::model::MODEL_VERTEX_FLOATS-3,0.0);
                }
                let geometry=Geometry::new(cx); geometry.update(cx,indices,packed); *cached=Some(geometry);
            }
            cached.as_ref().map(Geometry::geometry_id)
        }
        if self.stage.shows_environment() {
            if let Some(terrain)=world.terrain.as_deref() {
                self.ensure_terrain_tiles(cx,terrain,world.terrain_materials.as_deref());
                for tile in &mut self.terrain_tiles {
                    if let Some(geometry)=shadow_geometry(cx,&tile.geometry,&mut tile.shadow_geometry) {
                        out.push(GpuBakeMesh{geometry,transform:Mat4f::identity(),min:tile.min,max:tile.max, material: None, cutout: None, msdf: None, band: Default::default() });
                    }
                }
            }
            self.ensure_voxel_tiles(cx,world.voxel.as_deref());
            for tile in &mut self.voxel_tiles {
                if let Some(geometry)=shadow_geometry(cx,&tile.geometry,&mut tile.shadow_geometry) {
                    out.push(GpuBakeMesh{geometry,transform:Mat4f::identity(),min:tile.min,max:tile.max, material: None, cutout: None, msdf: None, band: Default::default() });
                }
            }
        }
    }

    /// Atlas-free lights share the same fixed primitive set. A visible
    /// bake-skip primitive can change without advancing the geometry revision.
    pub(super) fn append_unbaked_world_casters(
        &mut self, cx: &mut Cx, world: &World,
        out: &mut Vec<crate::gpu_lightmap::GpuLmMover>,
    ) {
        let set = if self.world_atlas_required() {
            PrimitiveCasters::All
        } else {
            self.sync_world_primitives(cx, world);
            PrimitiveCasters::Live
        };
        self.world_primitive_casters(cx, world, set, |caster| out.push(caster));
    }

    fn world_primitive_casters(
        &mut self, cx: &mut Cx, world: &World, set: PrimitiveCasters,
        mut emit: impl FnMut(crate::gpu_lightmap::GpuLmMover),
    ) {
        for e in &world.entities {
            if e.kind != BodyKind::Static || e.hidden || !set.includes(!e.bake_skip)
                || primitive_bucket(e) != Some(PrimitiveBucket::Opaque) { continue; }
            let size = vec3f(e.half.x*2.0*e.scale.x,e.half.y*2.0*e.scale.y,e.half.z*2.0*e.scale.z);
            let transform = Self::rigid_transform(e);
            emit(self.primitive_caster(cx, e.shape, transform, size));
        }
        for p in &world.parts {
            let Some(owner) = entity_index_sorted(&world.entities,p.owner).map(|i|&world.entities[i]) else { continue; };
            if owner.hidden || p.color.w < 0.999 { continue; }
            if !set.includes(owner.kind == BodyKind::Static && !owner.bake_skip && !p.animated) { continue; }
            let size=vec3f(p.half.x*2.0*owner.scale.x,p.half.y*2.0*owner.scale.y,p.half.z*2.0*owner.scale.z);
            emit(self.primitive_caster(cx,p.shape,Self::part_transform(owner,p),size));
        }
    }

    fn primitive_caster(
        &mut self,cx:&mut Cx,shape:Shape,mut transform:Mat4f,size:Vec3f,
    ) -> crate::gpu_lightmap::GpuLmMover {
        let geometry=self.ensure_shadow_shape_geometry(cx,shape);
        for j in 0..3 { transform.v[j]*=size.x; transform.v[4+j]*=size.y; transform.v[8+j]*=size.z; }
        crate::gpu_lightmap::GpuLmMover {
            material: None, geometry,
            transform,min:vec3f(-0.5,-0.5,-0.5),max:vec3f(0.5,0.5,0.5),skin:None,morph:None,cutout:None,
        }
    }

    /// Keep the world's fixed primitive casters until geometry changes.
    pub(super) fn sync_world_primitives(&mut self, cx: &mut Cx, world: &World) {
        let key = (world.render_rev, world.content_generation, 0, 0);
        if self.shadow_gate.built == Some(key) { return; }
        self.refresh_shadow_receivers(world);
        let mut primitives = std::mem::take(&mut self.csm_world_primitives);
        // A world revision can also mean an edit to a hidden collider.
        // Compare the rigid prefix before invalidating an entire model forest.
        let mut next = 0;
        let mut changed = false;
        self.world_primitive_casters(cx, world, PrimitiveCasters::Fixed, |m| {
            let at = next;
            next += 1;
            if primitives.get(at).is_some_and(|p| p.geometry == m.geometry && p.transform == m.transform) { return; }
            changed = true;
            let (min, max) = crate::lightmap::world_bounds(&m.transform, (m.min, m.max));
            let mesh = crate::gpu_lightmap::GpuBakeMesh {
                geometry: m.geometry, transform: m.transform, min, max,
                material: None, cutout: None, msdf: None, band: Default::default(),
            };
            if at < primitives.len() { primitives[at] = mesh; } else { primitives.push(mesh); }
        });
        if changed || primitives.len() != next {
            primitives.truncate(next);
            self.frame_local_statics.key = None;
            self.gpu_baker.csm_rows.invalidate();
            self.gpu_baker.csm_casters_changed();
        }
        self.csm_world_primitives = primitives;
        self.shadow_gate.mark_built(key);
    }

    /// The depth passes' unit caster for one primitive shape, in the packed
    /// model layout (position lanes only — the depth shaders read nothing
    /// else), built once per shape.
    pub(super) fn ensure_shadow_shape_geometry(&mut self,cx:&mut Cx,shape:Shape)->GeometryId {
        let slot=shape.index();
        if self.shadow_shape_geometries[slot].is_none() {
            let (source,indices)=shape_geometry_data(shape);
            let mut vertices=Vec::with_capacity(source.len()/12*crate::model::MODEL_VERTEX_FLOATS);
            for p in source.chunks_exact(12) {
                vertices.extend_from_slice(&p[..3]);
                vertices.resize(vertices.len()+crate::model::MODEL_VERTEX_FLOATS-3,0.0);
            }
            let geometry=Geometry::new(cx);
            geometry.update(cx,indices,vertices);
            self.shadow_shape_geometries[slot]=Some(geometry);
        }
        self.shadow_shape_geometries[slot].as_ref().unwrap().geometry_id()
    }

    /// Every primitive shape's caster geometry, so [`Self::collect_lm_movers`]
    /// (which has no `Cx`) can cast each entity in its OWN shape.
    pub(super) fn ensure_entity_caster_geometries(&mut self, cx: &mut Cx) {
        for shape in Shape::ALL {
            self.ensure_shadow_shape_geometry(cx, shape);
        }
    }

    /// Every dynamic caster for the Realtime bake's depth passes: dynamic
    /// placed models (driven cars), skinned CHARACTERS (rest mesh + this
    /// frame's palette — [`Self::pack_skin_palettes`] must already have
    /// run), and Rigid/Mover primitive entities in their own shape (a
    /// marble casts a round shadow, a crate a square one). Fills `out`
    /// (cleared first), the buffer the frame passes every time.
    pub(super) fn collect_lm_movers(
        &self,
        world: &World,
        eye:Vec3f,
        lod_scale:f32,
        skinned_items: Option<&[SkinnedDraw]>,
        static_movers: &mut std::collections::HashSet<u64>,
        out: &mut Vec<crate::gpu_lightmap::GpuLmMover>,
    ) {
        out.clear();
        let trace = self.gpu_baker.mode() == crate::gpu_lightmap::GpuLightmapMode::Realtime
            && self.traced_programs.values().any(TracedProgram::wants_sun);
        if trace {
            for batch in self.traced_programs.values().filter_map(|p| p.sun_batch.as_ref()) {
                batch.borrow_mut().groups.clear();
            }
        }
        // A static placed copy casts here only through its parts or a
        // morph; the models that have either at some level (usually none).
        // The rest (a scattered forest: thousands of copies) are skipped
        // before any lookup.
        // Hash collisions only add lookups since static copies without parts or morphs push nothing.
        static_movers.clear();
        for (at, (name, root)) in self.static_models.iter().enumerate() {
            let levels = || std::iter::once(root).chain(root.lods.iter().map(|(_, m)| m));
            if levels().any(|m| !m.anim_parts.is_empty() || !m.driven_parts.is_empty() || m.morph.is_some()) {
                static_movers.insert(LiveId::from_str(name).0);
            }
            if trace && levels().any(|m| m.ordinary_shadow_bounds.is_some()) && self.model_casts_shadow.get(name) != Some(&false) {
                // Fixed traced layers can belong to blocks with no ordinary movers.
                for &slot in self.placed_models.static_by_model.get(at).into_iter().flatten() {
                    let Some(inst) = self.placed_models.get(slot) else { continue };
                    let distance = crate::asset_lod::instance_distance(&inst.transform, eye) * lod_scale;
                    let model = root.visible_shadow_level(distance);
                    model.collect_traced_groups(inst, &ModelTarget::Instance(slot), &self.model_anim_state, &self.traced_programs);
                }
            }
        }
        // A placed copy in a static block has no parts and no morph: it
        // pushes nothing here, so only the loose ones are walked.
        // Without blocks every placed copy is loose (walked by index, not listed).
        let loose = self.placed_blocks.loose_for(self.placed_models.len(), self.placed_scene_signature);
        let indexed = loose.into_iter().flat_map(|slots| slots.iter())
            .filter_map(|slot| self.placed_models.get(slot as usize).map(|m| (slot as usize, m)));
        let fallback = loose.is_none().then(|| self.placed_models.live()).into_iter().flatten();
        for (target,inst) in indexed.chain(fallback).map(|(i, m)| (ModelTarget::Instance(i), m))
            .chain(self.world_attachments.iter().enumerate().map(|(i,m)|(ModelTarget::Attachment(i),m))) {
            if !inst.dynamic && matches!(target, ModelTarget::Instance(_)) && (static_movers.is_empty() || !static_movers.contains(&LiveId::from_str(&inst.model).0)) {
                continue;
            }
            let Some(at) = self.static_models.iter().position(|(k, _)| *k == inst.model)
            else {
                continue;
            };
            if self.model_casts_shadow.get(&inst.model)==Some(&false){continue;}
            let root=&self.static_models[at].1;
            let distance=crate::asset_lod::instance_distance(&inst.transform,eye)*lod_scale;
            let visible = root.visible_shadow_level(distance);
            if trace && (inst.dynamic || matches!(target, ModelTarget::Attachment(_))) {
                visible.collect_traced_groups(inst, &target, &self.model_anim_state, &self.traced_programs);
            }
            // A chained base (hand-built LOD models) casts from its last,
            // cheapest level: a car's shadow is its silhouette on the road.
            let m = if self.is_lod_chain_base(&inst.model) {
                root.lods.last().map_or(visible, |(_, model)| model)
            } else { visible };
            let morph=m.morph.as_ref().map(|m|m.depth(self.model_anim_state.morph_weights(&target,&inst.model,&m.source)));
            let caster_for = |binding: &CustomMaterialInstance| {
                let program = self.custom_draws.get(&binding.name)?;
                Some((program.shadow?, binding.params, program.cutoff, program.bounds_pad))
            };
            let shared_caster = inst.layer_materials.is_empty().then(|| inst.material_of("").and_then(caster_for));
            let mut push_layer = |geometry: &Geometry, texture: &Texture, layer: &LayerMaterial,
                                  transform: Mat4f, min: Vec3f, max: Vec3f| {
                if layer.traced_required.is_some() || layer.is_impostor() { return }
                let caster = shared_caster.unwrap_or_else(|| inst.material_of(&layer.name).and_then(caster_for));
                let coverage = caster_coverage(texture, layer);
                if caster.is_none() && coverage.is_none() { return }
                let cutout = coverage.flatten()
                    .filter(|_| caster.is_none() && layer.surface.as_ref().is_none_or(|s| s.definition.msdf.is_none()));
                let pad = vec3f(1.0, 1.0, 1.0) * caster.map_or(0.0, |c| c.3);
                out.push(crate::gpu_lightmap::GpuLmMover {
                    material: caster.map(|(shader, params, cutoff, _)| crate::gpu_lightmap::MoverMaterial {
                        shader, params, cutoff, texture: texture.clone(),
                    }),
                    geometry: geometry.geometry_id(), transform, min: min - pad, max: max + pad,
                    skin: None, morph: morph.clone(), cutout,
                });
            };
            // Anim parts cast as MOVERS even when their level is static: the
            // static atlas was baked without them (they are not in its
            // stream), so a door's shadow can only come from the cascades —
            // and it has to follow the door, which is what a mover is.
            for part in &m.anim_parts {
                let pose = Mat4f::mul(&inst.transform, &self.model_anim_state.transform(&target,&inst.model,&part.def));
                for (geometry, texture, _, _, layer) in &part.draws {
                    push_layer(geometry, texture, layer, pose, part.def.min, part.def.max);
                }
            }
            for part in &m.driven_parts {
                let local = inst
                    .part_poses
                    .iter()
                    .find(|pose| pose.connection == part.def.connection)
                    .map(|pose| pose.transform)
                    .unwrap_or_else(|| part.def.rest_transform());
                let pose = Mat4f::mul(&inst.transform, &local);
                for (geometry, texture, _, _, layer) in &part.draws {
                    push_layer(geometry, texture, layer, pose, part.def.min, part.def.max);
                }
            }
            if !inst.dynamic && !matches!(target,ModelTarget::Attachment(_)) && morph.is_none() {
                continue;
            }
            // A multi-material GLB owns one resident geometry per layer.
            // The main geometry alone would make only layer zero cast; walk
            // every visible layer so "dynamic model" means the whole model.
            // A Splash material with a derived caster (a vertex hook or a
            // mask) casts through it: displaced geometry, cut-out holes.
            if m.triangles > 0 {
                push_layer(&m.geometry, &m.texture, &m.material, inst.transform, m.min, m.max);
            }
            for (geometry, texture, _, _, layer) in &m.extra_draws {
                push_layer(geometry, texture, layer, inst.transform, m.min, m.max);
            }
        }
        if let (Some(items), Some(palette_tex)) = (skinned_items, &self.skin_palette_tex) {
            for (i, item) in items.iter().enumerate() {
                let Some(base) = self.skin_joint_bases.get(i).copied().filter(|b| *b >= 0.0)
                else {
                    continue;
                };
                let Some(at) = self
                    .skin_rig_geometries
                    .iter()
                    .position(|(k, _, _)| *k == item.rig)
                else {
                    continue;
                };
                // Posed bounds when the host measured them; a generous
                // character-sized default otherwise (bounds only cull lamp
                // faces — the sun pass draws every caster regardless).
                let (min, max) = item
                    .bounds
                    .unwrap_or((vec3f(-1.0, 0.0, -1.0), vec3f(1.0, 2.2, 1.0)));
                let distance=crate::asset_lod::instance_distance(&item.transform,eye)*lod_scale;
                let lod=self.skin_lods.get(&item.rig).and_then(|levels|{let n=levels.partition_point(|(threshold,_)|*threshold<=distance);n.checked_sub(1).map(|i|&levels[i].1)});
                let morph=if let Some(lod)=lod{lod.morph.as_ref()}else{self.skin_morphs.get(&item.rig)};
                let morph=morph.map(|m|m.depth(item.morph_weights(&m.source)));
                let geometry = lod.map_or_else(||self.skin_rig_geometries[at].1.geometry_id(),|lod|lod.geometry.geometry_id());
                let skin = crate::gpu_lightmap::GpuLmSkin { joint_tex: palette_tex.clone(), joint_base: base };
                let caster = |geometry, cutout| crate::gpu_lightmap::GpuLmMover {
                    material: None, geometry, transform: item.transform, min, max,
                    morph: morph.clone(), skin: Some(skin.clone()), cutout,
                };
                // A rig draws by material part. While every part casts solid
                // the whole rest mesh is one caster; otherwise each part that
                // casts is its own, with its own coverage.
                let parts = lod.map(|lod| &lod.materials).or_else(|| self.skin_material_draws.get(&item.rig));
                let coverage = |part: &UploadedSkinMaterial| definition_coverage(&part.base, &part.surface.definition, false)
                    .map(|mask| mask.filter(|_| part.surface.definition.msdf.is_none()));
                match parts.filter(|parts| parts.iter().any(|part| !matches!(coverage(part), Some(None)))) {
                    Some(parts) => for part in parts {
                        if let Some(cutout) = coverage(part) {
                            out.push(caster(part.geometry.geometry_id(), cutout));
                        }
                    },
                    None => out.push(caster(geometry, None)),
                }
            }
        }
        {
            let caster_log = std::env::var_os("MAKEPAD_CSM_CASTER_LOG").is_some();
            for e in world.entities.iter() {
                if !matches!(e.kind, BodyKind::Mover | BodyKind::Rigid | BodyKind::Kinematic)
                    || e.alpha_primitive
                    || e.hidden
                    || e.parent != 0
                {
                    continue;
                }
                if caster_log {
                    log!(
                        "csm caster {:?}: id {} kind {:?} pos ({:.1},{:.1},{:.1}) half ({:.2},{:.2},{:.2}) scale ({:.2},{:.2},{:.2}) alpha {:.2}",
                        e.shape, e.id, e.kind, e.pos.x, e.pos.y, e.pos.z,
                        e.half.x, e.half.y, e.half.z,
                        e.scale.x, e.scale.y, e.scale.z, e.color.w
                    );
                }
                let s = vec3f(
                    e.half.x * e.scale.x * 2.0,
                    e.half.y * e.scale.y * 2.0,
                    e.half.z * e.scale.z * 2.0,
                );
                let mut t = Self::entity_rotation(e);
                for c in 0..3 {
                    t.v[c] *= s.x;
                    t.v[4 + c] *= s.y;
                    t.v[8 + c] *= s.z;
                }
                t.v[12] = e.pos.x;
                t.v[13] = e.pos.y;
                t.v[14] = e.pos.z;
                // Built by ensure_entity_caster_geometries before this runs;
                // a shape not yet resident skips one frame's shadow.
                let Some(geometry) = self.shadow_shape_geometries[e.shape.index()].as_ref() else { continue };
                out.push(crate::gpu_lightmap::GpuLmMover {
                    material: None,
                    geometry: geometry.geometry_id(),
                    transform: t,
                    min: vec3f(-0.5, -0.5, -0.5),
                    max: vec3f(0.5, 0.5, 0.5),
                    skin: None,
                    morph:None,
                    cutout: None,
                });
            }
        }
    }

    /// Per-frame GPU bake step: realizes scheduled jobs and encodes this
    /// frame's passes — the whole atlas once per dirty kick (both modes,
    /// statics only), plus any cascade depth pass due this frame.
    /// Pass ordering guarantees everything renders before the scene pass
    /// that samples it — same-frame delivery.
    pub(super) fn run_gpu_lightmap(
        &mut self,
        cx: &mut CxDraw,
        world: &World,
        movers: &[crate::gpu_lightmap::GpuLmMover],
        csm_view: Option<&crate::shadow_csm::CsmView>,
        eye: Vec3f,
    ) {
        self.gpu_baker.require_float_targets(crate::shadow_csm::csm_available(cx.cx.gpu_info().float_color_targets));
        // The materials' `csm_map` slot is a depth texture in every mode.
        self.gpu_baker.ensure_csm_fallback(cx.cx);
        // What this step leaves bound is this drawing's, for its views. Only
        // a scene draw runs it, and a renderer has one cascade atlas and one
        // local light set: a second scene draw by it in one drawing fits and
        // builds them again, and the first one's receivers and views then
        // see the second one's.
        let drawing = cx.cx.drawing_id();
        if self.gpu_baker.csm_fitted_in(drawing) {
            trace!("scene_draws", "two scene draws by one renderer in drawing {drawing}: the first one's receivers and views see the second one's cascades and local lights");
        }
        self.gpu_baker.stamp_csm_drawing(drawing);
        // Both cascade tiers serve worlds without an atlas. Off can skip the
        // baker in such a world once it has released the previous tier's targets.
        let tiers = crate::gpu_lightmap::dynamic_shadow_tiers(self.gpu_baker.mode());
        if !self.gpu_baker.has_state() && !tiers.csm && !tiers.static_csm {
            self.gpu_baker.sync_csm_targets(cx.cx);
            return;
        }
        self.sync_csm_custom_casters();
        // DEBUG (macOS): MAKEPAD_GPU_LM_DUMP=<prefix> writes the settled
        // GPU atlas as `<prefix>.a.pgm` (A = sun SDF) + `<prefix>.rgb.ppm`
        // (lamps) — the byte-level counterpart of the CPU bake's old
        // host lightmap dump, for numeric parity comparison.
        #[cfg(target_os = "macos")]
        {
            static DUMPED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            static DUMP_FRAME: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if let Ok(prefix) = std::env::var("MAKEPAD_GPU_LM_DUMP") {
                // MAKEPAD_GPU_LM_DUMP_FRAME=<n> delays the capture n bake
                // frames so a streamed-in world (or Realtime, which is idle
                // from its first frame) dumps the SETTLED scene, not the
                // first half-loaded bake.
                let wait = std::env::var("MAKEPAD_GPU_LM_DUMP_FRAME")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .unwrap_or(0);
                if self.gpu_baker.is_idle()
                    && DUMP_FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= wait
                    && !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    if let Some(atlas) = self.lightmap.clone() {
                        let prefix = prefix.clone();
                        if let Err(error) = cx.cx.read_render_texture(&atlas, move |result| {
                            let Ok((w, h, bytes)) = result else { log!("gpu lightmap: atlas readback failed"); return };
                            let mut pgm = format!("P5\n{w} {h}\n255\n").into_bytes();
                            pgm.extend(bytes.chunks_exact(4).map(|px| px[3]));
                            let _ = std::fs::write(format!("{prefix}.a.pgm"), pgm);
                            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
                            for px in bytes.chunks_exact(4) { ppm.extend([px[0], px[1], px[2]]); }
                            let _ = std::fs::write(format!("{prefix}.rgb.ppm"), ppm);
                            log!("gpu lightmap: dumped {w}x{h} atlas to {prefix}.a.pgm/.rgb.ppm");
                        }) { log!("gpu lightmap: {error}"); }
                    }
                    // The HAL returns float scratch targets in their native packed layout.
                    for (tex, name) in self.gpu_baker.debug_stage_textures() {
                        let prefix = prefix.clone();
                        if let Err(error) = cx.cx.read_render_texture(&tex, move |result| {
                            let Ok((w, h, bytes)) = result else { log!("gpu lightmap: {name} readback failed"); return };
                            if name.contains("depth") {
                                let _ = std::fs::write(format!("{prefix}.{name}.{w}x{h}.f32"), bytes.as_slice());
                                return;
                            }
                            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
                            for px in bytes.chunks_exact(4) { ppm.extend([px[0], px[1], px[2]]); }
                            let _ = std::fs::write(format!("{prefix}.{name}.ppm"), ppm);
                        }) { log!("gpu lightmap: {error}"); }
                    }
                }
            }
        }
        let mut sun = crate::sun::resolve_sun(&world.sun);
        // A world's own Sun steers the cascades and the bake too; else the
        // environment's sun (renderer/env_sun.rs). Only the direction: this
        // site never took the rig's colours, and the bake reads `sun.dir`.
        let (centre, cos_radius) = self.sun_disc_centre(world, sun.dir);
        sun.dir = centre;
        if self.clustered_frames % 240 == 0 && std::env::var_os("MAKEPAD_HDR_STATS").is_some() {
            log!("bake: sun dir {:?}", sun.dir);
        }
        // The re-bake idempotence probe (macOS readback): with
        // MAKEPAD_GPU_LM_REBAKE set, every settled bake reports its atlas
        // signature, and each bake after the first reports its DIFF against
        // the first — the instrument that measured the accumulator leak
        // (gpu_lightmap.rs, section 1). `=<n>` also re-bakes the same world n
        // times by itself: MODE=redirty re-bakes the realized layout into its
        // own targets, anything else re-kicks the whole job. MIN_REGIONS /
        // MIN_LAMPS hold the probe until the streamed world has arrived.
        #[cfg(target_os = "macos")]
        if let Some(n) = std::env::var("MAKEPAD_GPU_LM_REBAKE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SETTLED_FRAMES: AtomicUsize = AtomicUsize::new(0);
            static BAKES: AtomicUsize = AtomicUsize::new(0);
            let env_usize = |k: &str| {
                std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(0)
            };
            let (regions, lamps) = self.gpu_baker.debug_scene_size();
            if self.gpu_baker.is_idle()
                && regions >= env_usize("MAKEPAD_GPU_LM_REBAKE_MIN_REGIONS")
                && lamps >= env_usize("MAKEPAD_GPU_LM_REBAKE_MIN_LAMPS")
            {
                // Edge-triggered: one report per bake, not one per idle
                // frame — the readback and the diff are not free.
                if SETTLED_FRAMES.fetch_add(1, Ordering::Relaxed) == 2 {
                    let k = BAKES.fetch_add(1, Ordering::Relaxed);
                    if let Some(atlas) = self.lightmap.clone() {
                        let rects = self.gpu_baker.debug_region_rects();
                        if let Err(error) = cx.cx.read_render_texture(&atlas, move |result| {
                            match result {
                                Ok((w, h, bytes)) => lm_probe_report(k, w, h, regions, lamps, &bytes, &rects),
                                Err(error) => log!("lm probe: bake {k} readback: {error}"),
                            }
                        }) { log!("lm probe: bake {k}: {error}"); }
                    }
                    if k < n {
                        if std::env::var("MAKEPAD_GPU_LM_REBAKE_MODE").as_deref() == Ok("redirty") {
                            self.gpu_baker.debug_redirty();
                        } else {
                            if tiers.static_csm {
                                self.gpu_baker.csm_casters_changed();
                            }
                            self.kick_lightmap_bake(
                                world,
                                &sun,
                                crate::gpu_lightmap::BakeTrigger::WorldEdit,
                            );
                        }
                    }
                }
            } else {
                SETTLED_FRAMES.store(0, Ordering::Relaxed);
            }
        }
        self.gpu_baker.set_cascade_daylight(sun.dir);
        if self.gpu_baker.realtime_sun_active() && self.traced_programs.values().any(TracedProgram::wants_sun) {
            if self.gpu_baker.realtime_cascade_pass().is_none() { self.gpu_baker.sync_csm_targets(cx.cx); }
            let scene = self.traced_caster_scene(cx.cx, cx.current_pass_id());
            for (name, program) in &mut self.traced_programs {
                if program.wants_sun() { program.prepare(cx.cx, scene, name); }
            }
            self.admit_traced_casters(scene);
        }
        if tiers.static_csm && !self.world_atlas_required() {
            self.sync_world_primitives(cx.cx, world);
        }
        let csm_scene_bounds = self.csm_scene_bounds.or_else(|| {
            // The settled fit uses a snapped eye and extends its depth bounds
            // over the static caster slices only when that fit changes.
            if tiers.static_csm || self.world_atlas_required() { return None; }
            // An atlas no longer supplies the world bound. Include every
            // caster (and the eye) so elevated/offscreen sun casters cannot
            // disappear from the cascades' light-space depth window.
            let mut min = eye;
            let mut max = eye;
            for (lo, hi) in self.csm_static_blocks.iter().map(|b| (b.min, b.max)).chain(self.stream_casters.iter().map(|m| (m.min, m.max)))
                .chain(self.csm_world_primitives.iter().map(|m| (m.min, m.max)))
                .chain(movers.iter().map(|m| crate::lightmap::world_bounds(&m.transform, (m.min, m.max))))
            {
                min = vec3f(min.x.min(lo.x), min.y.min(lo.y), min.z.min(lo.z));
                max = vec3f(max.x.max(hi.x), max.y.max(hi.y), max.z.max(hi.z));
            }
            Some((min, max))
        });
        // The first slices follow ShadowRows::register. The streamed tail
        // changes independently and stays on the immediate path.
        // Only the cascades take the disc sample: `sun` stays at the centre,
        // so moving the sample never re-bakes the lightmap atlas.
        let delivery = self.gpu_baker.run_registered_frame(cx, crate::gpu_lightmap::GpuLmFrame {
            sun_dir: sun.dir,
            sun_disc: self.sun_disc_sample.map(|point| (point, cos_radius)),
            static_casters: &[
                crate::gpu_lightmap::CasterSlice { casters: &self.csm_static_casters, blocks: &self.csm_static_blocks },
                crate::gpu_lightmap::CasterSlice { casters: &self.csm_world_primitives, blocks: &[] },
                crate::gpu_lightmap::CasterSlice { casters: &self.stream_casters, blocks: &[] },
            ],
            movers,
            csm_view,
            eye,
            scene_bounds: csm_scene_bounds,
        });
        self.gpu_baker.traced_casters.clear();
        if let Some(d) = delivery {
            // Geometry can change during the settle debounce while an older
            // atlas finishes. Its remaps index the old model list.
            if d.world_revision != (world.render_rev, self.bake_models_revision()) {
                return;
            }
            self.lightmap = Some(d.atlas);
            self.lm_remaps = vec![Vec4f::default(); self.placed_models.len()];
            self.lm_remap_owners = vec![None; self.placed_models.len()];
            for (k, pi) in d.mesh_map.iter().enumerate() {
                if let Some(owner) = self.placed_models.get(*pi).and_then(|copy| self.lm_remap_owner(copy)) {
                    self.lm_remaps[*pi] = d.mesh_rects[k].uv_remap(d.size);
                    self.lm_remap_owners[*pi] = Some(owner);
                }
            }
            self.lm_remaps_rev = Some(self.models_rev);
            self.lm_remaps_generation = self.lm_remaps_generation.wrapping_add(1);
            self.lm_ground = match (d.planar_rects.first(), d.terrain_world) {
                (Some(r), Some(w)) => {
                    // Density in the log so a dump's texels map back to
                    // world coordinates without spelunking.
                    log!(
                        "gpu lightmap: ground region {}x{} px at ({},{}) over world ({:.1},{:.1}) span {:.1} — {:.2} texels/unit",
                        r.w, r.h, r.x, r.y, w.x, w.y, w.z,
                        r.w as f32 / w.z.max(0.0001)
                    );
                    Some((r.uv_remap(d.size), w))
                }
                _ => None,
            };
            self.lm_top = Some(d.top);
        }
    }

    /// Is the baked lightmap being SAMPLED? (The bake itself always runs.)
    pub fn lightmap_enabled(&self) -> bool {
        self.lightmap_enabled
    }

    /// Turn baked-lightmap sampling on/off; returns the new state. Off, the
    /// world renders on the analytic path alone: full sun everywhere the
    /// cascades do not shadow, and no baked lamp pools. Nothing is
    /// invalidated, so the toggle is instant in both directions.
    pub fn set_lightmap_enabled(&mut self, on: bool) -> bool {
        self.lightmap_enabled = on;
        on
    }

    /// Which SPACE the model lanes shade in.
    ///
    /// Off (the default) is the game's, and it is right for a game: its
    /// texels are sRGB bytes used as-is, its [`crate::sun::SunLight`] rig is
    /// display-referred (0.72 direct plus 0.28 ambient, one for a fully lit
    /// white surface), and their product goes straight into the 8-bit
    /// target. Nothing in that path is linear and nothing needs mapping.
    ///
    /// On, the lanes decode their texels to linear reflectance, shade there,
    /// and finish through the same ACES fit and display gamma the analytic
    /// sky, the fog colour and the path tracer already use. That is what a
    /// host shading with real light needs — and, just as much, what any host
    /// with DARK materials needs: multiplying a cosine by an sRGB-encoded
    /// albedo and writing it raw crushes the midtones, so a fully sunlit
    /// charcoal wall lands at a tenth of the value it should and reads as a
    /// silhouette against a sky that WAS tone mapped.
    ///
    /// Only the placed/attached model lanes carry it. A world that also
    /// drives the cube, terrain or water lanes is a game world, and games
    /// leave this off.
    /// Shadow debug view: every lit lane shows its sun cascade (red, green,
    /// blue; grey outside) scaled by the filtered shadow visibility.
    pub fn set_shadow_debug(&mut self, on: bool) {
        self.shadow_debug = on;
    }

    /// Apply the host's diagnostic settings (the host reads its own
    /// environment or flags; the engine reads none).
    pub fn set_host_settings(&mut self, settings: &HostSettings) {
        self.lm_debug = if settings.lm_debug { 1.0 } else { 0.0 };
        self.vfx.stats = settings.vfx_stats;
    }

    pub fn set_display_transform(&mut self, on: bool) {
        self.display_transform = if on { 1.0 } else { 0.0 };
    }

    /// Is the model lanes' linear + ACES lane on?
    pub fn display_transform(&self) -> bool {
        self.display_transform > 0.5
    }

    /// Flip it. The sandbox binds this to F9.
    pub fn toggle_lightmap(&mut self) -> bool {
        self.lightmap_enabled = !self.lightmap_enabled;
        self.lightmap_enabled
    }

    /// The lightmap atlas to bind: the real one, else a 1x1 "fully sunlit,
    /// no lamps" stand-in so shaders sample unconditionally. The stand-in
    /// is also what the kill switch binds — an atlas that says "lit, no
    /// lamps" everywhere IS the analytic path.
    pub(super) fn lightmap_texture(&mut self, cx: &mut Cx) -> Texture {
        if let (true, Some(t)) = (self.lightmap_enabled, &self.lightmap) {
            return t.clone();
        }
        if self.lm_fallback.is_none() {
            self.lm_fallback = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecBGRAu8_32 {
                    width: 1,
                    height: 1,
                    // A=255 (lit), RGB=0 (no lamp light).
                    data: Some(vec![0xFF00_0000]),
                    updated: TextureUpdated::Full,
                },
            ));
        }
        self.lm_fallback.clone().unwrap()
    }

    pub(super) fn upload_detail(
        &mut self,
        cx: &mut Cx,
        png: Option<&[u8]>,
        scale: [f32; 2],
    ) -> (Texture, [f32; 2]) {
        if scale[0].abs() <= 1e-4 || png.is_none() {
            return (self.detail_neutral(cx), [0.0, 0.0]);
        }
        match crate::texture_pack::image_buffer(png.unwrap()) {
            Ok(buf) => (buf.into_new_mip_repeat_texture(cx), scale),
            Err(_) => (self.detail_neutral(cx), [0.0, 0.0]),
        }
    }

    /// Make one draw layer's material resident.
    ///
    /// A material with no shininess is flattened to the neutral one on the
    /// way in, so nothing downstream has to remember that glTF's default
    /// `metallicFactor` is 1 — see [`LayerMaterial`]. A metallicRoughness
    /// image that fails to decode (a GLB embedding JPEG rather than PNG)
    /// degrades to the factors instead of failing the model: a prop that
    /// loses its roughness MAP still looks like the prop, and a prop that
    /// fails to load does not.
    ///
    /// The decoded pixels are consumed by the upload — `ImageBuffer` is moved
    /// into the texture — so the only host copy that outlives this call is
    /// the encoded PNG inside the `StaticModel`, which the caller drops.
    pub(super) fn upload_material(&mut self, cx: &mut Cx, pbr: &crate::model::PbrMaterial, name: std::sync::Arc<str>) -> LayerMaterial {
        if !pbr.is_shiny() {
            return LayerMaterial {
                name,
                cluster_bounds: None,
                traced_required: None,
                surface: None,
                metallic: 0.0,
                roughness: 1.0,
                orm: self.orm_neutral(cx),
                orm_on: false,
                mag_nearest: pbr.mag_nearest,
                // Base texture unknown here: keep the discarding shader.
                cutout: true,
                optics: Default::default(),
            };
        }
        let orm = pbr
            .orm_png
            .as_deref()
            .and_then(|bytes| crate::texture_pack::image_buffer(bytes).ok())
            .map(|buf| buf.into_new_mip_repeat_texture(cx));
        let optics = MaterialOptics::of(pbr);
        match orm {
            Some(tex) => LayerMaterial {
                optics,
                name,
                cluster_bounds: None,
                traced_required: None,
                surface: None,
                metallic: pbr.metallic,
                roughness: pbr.roughness,
                orm: tex,
                orm_on: true,
                mag_nearest: pbr.mag_nearest,
                // Base texture unknown here: keep the discarding shader.
                cutout: true,
            },
            None => LayerMaterial {
                optics,
                name,
                cluster_bounds: None,
                traced_required: None,
                surface: None,
                metallic: pbr.metallic,
                roughness: pbr.roughness,
                orm: self.orm_neutral(cx),
                orm_on: false,
                mag_nearest: pbr.mag_nearest,
                // Base texture unknown here: keep the discarding shader.
                cutout: true,
            },
        }
    }

    /// White 1x1: sampled as an ORM it multiplies both factors by 1, so a
    /// material that binds it reads exactly as its factors even if `orm_on`
    /// were ever set by mistake.
    pub(super) fn orm_neutral(&mut self, cx: &mut Cx) -> Texture {
        if self.orm_fallback.is_none() {
            self.orm_fallback = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecBGRAu8_32 {
                    width: 1,
                    height: 1,
                    data: Some(vec![0xFFFF_FFFF]),
                    updated: TextureUpdated::Full,
                },
            ));
        }
        self.orm_fallback.clone().unwrap()
    }

    pub(super) fn detail_neutral(&mut self, cx: &mut Cx) -> Texture {
        if self.detail_fallback.is_none() {
            self.detail_fallback = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecBGRAu8_32 {
                    width: 1,
                    height: 1,
                    data: Some(vec![0xFF80_8080]),
                    updated: TextureUpdated::Full,
                },
            ));
        }
        self.detail_fallback.clone().unwrap()
    }

    /// The shadow-top plane to bind plus its (base, range) decode: the real
    /// one, else a 1x1 "no blocker measured" stand-in (byte 255) so shaders
    /// sample unconditionally.
    pub(super) fn lm_top_binding(&mut self, cx: &mut Cx) -> (Texture, f32, f32) {
        if let (true, Some((t, base, range))) = (self.lightmap_enabled, &self.lm_top) {
            return (t.clone(), *base, *range);
        }
        if self.lm_top_fallback.is_none() {
            self.lm_top_fallback = Some(Texture::new_with_format(
                cx,
                TextureFormat::VecRu8 {
                    width: 1,
                    height: 1,
                    data: Some(vec![255]),
                    unpack_row_length: None,
                    updated: TextureUpdated::Full,
                },
            ));
        }
        (self.lm_top_fallback.clone().unwrap(), 0.0, 8.0)
    }

    /// Write this frame's cascade binding into one material family:
    /// `csm_map` (a sampled depth texture) at `slot` plus the shared `csm_*`
    /// uniforms. An off frame (Off / no target / sun down) writes the
    /// tier off and parks the baker's 1x1 depth fallback in the slot —
    /// `csm_vis` early-outs before sampling it, but the pipeline still
    /// wants a texture of the slot's kind bound. `fallback` only serves the
    /// frames before the baker has created that (it is never sampled).
    pub(super) fn write_csm_uniforms(
        cx: &mut Cx,
        dv: &mut DrawVars,
        binding: &Option<(crate::shadow_csm::CsmFrame, Texture, f32)>,
        fallback: &Texture,
        slot: usize,
        debug: bool,
    ) {
        dv.set_uniform(cx, live_id!(csm_debug), &[if debug { 1.0 } else { 0.0 }]);
        let Some((frame, depth, inv_res)) = binding.as_ref() else {
            dv.set_texture(slot, fallback);
            dv.set_uniform(cx, live_id!(csm_p), &[0.0, 0.001, 0.0, 0.0]);
            return;
        };
        dv.set_texture(slot, depth);
        if !frame.on {
            dv.set_uniform(cx, live_id!(csm_p), &[0.0, 0.001, 0.0, 0.0]);
            return;
        }
        let c = &frame.cascades;
        let mut da = [0.0f32; 4];
        let mut db = [0.0f32; 4];
        for i in 0..crate::shadow_csm::CSM_CASCADES {
            let (gs, go) = crate::shadow_csm::CSM_DEPTH_WINDOW;
            da[i] = gs;
            db[i] = go;
        }
        let mode = if frame.settled { 2.0 } else { 1.0 };
        dv.set_uniform(cx, live_id!(csm_p), &[mode, *inv_res, frame.seed, crate::shadow_csm::CSM_CELL_PERIOD as f32]);
        dv.set_uniform(cx, live_id!(csm_da), &da);
        dv.set_uniform(cx, live_id!(csm_db), &db);
        dv.set_uniform(
            cx,
            live_id!(csm_zw),
            &[c[0].z_per_world, c[1].z_per_world, c[2].z_per_world, c[3].z_per_world],
        );
        dv.set_uniform(
            cx,
            live_id!(csm_texel),
            &[c[0].texel_world, c[1].texel_world, c[2].texel_world, c[3].texel_world],
        );
        dv.set_uniform(cx, live_id!(csm_gx), &[c[0].grid[0], c[1].grid[0], c[2].grid[0], c[3].grid[0]]);
        dv.set_uniform(cx, live_id!(csm_gy), &[c[0].grid[1], c[1].grid[1], c[2].grid[1], c[3].grid[1]]);
        for (i, id) in [live_id!(csm_rect0), live_id!(csm_rect1), live_id!(csm_rect2), live_id!(csm_rect3)].into_iter().enumerate() {
            dv.set_uniform(cx, id, &crate::shadow_csm::csm_tile_rect(frame.layout, i));
        }
        dv.set_uniform(cx, live_id!(csm_pcss), &frame.pcss);
        let play_area = matches!(frame.layout, crate::shadow_csm::CsmLayout::PlayArea(_));
        dv.set_uniform(cx, live_id!(csm_mover_ctl), &[play_area as u8 as f32, frame.movers as u8 as f32, 0.0, 0.0]);
        let rows = |v: Vec4f| [v.x, v.y, v.z, v.w];
        for (i, (rx, ry, rz)) in [
            (live_id!(csm_rx0), live_id!(csm_ry0), live_id!(csm_rz0)),
            (live_id!(csm_rx1), live_id!(csm_ry1), live_id!(csm_rz1)),
            (live_id!(csm_rx2), live_id!(csm_ry2), live_id!(csm_rz2)),
            (live_id!(csm_rx3), live_id!(csm_ry3), live_id!(csm_rz3)),
        ]
        .into_iter()
        .enumerate()
        {
            dv.set_uniform(cx, rx, &rows(c[i].rx));
            dv.set_uniform(cx, ry, &rows(c[i].ry));
            dv.set_uniform(cx, rz, &rows(c[i].rz));
        }
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::material_surface::MaterialSurface;

    #[test]
    fn casters_follow_the_visible_coverage() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let texture = Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 { width: 1, height: 1, data: Some(vec![0]), updated: TextureUpdated::Full });
        let coverage = |alpha_mode, base_alpha, alpha_cutoff, transmits| {
            let surface = MaterialSurface { alpha_mode, base_alpha, alpha_cutoff, ..Default::default() };
            definition_coverage(&texture, &surface, transmits).map(|mask| mask.map(|mask| (mask.cutoff, mask.factor)))
        };
        assert_eq!(coverage(0, 1.0, 0.5, false), Some(None), "opaque casts solid");
        assert_eq!(coverage(0, 1.0, 0.5, true), None, "unmasked glass casts nothing");
        assert_eq!(coverage(2, 1.0, 0.5, false), None, "blended casts nothing");
        assert_eq!(coverage(1, 0.8, 0.4, false), Some(Some((0.4, 0.8))));
        assert_eq!(coverage(1, 0.8, 0.4, true), Some(Some((0.4, 0.8))), "a mask is coverage on glass too");
        assert_eq!(coverage(1, 0.3, 0.4, false), None, "no texel can pass");
        assert_eq!(coverage(1, 0.3, 0.0, false), Some(None), "every texel passes");
    }
}
