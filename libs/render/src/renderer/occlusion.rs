//! What stands in front this frame: the walls of the placed static models
//! ([`prepared::occluders`]) and a streamed world's solid boxes, in one
//! coarse depth raster (stream.rs) that every static lane tests its bounds
//! against. The picture is the same without it. CPU only, so it serves
//! every backend.

use super::*;
use crate::stream::{OcclusionRaster, ScreenQuad};

/// Faces drawn per frame, the largest on screen first. Fewer only ever hide
/// less.
pub(super) const OCCLUDERS: usize = 320;
/// The least a face must fill of the view (steradians, seen flat on) to be
/// drawn: about a hundred raster pixels at 60 degrees.
const LEAST_SEEN: f32 = 0.005;

/// A model's face where a copy of it stands.
struct WallFace {
    corners: [Vec3f; 4],
    /// The drawn side's normal, as long as the face is large.
    normal: Vec3f,
    min: Vec3f,
    max: Vec3f,
    /// Into `Occlusion::faces`, as [`prepared::occluders::OccluderFace::across`].
    across: [(u32, u8); 4],
    layer: u16,
}

/// One copy's run of `Occlusion::faces`.
struct WallCopy {
    slot: u32,
    model: u32,
    faces: std::ops::Range<u32>,
}

#[derive(Default)]
pub(super) struct Occlusion {
    pub(super) raster: OcclusionRaster,
    faces: Vec<WallFace>,
    copies: Vec<WallCopy>,
    /// This frame's choice: (how large it is seen, face).
    chosen: Vec<(f32, u32)>,
    screen: Vec<Option<ScreenQuad>>,
    /// The chosen faces' places in `screen`, by face; `u32::MAX` elsewhere.
    place: Vec<u32>,
}

impl Occlusion {
    pub(super) fn clear(&mut self) {
        self.faces.clear();
        self.copies.clear();
    }

    /// Take the walls of every still copy.
    pub(super) fn rebuild(&mut self, models: &[(String, LoadedModel)], instances: super::realm::CopyView<'_>) {
        self.clear();
        let walls: std::collections::HashMap<&str, usize> = models.iter().enumerate()
            .filter(|(_, (_, m))| !m.occluders.faces.is_empty()).map(|(at, (name, _))| (name.as_str(), at)).collect();
        if walls.is_empty() { return; }
        for (slot, copy) in instances.live().filter(|(_, copy)| !copy.dynamic) {
            if let Some(&at) = walls.get(copy.model.as_str()) { self.place(slot, at, &models[at].1, copy); }
        }
    }

    /// Take the walls of the still copy in `slot`. The model draws at one
    /// level only: a coarser one has other faces.
    fn place(&mut self, slot: usize, at: usize, model: &LoadedModel, copy: &ModelInstance) {
        let walls = &model.occluders;
        if walls.faces.is_empty() || !model.lods.is_empty() || model.stand_in.is_some() || model.morph.is_some() || model.sways() || copy.depth_order < 0.0 { return; }
        let traced: Vec<bool> = walls.layers.iter().map(|wall| std::iter::once(&model.material).chain(model.extra_draws.iter().map(|l| &l.4))
            .any(|m| m.name == wall.name && m.traced_required.is_some())).collect();
        let t = &copy.transform.v;
        let mirrored = Vec3f::cross(vec3f(t[0], t[1], t[2]), vec3f(t[4], t[5], t[6])).dot(vec3f(t[8], t[9], t[10])) < 0.0;
        let start = self.faces.len();
        // A seam holds between two faces that are both kept.
        let mut kept = vec![u32::MAX; walls.faces.len()];
        for (i, face) in walls.faces.iter().enumerate() {
            if traced[face.layer as usize] { continue; }
            let corners = face.corners.map(|c| copy.transform.transform_vec4(c.to_vec4()).to_vec3f());
            let (a, b) = (corners[1] - corners[0], corners[3] - corners[0]);
            // Metres: what is thinner hides a thing or two at arm's length.
            if !(a.length().min(b.length()) >= 1.0) { continue; }
            kept[i] = self.faces.len() as u32;
            let normal = Vec3f::cross(a, b);
            self.faces.push(WallFace {
                corners, normal: if mirrored { normal * -1.0 } else { normal },
                min: corners.iter().copied().reduce(Vec3f::min_componentwise).unwrap(),
                max: corners.iter().copied().reduce(Vec3f::max_componentwise).unwrap(),
                across: face.across, layer: face.layer,
            });
        }
        if self.faces.len() == start { return; }
        for face in &mut self.faces[start..] {
            for (other, _) in &mut face.across {
                if *other != u32::MAX { *other = kept[*other as usize]; }
            }
        }
        self.copies.push(WallCopy { slot: slot as u32, model: at as u32, faces: start as u32..self.faces.len() as u32 });
    }

