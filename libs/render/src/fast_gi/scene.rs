//! GI scene snapshots: the static world as instances over SHARED meshes.
//!
//! A snapshot copies transforms and materials. Each render mesh is cached
//! by geometry id, geometry data generation and albedo texture id.
//! Later snapshots reuse the mesh while those inputs match, so a script
//! edit or hot reload costs O(instances) here and the voxel worker does the
//! rest. Only instances overlapping the region around the camera are sent;
//! the others are counted, never a reason to switch GI off.
use super::*;
use crate::fast_gi::{Instance, Mesh, Snapshot, voxels::{gi_image, MeshImage}};
use crate::texture_restore::{coarse_level, held_tail};
use std::sync::Arc;
fn rgb(c:Vec4f)->Vec3f{vec3f(c.x,c.y,c.z)}
fn scaled(mut t:Mat4f,size:Vec3f)->Mat4f{for j in 0..3{t.v[j]*=size.x;t.v[4+j]*=size.y;t.v[8+j]*=size.z;}t}
// The loader has already multiplied emissiveFactor by emissiveStrength.
// Read only this draw layer's material; coverage is applied by the worker.
fn material(m:&LayerMaterial)->(Vec3f,f32){let e=m.surface.as_ref().map(|s|s.definition.emissive).unwrap_or([0.0;3]);(vec3f(e[0],e[1],e[2]),if m.surface.is_some(){1.0-m.metallic.clamp(0.0,1.0)}else{1.0})}

impl MeshImage {
    pub(crate) fn from_texture(cx: &mut Cx, texture: &Texture) -> Option<Self> {
        let held;
        let format = match texture.get_format(cx) {
            TextureFormat::VecMipCompressed { data: None, .. } => {
                held = held_tail(texture.texture_id())?;
                &held
            }
            format => &*format,
        };
        match format {
            TextureFormat::VecBGRAu8_32 { width, height, data: Some(data), .. } =>
                gi_image(*width, *height, data).map(Self::bgra),
            // A chain without a level that small is sampled like an unmipped texture.
            TextureFormat::VecMipBGRAu8_32 { width, height, max_level, data: Some(data), .. } =>
                coarse_level(*width, *height, *max_level, data.as_slice(), usize::saturating_mul)
                    .map(|(w, h, words)| (w, h, words.to_vec()))
                    .or_else(|| gi_image(*width, *height, data.as_slice()))
                    .map(Self::bgra),
            TextureFormat::VecMipCompressed { width, height, max_level, format, data: Some(data), .. } => {
                if !matches!(format, CompressedTextureFormat::Astc4x4 | CompressedTextureFormat::Bc7) { return None; }
                let (w, h, blocks) = coarse_level(*width, *height, *max_level, data.as_slice(), CompressedTextureFormat::level_bytes)?;
                Some(Self::compressed(w, h, *format, blocks))
            }
            _ => None,
        }
    }
}

/// The cached GI copy of a render geometry (+ its albedo texture).
pub(super) fn gi_mesh(cache:&mut crate::fast_gi::MeshCache,cx:&mut Cx,geometry:&Geometry,stride:usize,color_lane:i32,texture:Option<&Texture>)->Option<Arc<Mesh>>{
    let generation=cache.generation;
    let geometry_id = geometry.geometry_id();
    let key = (geometry_id, cx.geometries[geometry_id].data_generation);
    let texture_id=texture.map(|t|t.texture_id());
    if let Some(e)=cache.geometry.get_mut(&key).and_then(|v|v.iter_mut().find(|e|e.0==texture_id)){e.2=generation;return Some(e.1.clone());}
    let image = texture.and_then(|t| MeshImage::from_texture(cx, t));
    let (indices,vertices)=geometry.cpu_buffers(cx);
    let mesh=Arc::new(Mesh::with_image(vertices.as_f32()?.to_vec(),indices.as_u32()?.to_vec(),stride,color_lane,image)?);
    cache.geometry.entry(key).or_default().push((texture_id,mesh.clone(),generation));
    Some(mesh)
}

