//! Reuse an unchanged sun grid in place. A mover can only replace depth in
//! the cells its projection touches. Clear those cells to far and replay the
//! static casters reaching them before adding this frame's movers. Replaying
//! an unchanged caster outside the clear is harmless under the depth test.

use super::{GpuBakeMesh, CSM_CASCADES};
use crate::shadow_csm::{cascade_bounds, CsmCascade};
use makepad_draw::*;
use std::collections::HashMap;

/// One bit per 1/16 of a row, in increasing light-space X and Y. The
/// granularity only trades clear draws against repeated static work.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Footprint([u16; 16]);

impl Footprint {
    pub const FULL: Self = Self([u16::MAX; 16]);

    pub fn empty(&self) -> bool { *self == Self::default() }

    fn span(c: &CsmCascade, min: Vec3f, max: Vec3f, res: usize) -> (std::ops::RangeInclusive<usize>, u16) {
        let (a, b) = cascade_bounds(c, min, max);
        if !a.is_finite() || !b.is_finite() { return (0..=15, u16::MAX); }
        // A texel on either side covers rasterizer rounding at cell seams.
        let pad = 2.0 / res as f32;
        let cell = |n: f32| ((n + 1.0) * 8.0).clamp(0.0, 15.0) as usize;
        let lo = cell(a.x - pad);
        let hi = cell(b.x + pad);
        (cell(a.y - pad)..=cell(b.y + pad), (u16::MAX << lo) & (u16::MAX >> (15 - hi)))
    }

    pub fn mark(&mut self, c: &CsmCascade, min: Vec3f, max: Vec3f, res: usize) {
        let (rows, bits) = Self::span(c, min, max, res);
        for y in rows { self.0[y] |= bits; }
    }

    pub fn touches(&self, c: &CsmCascade, min: Vec3f, max: Vec3f, res: usize) -> bool {
        let (mut rows, bits) = Self::span(c, min, max, res);
        rows.any(|y| self.0[y] & bits != 0)
    }

    /// Clear adjacent cells with a single quad. The tile and cell edges
    /// are exact binary fractions, including at non-power-of-two resolutions.
    pub fn clear_quads(&self, tile: Vec4f, mut emit: impl FnMut(Vec4f)) {
        let mut y = 0;
        while y < self.0.len() {
            let mut row = self.0[y];
            let mut end = y + 1;
            while end < self.0.len() && self.0[end] == row { end += 1; }
            while row != 0 {
                let x = row.trailing_zeros();
                let width = (row >> x).trailing_ones();
                row &= !((u16::MAX >> (16 - width)) << x);
                emit(vec4(
                    tile.x * width as f32 / 16.0,
                    tile.y * (end - y) as f32 / 16.0,
                    tile.z + tile.x * ((2 * x + width) as f32 / 16.0 - 1.0),
                    tile.w + tile.y * ((y + end) as f32 / 16.0 - 1.0),
                ));
            }
            y = end;
        }
    }
}

pub(super) type Coverage = [Footprint; CSM_CASCADES];

/// Receipts for an atlas updated in place. A later successful tile write
/// cannot prove an earlier write to another tile survived a partial frame.
#[derive(Default)]
pub(crate) struct ShadowPaint {
    pub repaint: u64,
    first_frame: u64,
}

impl ShadowPaint {
    /// Both backends advance the repaint counter after the Draw event.
    /// The current serial can still belong to the previous recording.
    pub fn next_repaint(cx: &Cx) -> u64 { cx.repaint_id() + 1 }

    pub fn new(repaint: u64, submitted: u64) -> Self {
        Self { repaint, first_frame: submitted.saturating_add(1) }
    }

    pub fn intact(&self, cx: &Cx, pass: DrawPassId) -> bool {
        self.check(cx.passes[pass].painted_serial, |first, last| cx.frames_partial(first, last))
    }

    fn check(&self, painted: u64, partial: impl FnOnce(u64, u64) -> bool) -> bool {
        // The rolling log retains partial events. Include even the newest
        // event while the completed prefix is still catching up.
        painted >= self.repaint && !partial(self.first_frame, u64::MAX)
    }
}

/// A recording can be replaced before painting, or paint with draws
/// missing. Keep its writes in the repair set until a later recording
/// covering them has completed whole. Two accumulators suffice regardless
/// of how many frames the GPU has in flight.
#[derive(Default)]
pub(super) struct GridHistory {
    previous: Coverage,
    pub current: Coverage,
    pub since: u64,
    pub paint: ShadowPaint,
}

impl GridHistory {
    pub fn new(repaint: u64, submitted: u64) -> Self {
        Self { since: repaint, paint: ShadowPaint::new(repaint, submitted), ..Self::default() }
    }

    pub fn repair(&mut self, repaint: u64, landed: bool) -> Coverage {
        self.paint.repaint = repaint;
        if landed {
            self.previous = std::mem::take(&mut self.current);
            self.since = repaint;
        }
        let mut repair = self.previous;
        for (tile, writes) in repair.iter_mut().zip(&self.current) {
            for (row, bits) in tile.0.iter_mut().zip(&writes.0) { *row |= bits; }
        }
        repair
    }
}