    /// Rasterize the largest walls in view, `boxes` beside them.
    fn draw(&mut self, view: &Frustum, eye: Vec3f, fade: Option<(Vec3f, f32)>,
        mut solid: impl FnMut(&WallCopy, u16) -> bool, boxes: &[(f32, Vec3f, Vec3f)],
    ) {
        self.chosen.clear();
        for copy in &self.copies {
            let mut held: Option<(u16, bool)> = None;
            for i in copy.faces.clone() {
                let face = &self.faces[i as usize];
                let to_eye = eye - face.corners[0];
                // Seen from its drawn side, as large as `solid angle` says
                // at its nearest point.
                let facing = face.normal.dot(to_eye);
                if facing <= 0.0 { continue; }
                let near = vec3f(eye.x.clamp(face.min.x, face.max.x), eye.y.clamp(face.min.y, face.max.y), eye.z.clamp(face.min.z, face.max.z));
                let d2 = (eye - near).length_squared().max(1.0);
                // facing / |to_eye| is the area seen; no root until it is worth one.
                let seen = facing / (to_eye.length().max(1.0) * d2);
                if seen < LEAST_SEEN || !view.intersects_aabb(face.min, face.max) { continue; }
                // A wall the follow camera sees through hides nothing.
                if fade.is_some_and(|(focus, reach)| segment_meets(eye, focus, face.min - Vec3f::all(reach), face.max + Vec3f::all(reach))) { continue; }
                let draws = match held {
                    Some((layer, draws)) if layer == face.layer => draws,
                    _ => {
                        let draws = solid(copy, face.layer);
                        held = Some((face.layer, draws));
                        draws
                    }
                };
                if draws { self.chosen.push((seen, i)); }
            }
        }
        if self.chosen.len() > OCCLUDERS {
            self.chosen.select_nth_unstable_by(OCCLUDERS, |a, b| b.0.total_cmp(&a.0));
            self.chosen.truncate(OCCLUDERS);
        }
        self.screen.clear();
        self.place.resize(self.faces.len(), u32::MAX);
        for (at, &(_, i)) in self.chosen.iter().enumerate() {
            self.screen.push(self.raster.add_quad(&self.faces[i as usize].corners));
            self.place[i as usize] = at as u32;
        }
        for (at, &(_, i)) in self.chosen.iter().enumerate() {
            let Some(quad) = self.screen[at] else { continue };
            for (k, &(other, edge)) in self.faces[i as usize].across.iter().enumerate() {
                // Each seam once.
                if other == u32::MAX || other < i { continue; }
                let Some(Some(next)) = self.screen.get(self.place[other as usize] as usize) else { continue };
                self.raster.add_seam(&quad, k, next, edge as usize);
            }
        }
        for &(_, i) in &self.chosen { self.place[i as usize] = u32::MAX; }
        for (_, lo, hi) in boxes { self.raster.add_box(*lo, *hi); }
        self.raster.finish();
    }
}

/// Whether the segment from `a` to `b` meets the box.
fn segment_meets(a: Vec3f, b: Vec3f, min: Vec3f, max: Vec3f) -> bool {
    let (mut enter, mut leave) = (0.0f32, 1.0f32);
    for (a, b, lo, hi) in [(a.x, b.x, min.x, max.x), (a.y, b.y, min.y, max.y), (a.z, b.z, min.z, max.z)] {
        let d = b - a;
        if d.abs() < 1.0e-9 {
            if a < lo || a > hi { return false; }
            continue;
        }
        let (s, e) = ((lo - a) / d, (hi - a) / d);
        (enter, leave) = (enter.max(s.min(e)), leave.min(s.max(e)));
    }
    enter <= leave
}