impl Renderer {
    fn gi_shape(&mut self,shape:Shape)->Option<Arc<Mesh>>{
        if let Some(m)=self.gi.meshes.shapes.get(&shape.index()){return Some(m.clone());}
        let (v,i)=shape_geometry_data(shape);
        let mesh=Arc::new(Mesh::new(v,i,12,-1,None)?);
        self.gi.meshes.shapes.insert(shape.index(),mesh.clone());
        Some(mesh)
    }
    /// The static scene around `center` for the GI voxel worker.
    pub(super) fn gi_snapshot(&mut self,cx:&mut Cx,world:&World,region:(Vec3f,Vec3f))->Snapshot{
        self.gi.meshes.generation+=1;
        let mut out=Vec::new();let mut omitted=0usize;
        let mut push=|i:Option<Instance>,out:&mut Vec<Instance>|if let Some(i)=i{if i.overlaps(region){out.push(i)}else{omitted+=1}};
        if self.stage.shows_environment(){
            if let Some(terrain)=world.terrain.as_deref(){self.ensure_terrain_tiles(cx,terrain,world.terrain_materials.as_deref());}
            self.ensure_voxel_tiles(cx,world.voxel.as_deref());
            let tiles = self.terrain_tiles.iter().map(|t| &t.geometry)
                .chain(self.voxel_tiles.iter().map(|t| &t.geometry));
            for g in tiles {
                let m=gi_mesh(&mut self.gi.meshes,cx,g,16,8,None);
                push(m.and_then(|m|Instance::new(m,Mat4f::identity(),vec3f(1.0,1.0,1.0),Vec3f::default(),1.0)),&mut out);
            }
        }
        for e in &world.entities {
            if e.kind!=BodyKind::Static || e.hidden || primitive_bucket(e)!=Some(PrimitiveBucket::Opaque){continue;}
            let size=vec3f(e.half.x*e.scale.x,e.half.y*e.scale.y,e.half.z*e.scale.z)*2.0;
            let m=self.gi_shape(e.shape);
            push(m.and_then(|m|Instance::new(m,scaled(Self::rigid_transform(e),size),rgb(e.color),rgb(e.color)*(e.glow*0.6),1.0)),&mut out);
        }
        for p in &world.parts {
            let Some(e)=entity_index_sorted(&world.entities,p.owner).map(|i|&world.entities[i])else{continue;};
            if e.kind!=BodyKind::Static||e.hidden||p.color.w<0.999{continue;}
            let size=vec3f(p.half.x*e.scale.x,p.half.y*e.scale.y,p.half.z*e.scale.z)*2.0;
            let m=self.gi_shape(p.shape);
            push(m.and_then(|m|Instance::new(m,scaled(Self::part_transform(e,p),size),rgb(p.color),rgb(p.color)*(p.glow*0.6),1.0)),&mut out);
        }
        // Movers, animated parts and skinned actors are not GI occluders:
        // as solid boxes they left ghosts; they still RECEIVE GI.
        let models:std::collections::HashMap<&str,usize>=self.static_models.iter().enumerate().map(|(i,(id,_))|(id.as_str(),i)).collect();
        for (_, inst) in self.placed_models.live() {
            if inst.dynamic||self.model_casts_shadow.get(&inst.model)==Some(&false){continue;}
            let Some(&mi)=models.get(inst.model.as_str())else{continue;};
            let m=&self.static_models[mi].1;
            if m.morph.is_some() || m.fixed_shadow_bounds().is_none(){continue;}
            for (g,t,mat) in std::iter::once((&m.geometry,&m.texture,&m.material)).chain(m.extra_draws.iter().map(|(g,t,_,_,mat)|(g,t,mat))){
                if mat.traced_required.is_some() || mat.is_impostor() || mat.surface.as_ref().is_some_and(|s|s.definition.alpha_mode==2){continue;}
                let (emission,diffuse)=material(mat);
                let m=gi_mesh(&mut self.gi.meshes,cx,g,7,5,Some(t));
                push(m.and_then(|m|Instance::new(m,inst.transform,rgb(inst.tint),emission,diffuse)),&mut out);
            }
        }
        for inst in &self.gi_extra_instances {
            push(Some(inst.clone()), &mut out);
        }
        self.gi.meshes.evict();
        if omitted>0&&omitted!=self.gi_snapshot_omitted&&std::env::var_os("MAKEPAD_GI_STATS").is_some(){log!("fast GI: {omitted} instance(s) outside the GI region around the camera");}
        self.gi_snapshot_omitted=omitted;self.gi.stats.omitted_instances=omitted;
        let triangles=out.iter().map(|i|i.triangles()).sum();
        Snapshot{instances:out,triangles,region:Some(region)}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_layers_keep_their_own_emission_through_snapshot_and_voxelization() {
        use crate::fast_gi::voxels::{VoxelLayout, VoxelWorld, BRICK};
        use crate::material_surface::MaterialSurface;
        use crate::model::{PbrMaterial, StaticDrawLayer};

        let layer = |x: f32, emissive| {
            let mut vertices = Vec::new();
            for (dx, dy) in [(0.0, 0.0), (0.2, 0.0), (0.2, 0.2), (0.0, 0.2)] {
                vertices.extend_from_slice(&[x + dx, 0.4 + dy, 0.5, 0.0, 0.0, f32::from_bits(0xffff_ffff), 0.0]);
            }
            StaticDrawLayer {
                name: Default::default(),
                vertices, indices: vec![0, 1, 2, 0, 2, 3], uvs: vec![[0.0; 2]; 4],
                texture_png: None, detail_png: None, detail_scale: [1.0; 2],
                pbr: PbrMaterial { metallic: 0.0, surface: Some(Arc::new(MaterialSurface { emissive, ..Default::default() })), ..Default::default() },
            }
        };
        let layers = vec![layer(0.4, [9.0, 4.5, 0.0]), layer(2.4, [0.0; 3])];
        let model = StaticModel {
            material_name: Default::default(),
            vertices: layers.iter().flat_map(|l| l.vertices.iter().copied()).collect(),
            indices: vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7],
            min: vec3f(0.4, 0.4, 0.5), max: vec3f(2.6, 0.6, 0.5),
            texture_uri: None, texture_png: None, parts: Vec::new(), ground_ao: None,
            draw_layers: layers, detail_png: None, detail_scale: [1.0; 2], prelit: false,
            anim_parts: Vec::new(), driven_parts: Vec::new(), sky: None,
            liquids: Vec::new(), liquid_ranges: Vec::new(), pbr: Default::default(),
        };
        // Only CPU geometry/texture handles are allocated; no GPU or window.
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        let prepared = PreparedStaticPreview::prepare(model).unwrap();
        let uploaded = renderer.upload_static_preview(&mut cx, prepared);
        renderer.install_uploaded_static("layered-emitter", uploaded);
        renderer.set_models(vec![ModelInstance {
            model: "layered-emitter".into(), transform: Mat4f::identity(),
            tint: vec4(1.0, 1.0, 1.0, 1.0), color_adjust: vec4(0.0, 1.0, 1.0, 0.0),
            dynamic: false, depth_order: 0.0, part_poses: Vec::new(), custom_material: None,
            layer_materials: Vec::new(),
            lamps: Default::default(),
        }]);
        let snapshot = renderer.gi_snapshot(&mut cx, &World::default(), (Vec3f::default(), vec3f(8.0, 8.0, 8.0)));
        assert_eq!(snapshot.instances.len(), 2, "one GI instance per model draw layer");
        assert_eq!(snapshot.instances[0].emission, vec3f(9.0, 4.5, 0.0), "material emission is already scaled");
        assert_eq!(snapshot.instances[1].emission, Vec3f::default(), "the other layer has no emission");
        let layout = VoxelLayout { dims: [BRICK; 3], levels: 1, voxel: 1.0, home: [0.0; 3] };
        let mut voxels = VoxelWorld::new(layout);
        voxels.update(Some(Arc::new(snapshot)), &[[0, 0, 0]]);
        assert_ne!(voxels.emission[layout.texel(0, [0, 0, 0])], 0, "the emitting layer contributes light");
        assert_eq!(voxels.solid(0, [2, 0, 0]), Some(true), "the non-emitting layer is present");
        assert_eq!(voxels.emission[layout.texel(0, [2, 0, 0])], 0, "emission never spreads to the other layer");

        renderer.static_models[0].1.geometry.update_indices(&mut cx, vec![0, 1, 2]);
        let edited = renderer.gi_snapshot(&mut cx, &World::default(), (Vec3f::default(), vec3f(8.0, 8.0, 8.0)));
        assert_eq!(edited.instances[0].triangles(), 1, "the GI copy must follow an in-place geometry edit");
    }

