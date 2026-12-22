//! A single transform publication for the two rigid depth passes.

use super::{DrawLmRigidDepth, DrawLmRigidDepthCutout, GpuBakeMesh, ShadowMask};
use crate::renderer::{resident_ranges, ResidentRows, RowRecordings};
use makepad_draw::*;
use makepad_platform::retained_instances::RetainedInstances;

#[derive(Default)]
pub(crate) struct ShadowRows {
    draw: Option<Box<DrawLmRigidDepth>>,
    masked: Option<Box<DrawLmRigidDepthCutout>>,
    has_masks: bool,
    masks_ready: bool,
    mask_group: Option<(GeometryId, TextureId, [u32; 4], bool)>,
    stream: Option<ResidentRows>,
    recordings: RowRecordings,
    registered: bool,
    /// Row by this light's caster index. Text and derived materials keep their own draws.
    offsets: Vec<u32>,
    selected: Vec<u32>,
    ranges: Vec<std::ops::Range<u32>>,
}

impl ShadowRows {
    pub fn invalidate(&mut self) {
        self.registered = false;
    }

    pub fn contains(&self, index: usize) -> bool {
        self.offsets.get(index).is_some_and(|&row| row != u32::MAX)
    }

    /// The registries have different ordering and coverage. Join their
    /// transforms at registration only, keeping the sun's spatial order.
    pub fn register<'a>(
        sun: &mut Self, casters: impl Iterator<Item = &'a GpuBakeMesh>,
        lamp: &mut Self, local: &[GpuBakeMesh],
    ) {
        if sun.registered && lamp.registered { return; }
        let mut rows = Vec::new();
        let mut positions = std::collections::HashMap::new();
        let mut row = |mesh: &GpuBakeMesh, masks: &mut bool| {
            if mesh.material.is_some() || mesh.msdf.is_some() { return u32::MAX; }
            *masks |= mesh.cutout.is_some();
            *positions.entry(mesh.transform.v.map(f32::to_bits)).or_insert_with(|| {
                let at = (rows.len() / 16) as u32;
                rows.extend_from_slice(&mesh.transform.v);
                at
            })
        };
        sun.offsets.clear();
        sun.has_masks = false;
        sun.offsets.extend(casters.map(|m| row(m, &mut sun.has_masks)));
        lamp.offsets.clear();
        lamp.has_masks = false;
        lamp.offsets.extend(local.iter().map(|m| row(m, &mut lamp.has_masks)));
        let data = (!rows.is_empty()).then(|| RetainedInstances::new(16, rows.into()).expect("complete transforms"));
        for set in [sun, lamp] {
            set.registered = true;
            set.stream = data.clone().map(ResidentRows::new);
        }
    }

    /// Keep using the ordinary depth draw while the pass pipeline builds.
    pub fn ready(&mut self, cx: &mut CxDraw) -> bool {
        if !self.registered || self.stream.is_none() || self.offsets.is_empty() { return false; }
        if self.draw.is_none() {
            self.draw = cx.cx.try_with_vm(|vm| Box::new(DrawLmRigidDepth::script_new_with_default(vm)));
        }
        let usable = |vars: &mut DrawVars, cx: &mut CxDraw| {
            vars.ensure_shader_ready(cx.cx);
            vars.draw_shader_id.is_some_and(|id| {
                cx.draw_shaders[id.index].mapping.instances.total_slots == 16 && cx.draw_shader_ready_here(id)
            })
        };
        if self.has_masks && self.masked.is_none() {
            self.masked = cx.cx.try_with_vm(|vm| Box::new(DrawLmRigidDepthCutout::script_new_with_default(vm)));
        }
        self.masks_ready = self.has_masks && self.masked.as_mut().is_some_and(|d| usable(&mut d.depth.draw_vars, cx));
        self.draw.as_mut().is_some_and(|d| usable(&mut d.draw_vars, cx))
    }

    pub fn project(&mut self, cx: &Cx, lamp: bool, view: [Vec4f; 5], scissor: Option<[u32; 4]>) {
        let project = |vars: &mut DrawVars| {
            vars.options.scissor = scissor;
            vars.set_uniform(cx, live_id!(lamp_face), &[if lamp { 1.0 } else { 0.0 }]);
            let keys = [live_id!(view_rx), live_id!(view_ry), live_id!(view_rz), live_id!(view_tile), live_id!(depth_window)];
            for (id, v) in keys.into_iter().zip(view) {
                vars.set_uniform(cx, id, &[v.x, v.y, v.z, v.w]);
            }
        };
        project(&mut self.draw.as_mut().unwrap().draw_vars);
        if self.masks_ready { project(&mut self.masked.as_mut().unwrap().depth.draw_vars); }
    }

    pub fn accepts_mask(&self, index: usize) -> bool {
        self.masks_ready && self.contains(index)
    }

    /// The same geometry can appear with distinct alpha maps, cutoffs
    /// and vertex coverage. Fades always use the per-copy draw.
    pub fn push_mask(&mut self, cx: &mut CxDraw, geometry: GeometryId, index: usize, mask: &ShadowMask, card: bool) {
        debug_assert!(self.accepts_mask(index));
        let key = (geometry, mask.texture.texture_id(), mask.ctl().map(f32::to_bits), card);
        if self.mask_group != Some(key) {
            self.flush(cx);
            let vars = &mut self.masked.as_mut().unwrap().depth.draw_vars;
            vars.geometry_id = Some(geometry);
            mask.bind(cx.cx, vars);
            vars.set_uniform(cx.cx, live_id!(shadow_card), &[if card { 1.0 } else { 0.0 }]);
            self.mask_group = Some(key);
        }
        self.selected.push(self.offsets[index]);
    }

    pub fn push(&mut self, cx: &mut CxDraw, geometry: GeometryId, index: usize) {
        let row = self.offsets[index];
        debug_assert_ne!(row, u32::MAX);
        if self.mask_group.is_some() || self.draw.as_ref().unwrap().draw_vars.geometry_id != Some(geometry) {
            self.flush(cx);
            self.draw.as_mut().unwrap().draw_vars.geometry_id = Some(geometry);
        }
        self.selected.push(row);
    }

    pub fn flush(&mut self, cx: &mut CxDraw) {
        if self.selected.is_empty() { return; }
        let vars = if self.mask_group.take().is_some() {
            &mut self.masked.as_mut().unwrap().depth.draw_vars
        } else {
            &mut self.draw.as_mut().unwrap().draw_vars
        };
        let stream = self.stream.as_mut().unwrap();
        resident_ranges(&mut self.selected, &mut self.ranges);
        stream.draw(cx, &mut self.recordings, vars, &self.ranges);
        self.selected.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu_lightmap::CasterBand;

    fn leaf_mask(cx: &mut Cx) -> ShadowMask {
        ShadowMask {
            texture: Texture::new_with_format(cx, TextureFormat::VecBGRAu8_32 {
                width: 1, height: 1, data: Some(vec![0xffff_ffff]), updated: TextureUpdated::Full,
            }),
            cutoff: 0.5, factor: 1.0, tex_alpha: 1.0, vertex_alpha: 0.0,
        }
    }

    #[test]
    fn both_registries_share_transforms_and_replacements_keep_their_own_order() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let geometry = Geometry::new(&mut cx);
        let mesh = |x| {
            let mut transform = Mat4f::identity();
            transform.v[12] = x;
            GpuBakeMesh { geometry: geometry.geometry_id(), transform, min: Vec3f::default(), max: Vec3f::default(),
                material: None, cutout: None, msdf: None, band: CasterBand::All }
        };
        let mut text = mesh(7.0);
        text.cutout = Some(leaf_mask(&mut cx));
        text.msdf = Some((crate::material_surface::MsdfText {
            fill: [1.0; 4], border: [0.0; 4], range: 4.0, border_width: 0.0, plate_cells: None,
        }, 1.0, -23.0));
        let mut fixed = [mesh(1.0), text, mesh(2.0), mesh(1.0)];
        let mut lights = [mesh(2.0), mesh(3.0), mesh(1.0)];
        lights[0].cutout = Some(leaf_mask(&mut cx));
        let (mut sun, mut lamp) = (ShadowRows::default(), ShadowRows::default());
        let id = |s: &ShadowRows| s.stream.as_ref().unwrap().rows.id();
        ShadowRows::register(&mut sun, fixed.iter(), &mut lamp, &lights);
        assert_eq!(sun.offsets, [0, u32::MAX, 1, 0]);
        assert_eq!(lamp.offsets, [1, 2, 0]);
        assert!(!sun.contains(1) && !sun.contains(4), "text and streamed tail keep their original shaders");
        assert!(!sun.has_masks && lamp.has_masks, "only the lamp needs the mask pipeline");
        assert!(!lamp.accepts_mask(0), "the immediate draw covers pipeline warm-up");
        let first = id(&sun);
        assert_eq!(first, id(&lamp));
        assert_eq!(sun.stream.as_ref().unwrap().rows.count(), 3);
        ShadowRows::register(&mut sun, fixed.iter(), &mut lamp, &lights);
        assert_eq!(first, id(&sun));
        fixed[0] = mesh(4.0);
        sun.invalidate();
        ShadowRows::register(&mut sun, fixed.iter(), &mut lamp, &lights);
        assert_ne!(first, id(&sun));
        assert_eq!(id(&sun), id(&lamp));
        assert_eq!(lamp.offsets, [1, 3, 2]);
        assert_eq!(sun.stream.as_ref().unwrap().rows.data()[12], 4.0);
    }

    #[test]
    fn tile_projections_and_sparse_groups_share_the_same_depth_stream() {
        let mut cx = crate::renderer::variants::tests::shader_cx();
        let geometry = Geometry::new(&mut cx);
        let id = geometry.geometry_id();
        let mut transforms = Vec::new();
        for x in 0..4 {
            let mut t = Mat4f::identity();
            t.v[12] = x as f32;
            transforms.extend_from_slice(&t.v);
        }
        let rows = RetainedInstances::new(16, transforms.into()).unwrap();
        let mut set = ShadowRows {
            registered: true, has_masks: true, stream: Some(ResidentRows::new(rows.clone())),
            offsets: vec![0, 1, 2, 3], ..Default::default()
        };
        let leaf = leaf_mask(&mut cx);
        let other = ShadowMask { cutoff: 0.75, ..leaf_mask(&mut cx) };
        let dark = ShadowMask { cutoff: 0.75, ..leaf.clone() };
        let pass = DrawPass::new(&mut cx);
        let mut list = DrawList::new(&mut cx);
        let event = DrawEvent::default();
        for lamp in [false, true] {
            let mut draw = CxDraw::new(&mut cx, &event);
            draw.begin_pass(&pass, Some(1.0));
            list.begin_always(&mut draw);
            let _ = set.ready(&mut draw);
            // The unit recorder compiles shader layouts without a HAL queue.
            assert!(set.masked.as_ref().unwrap().depth.draw_vars.draw_shader_id.is_some());
            set.masks_ready = true;
            let tile = vec4(0.25, 0.25, if lamp { 0.5 } else { -0.5 }, 0.25);
            let scissor = Some([0, 0, 32, 32]);
            set.project(draw.cx, lamp, [Vec4f::default(), Vec4f::default(), Vec4f::default(), tile, Vec4f::default()], scissor);
            for group in [[1, 2], [3, 0]] {
                for index in group { set.push(&mut draw, id, index); }
                set.flush(&mut draw);
            }
            set.push_mask(&mut draw, id, 2, &leaf, false);
            set.push_mask(&mut draw, id, 0, &leaf, false);
            set.push_mask(&mut draw, id, 1, &dark, false);
            set.push_mask(&mut draw, id, 3, &other, false);
            if !lamp { set.push_mask(&mut draw, id, 0, &other, true); }
            set.flush(&mut draw);
            list.end(&mut draw);
            draw.end_pass(&pass);
            let items = &draw.draw_lists[list.id()].draw_items;
            assert_eq!(items.len(), if lamp { 5 } else { 6 });
            assert_eq!(items[2].instance_ranges, [0..1, 2..3]);
            for i in 2..items.len() {
                let item = &items[i];
                let mask = if i == 2 { &leaf } else if i == 3 { &dark } else { &other };
                assert_eq!(item.retained_instances.as_ref().unwrap().id(), rows.id());
                let call = item.draw_call().unwrap();
                let mapping = &draw.draw_shaders[call.draw_shader_id.index].mapping;
                let slot = mapping.textures.iter().position(|t| t.id == live_id!(tex)).unwrap();
                assert_eq!(call.texture_slots[slot].as_ref().unwrap().texture_id(), mask.texture.texture_id());
                let scalar = |name| call.dyn_uniforms[mapping.dyn_uniforms.find(name).unwrap().offset];
                let at = mapping.dyn_uniforms.find(live_id!(mask_ctl)).unwrap().offset;
                assert_eq!(&call.dyn_uniforms[at..at + 4], &mask.ctl());
                assert_eq!(call.options.scissor, scissor);
                assert_eq!(scalar(live_id!(shadow_card)), if i == 5 { 1.0 } else { 0.0 });
                assert_eq!(scalar(live_id!(lamp_face)), if lamp { 1.0 } else { 0.0 });
            }
            let fixed = &draw.draw_lists[items[0].sub_list().unwrap()].draw_items[0];
            assert_eq!(fixed.retained_instances.as_ref().unwrap().id(), rows.id());
            assert_eq!(fixed.instance_ranges, [1..3]);
            let call = fixed.draw_call().unwrap();
            assert_eq!(call.options.scissor, scissor);
            let uniforms = &draw.draw_shaders[call.draw_shader_id.index].mapping.dyn_uniforms;
            let at = uniforms.find(live_id!(view_tile)).unwrap().offset;
            assert_eq!(call.dyn_uniforms[at + 2], tile.z);
            let scattered = &items[1];
            assert_eq!(scattered.retained_instances.as_ref().unwrap().id(), rows.id());
            assert_eq!(scattered.instance_ranges, [0..1, 3..4]);
        }
    }
}