/// Record the inputs of a whole grid after culling and LOD selection.
/// Off-screen textures can stay queued for upload until their first draw.
/// A partial repair preserves the dependencies of the untouched cells.
#[derive(Default)]
pub(super) struct GridInputs {
    geometry: HashMap<GeometryId, u64>,
    masks: HashMap<TextureId, (Texture, Option<u64>)>,
    animated: bool,
}

impl GridInputs {
    pub fn clear(&mut self) {
        self.geometry.clear();
        self.masks.clear();
        self.animated = false;
    }

    pub fn geometry(&mut self, cx: &Cx, id: GeometryId) {
        self.geometry.entry(id).or_insert_with(|| cx.geometries[id].data_generation);
    }

    pub fn record(&mut self, cx: &Cx, m: &GpuBakeMesh) {
        self.geometry(cx, m.geometry);
        let texture = if let Some(mat) = &m.material {
            self.animated |= cx.draw_shaders[mat.shader.index].mapping.uses_time;
            &mat.texture
        } else if let Some(mask) = &m.cutout {
            &mask.texture
        } else { return };
        self.masks.entry(texture.texture_id()).or_insert_with(|| (texture.clone(), texture.uploaded_texel_generation(cx)));
    }

    pub fn unchanged(&self, cx: &Cx) -> bool {
        !self.animated
            && self.geometry.iter().all(|(&id, &generation)| cx.geometries[id].data_generation == generation)
            && self.masks.values().all(|(texture, last)| last.is_some() && texture.uploaded_texel_generation(cx) == *last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{CasterSlice, GpuLightmapBaker, GpuLightmapMode, GpuLmMover, ShadowMask};
    use crate::shadow_csm::{csm_tile_clip, CsmFrame};

    fn tile() -> CsmCascade {
        CsmCascade {
            rx: vec4(1.0, 0.0, 0.0, 0.0),
            ry: vec4(0.0, 1.0, 0.0, 0.0),
            rz: vec4(0.0, 0.0, 1.0, 0.5),
            ..Default::default()
        }
    }

    #[test]
    fn sparse_clears_cover_only_marked_cells_and_stay_inside_the_tile() {
        let mut area = Footprint::default();
        area.mark(&tile(), vec3f(-1.2, -0.5, 0.0), vec3f(-0.75, 0.9, 0.0), 1536);
        area.mark(&tile(), vec3f(0.61, -0.9, 0.0), vec3f(0.85, 0.8, 0.0), 1536);
        assert!(area.touches(&tile(), vec3f(-0.75, 0.0, 0.0), vec3f(-0.74, 0.01, 0.0), 1536));
        assert!(!area.touches(&tile(), Vec3f::default(), Vec3f::default(), 1536));
        for i in 0..CSM_CASCADES {
            let tile = csm_tile_clip(i);
            let mut quads = Vec::new();
            Footprint::FULL.clear_quads(tile, |q| quads.push(q));
            assert_eq!(quads, [tile]);
            quads.clear();
            area.clear_quads(tile, |q| quads.push(q));
            for q in &quads {
                assert!((q.z - tile.z).abs() + q.x <= tile.x && (q.w - tile.w).abs() + q.y <= tile.y);
            }
            for y in 0..16 {
                for x in 0..16 {
                    let u = tile.z + tile.x * ((x as f32 + 0.5) / 8.0 - 1.0);
                    let v = tile.w + tile.y * ((y as f32 + 0.5) / 8.0 - 1.0);
                    let hits = quads.iter().filter(|q| (q.z - u).abs() < q.x && (q.w - v).abs() < q.y).count();
                    assert_eq!(hits, usize::from(area.0[y] & (1 << x) != 0));
                }
            }
        }
    }

    #[test]
    fn a_partial_tile_write_invalidates_the_atlas_until_a_full_rebuild() {
        let mut paint = ShadowPaint::new(8, 40);
        let seen = |frame| move |first, last| (first..=last).contains(&frame);
        assert!(paint.check(8, seen(40)), "a partial before the clear is irrelevant");
        paint.repaint = 9;
        assert!(!paint.check(9, seen(41)), "a later tile paint cannot hide an earlier miss");
        assert!(!paint.check(9, seen(402)), "a later retained miss still forces a redraw");
        assert!(ShadowPaint::new(10, 402).check(10, seen(402)));
    }

    #[test]
    fn retire_mover_coverage_only_after_a_whole_repair_lands() {
        let mut trail = GridHistory::new(1, 0);
        trail.current[0].0[0] = 1;
        assert_eq!(trail.repair(2, true)[0].0[0], 1);
        trail.current[0].0[0] |= 2;
        assert_eq!(trail.repair(3, false)[0].0[0], 3);
        trail.current[0].0[0] |= 4;
        assert_eq!(trail.repair(4, false)[0].0[0], 7);
        assert_eq!(trail.since, 2);
        assert_eq!(trail.repair(5, true)[0].0[0], 6);
        assert_eq!(trail.since, 5);
        assert_eq!(trail.repair(6, false)[0].0[0], 6);
        assert!(trail.repair(7, true).iter().all(Footprint::empty));
    }

    #[test]
    fn a_moving_caster_restores_only_statics_reaching_its_old_shadow() {
        let mut cx = crate::renderer::variants::tests::shader_cx();
        let mut baker = GpuLightmapBaker::default();
        baker.set_mode(GpuLightmapMode::Realtime);
        baker.sync_csm_targets(&mut cx);
        assert!(baker.ensure_draws(&mut cx));
        let mesh = Geometry::new(&mut cx);
        let casters = [-0.6, 0.6].map(|x| GpuBakeMesh {
            geometry: mesh.geometry_id(), transform: Mat4f::translation(vec3f(x, 0.0, 0.0)),
            min: vec3f(x - 0.05, -0.05, -0.05), max: vec3f(x + 0.05, 0.05, 0.05),
            material: None, cutout: None, msdf: None, band: Default::default(),
        });
        let statics = [CasterSlice { casters: &casters, blocks: &[] }];
        mesh.update(&mut cx, vec![0, 1, 2], vec![0.0; 3 * crate::skin::SKIN_VERTEX_FLOATS]);
        let frame = CsmFrame { cascades: [tile(); CSM_CASCADES], ..Default::default() };
        let parent = DrawPass::new(&mut cx);
        let record = |cx: &mut Cx, baker: &mut GpuLightmapBaker, statics: &[CasterSlice], x, repair| {
            let mover = GpuLmMover {
                geometry: mesh.geometry_id(), transform: Mat4f::translation(vec3f(x, 0.0, 0.0)),
                min: Vec3f::all(-0.05), max: Vec3f::all(0.05), material: None, cutout: None, skin: None, morph: None,
            };
            baker.csm_mover_bounds.clear();
            baker.csm_mover_bounds.push(crate::lightmap::world_bounds(&mover.transform, (mover.min, mover.max)));
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            draw.begin_pass(&parent, Some(1.0));
            assert_eq!(baker.encode_cascades(&mut draw, statics, &[mover], &frame, repair, false), (1, false));
            draw.end_pass(&parent);
            baker.csm_draws()
        };
        baker.csm_history = Some(GridHistory::new(1, 0));
        assert_eq!(record(&mut cx, &mut baker, &statics, -0.6, None), 3);
        let repair = baker.csm_history.as_mut().unwrap().repair(2, true);
        assert_eq!(record(&mut cx, &mut baker, &statics, 0.6, Some(repair)), 2, "one restored static and the new mover");
        let pass = baker.csm_pool[0].pass.draw_pass_id();
        assert!(matches!(cx.passes[pass].clear_depth, DrawPassClearDepth::InitWith(d) if d == 1.0));
        assert_eq!(record(&mut cx, &mut baker, &statics, 0.6, Some([Footprint::FULL; CSM_CASCADES])), 3);
        assert!(matches!(cx.passes[pass].clear_depth, DrawPassClearDepth::ClearWith(d) if d == 1.0));
        assert!(baker.csm_inputs.unchanged(&cx));
        mesh.update(&mut cx, vec![0, 1, 2], vec![1.0; 3 * crate::skin::SKIN_VERTEX_FLOATS]);
        assert!(!baker.csm_inputs.unchanged(&cx), "an in-place geometry edit invalidates depth");
        baker.csm_casters_changed();
        assert!(baker.csm_history.is_none() && baker.csm_inputs.geometry.is_empty());

        let mut masked = casters[1].clone();
        masked.cutout = Some(ShadowMask {
            texture: Texture::new_with_format(&mut cx, TextureFormat::VecBGRAu8_32 {
                width: 1, height: 1, data: Some(vec![0xffff_ffff]), updated: TextureUpdated::Full,
            }),
            cutoff: 0.5, factor: 1.0, tex_alpha: 1.0, vertex_alpha: 0.0,
        });
        baker.csm_history = Some(GridHistory::new(1, 0));
        for visible in [false, true, false] {
            masked.min.x = if visible { 0.55 } else { 1.55 };
            masked.max.x = masked.min.x + 0.1;
            let with_mask = [statics[0], CasterSlice { casters: std::slice::from_ref(&masked), blocks: &[] }];
            assert_eq!(record(&mut cx, &mut baker, &with_mask, -0.6, None), 3 + usize::from(visible));
            assert_eq!(baker.csm_inputs.unchanged(&cx), !visible, "only projected masks need a complete upload");
            assert_eq!(record(&mut cx, &mut baker, &with_mask, -0.6, Some([Footprint::default(); CSM_CASCADES])), 1);
            assert_eq!(baker.csm_inputs.unchanged(&cx), !visible, "repair keeps the full grid's dependencies");
        }
    }
}