    #[test]
    fn set_gi_fields_composes_alongside_world_snapshot_and_updates_scene_key() {
        use crate::fast_gi::{GiField, GiInstance};

        struct BoxField(u64);
        impl GiField for BoxField {
            fn bounds(&self) -> (Vec3f, Vec3f) { (vec3f(0.0, 0.0, 0.0), vec3f(2.0, 2.0, 2.0)) }
            fn key(&self) -> u64 { self.0 }
            fn sample(&self, _: (Vec3f, Vec3f), points: &[[f32; 3]], out: &mut Vec<(f32, u8)>) {
                out.extend(points.iter().map(|_| (0.0, 1)));
            }
            fn material(&self, _: u8) -> (Vec3f, Vec3f, f32) {
                (vec3f(0.8, 0.8, 0.8), Vec3f::default(), 1.0)
            }
        }

        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut renderer = Renderer::default();
        let world = World::default();
        let base_key = renderer.gi_scene_key(&world);
        let region = (vec3f(-4.0, -4.0, -4.0), vec3f(4.0, 4.0, 4.0));
        assert!(renderer.gi_snapshot(&mut cx, &world, region).instances.is_empty());

        let inst = GiInstance::field(Arc::new(BoxField(42)), Mat4f::identity()).unwrap();
        renderer.set_gi_fields(42, vec![inst]);
        let key1 = renderer.gi_scene_key(&world);
        assert_ne!(key1, base_key, "adding GI fields must invalidate the GI scene key");
        assert_eq!(renderer.gi_snapshot(&mut cx, &world, region).instances.len(), 1);

        let far = GiInstance::field(Arc::new(BoxField(99)), Mat4f::translation(vec3f(100.0, 0.0, 0.0))).unwrap();
        renderer.set_gi_fields(99, vec![far]);
        assert_ne!(renderer.gi_scene_key(&world), key1);
        assert!(renderer.gi_snapshot(&mut cx, &world, region).instances.is_empty(), "out-of-region GI field is culled");

        renderer.set_gi_fields(0, Vec::new());
        assert_eq!(renderer.gi_scene_key(&world), base_key, "clearing GI fields restores the base scene key");
    }
}