impl Renderer {
    /// Draw this view's occluders. `clip` is `None` where the CPU does not
    /// know the camera (XR), and then nothing is hidden.
    pub(super) fn prepare_occlusion(&mut self, cx: &Cx, clip: Option<&Mat4f>, eye: Vec3f, stats: &mut RenderStats) {
        let mut occlusion = std::mem::take(&mut self.placed_blocks.occlusion);
        let started = Cx::monotonic_now();
        // A host that cuts the models open, or moves parts of one by a
        // table, shows what their walls would hide.
        let whole = self.clip_plane.is_none() && self.host_box.is_none() && self.element_lookup.is_none() && self.element_reach.is_none();
        occlusion.raster.begin(clip.unwrap_or(&Mat4f::identity()), eye);
        if let Some(clip) = clip.filter(|_| whole) {
            let fade = self.occluder.focus().map(|focus| (focus, variants::occluder_fade_reach(eye, focus)));
            let boxes = self.stream.as_mut().map(|st| st.solid_boxes(eye)).unwrap_or_default();
            occlusion.draw(&Frustum::from_clip_matrix(clip), eye, fade, |copy, layer| {
                // Its paint may have changed since the scene was sorted.
                let Some(inst) = self.placed_models.get(copy.slot as usize) else { return false };
                if inst.dynamic || inst.tint.w < 1.0 || inst.color_adjust.w > 0.5 { return false; }
                let model = &self.static_models[copy.model as usize].1;
                let wall = &model.occluders.layers[layer as usize];
                if wall.pbr_only && !(self.pbr_materials_enabled && self.pbr_ready && model.wants_pbr) { return false; }
                inst.material_of(&wall.name).and_then(|m| self.custom_draws.get(&m.name)).is_none_or(|m| m.bounds_pad == 0.0 && m.cuts_no_pixel(cx))
            }, &boxes);
            if let Some(st) = &mut self.stream { st.keep_boxes(boxes); }
        }
        stats.occluders = occlusion.raster.occluders as u64;
        stats.occlusion_us = ((Cx::monotonic_now() - started) * 1e6) as u64;
        self.placed_blocks.occlusion = occlusion;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rectangles from (corner, side, side), drawn on the side `a x b` points to.
    fn sheets(quads: &[[Vec3f; 3]]) -> crate::model::StaticModel {
        let mut model = prepared::terrain_fixture();
        model.pbr.surface = None;
        (model.vertices, model.indices) = (Vec::new(), Vec::new());
        for (n, [o, a, b]) in quads.iter().enumerate() {
            for p in [*o, *o + *a, *o + *a + *b, *o + *b] { model.vertices.extend([p.x, p.y, p.z, 0.0, 0.0, 0.0, 0.0]); }
            model.indices.extend([0, 1, 2, 0, 2, 3].map(|i| i + n as u32 * 4));
        }
        let points = || model.vertices.chunks_exact(crate::model::MODEL_VERTEX_FLOATS).map(|v| vec3f(v[0], v[1], v[2]));
        model.min = points().reduce(Vec3f::min_componentwise).unwrap();
        model.max = points().reduce(Vec3f::max_componentwise).unwrap();
        model.parts = vec![(model.min, model.max)];
        model
    }

    const X: Vec3f = Vec3f { x: 1.0, y: 0.0, z: 0.0 };
    const Y: Vec3f = Vec3f { x: 0.0, y: 1.0, z: 0.0 };

    /// A 12 m wall in the plane z = 0 seen from 10 m, and crates about it.
    fn scene(cx: &mut Cx) -> Renderer {
        let mut r = Renderer::default();
        let wall = sheets(&[[vec3f(-6.0, -6.0, 0.0), X * 12.0, Y * 12.0]]);
        let crate_ = sheets(&[[vec3f(-0.4, -0.4, 0.0), X * 0.8, Y * 0.8], [vec3f(-0.4, -0.4, -0.8), X * 0.8, Y * 0.8]]);
        for (name, model) in [("wall", wall), ("crate", crate_)] {
            let uploaded = r.upload_static_preview(cx, PreparedStaticPreview::prepare(model).unwrap());
            r.install_uploaded_static(name, uploaded);
        }
        let at = [("wall", 0.0, 0.0), ("crate", 0.0, -5.0), ("crate", 9.2, -5.0), ("crate", 0.0, 3.0), ("crate", 0.0, 10.4), ("crate", -4.0, -9.0)];
        r.set_models(at.iter().map(|&(model, x, z)| {
            let mut copy = ModelInstance::on_body_authored(model.into(), 1.0, Vec3f::default(), &Mat4f::identity());
            copy.dynamic = false;
            copy.transform = Mat4f::translation(vec3f(x, 0.0, z));
            copy
        }).collect());
        r
    }

    /// The copies the model lanes draw, in list order.
    fn drawn(cx: &mut Cx, r: &mut Renderer, known: bool) -> Vec<usize> {
        let eye = vec3f(0.0, 0.0, 10.0);
        let clip = Mat4f::mul(&Mat4f::perspective(90.0, 1.0, 0.1, 100.0), &Mat4f::look_at(eye, Vec3f::default(), Y));
        r.placed_blocks.refresh(&r.static_models, &r.placed_models, r.placed_scene_signature);
        let mut stats = RenderStats::default();
        r.prepare_occlusion(cx, known.then_some(&clip), eye, &mut stats);
        let mut order = draw_models::ModelOrder::default();
        order.visible(r, eye, &Frustum::from_clip_matrix(&clip))
    }

    #[test]
    fn a_placed_wall_hides_the_copies_wholly_behind_it() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = scene(&mut cx);
        // Hidden: 1 and 5. Peeking out, in front, and round the eye: drawn.
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 2, 3, 4]);
        let all = [0, 1, 2, 3, 4, 5];
        assert_eq!(drawn(&mut cx, &mut r, false), all, "a camera the CPU does not know");
        r.set_occluder_focus(Some(vec3f(0.0, 0.0, -5.0)));
        assert_eq!(drawn(&mut cx, &mut r, true), all, "the follow camera sees through the wall");
        r.set_occluder_focus(None);
        r.clip_plane = Some([0.0, 0.0, 1.0, 0.0]);
        assert_eq!(drawn(&mut cx, &mut r, true), all, "a section plane opens the wall");
        r.clip_plane = None;
        r.rebuild_models(|copies| copies[1].depth_order = 100.0);
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 2, 3, 4], "drawn a tenth nearer than it stands, still behind");
        r.rebuild_models(|copies| copies[1].depth_order = 400.0);
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 1, 2, 3, 4], "drawn in front of the wall");
        r.rebuild_models(|copies| copies[0].tint.w = 0.5);
        assert_eq!(drawn(&mut cx, &mut r, true), all, "a wall drawn through a screen door");
        r.rebuild_models(|copies| { copies[0].tint.w = 1.0; copies[1].depth_order = 0.0; });
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 2, 3, 4]);
        // Low alpha in an opaque wall's texture: only the diffuse lane cuts it.
        std::sync::Arc::make_mut(&mut r.static_models[0].1.occluders).layers[0].pbr_only = true;
        assert_eq!(drawn(&mut cx, &mut r, true), all, "a wall the diffuse lane draws with holes");
        (r.pbr_materials_enabled, r.pbr_ready, r.static_models[0].1.wants_pbr) = (true, true, true);
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 2, 3, 4]);
        r.retire_placed_copy(0);
        assert_eq!(drawn(&mut cx, &mut r, true), all[1..], "a wall that is gone");
    }

    #[test]
    fn a_wall_seen_from_behind_hides_nothing() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut r = scene(&mut cx);
        r.rebuild_models(|copies| copies[0].transform = Mat4f::nonuniform_scaled_translation(vec3f(-1.0, 1.0, -1.0), Vec3f::default()));
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 1, 2, 3, 4, 5]);
        // Mirrored once more it shows its front again.
        r.rebuild_models(|copies| copies[0].transform = Mat4f::nonuniform_scaled_translation(vec3f(-1.0, 1.0, 1.0), Vec3f::default()));
        assert_eq!(drawn(&mut cx, &mut r, true), [0, 2, 3, 4]);
    }
}
