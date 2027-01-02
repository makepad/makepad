//! Screen motion of what moves by itself, for the temporal resolve (taa.rs), the reflections
//! (ssr.rs) and the screen occlusion of the frame after (cortao).
//!
//! Everything fixed in the world gets its motion from depth and the two
//! cameras for free. This pass draws only what does not: placed copies that
//! follow a body and their animated or driven parts, skinned characters, and
//! the world's moving primitives, each with its transform (or joint palette)
//! of this frame and the last. A fragment is kept where its depth equals the
//! scene's, so cut-outs, blended layers and hidden surfaces take care of
//! themselves, and no material shader carries another output.
//!
//! The targets hold the previous minus the current uv, unjittered, and
//! [`OBJECT_MOTION_NONE`] where nothing moved. The resolve reads the last
//! frame's too: what a mover covered then and has left is no history. So an
//! object that comes to rest is drawn one frame longer, as
//! [`OBJECT_MOTION_RESTS`]: it has not left.
//!
//! Cost: one draw per moving mesh in view (copies of one mesh share it) and
//! the pixels they cover; nothing moving, no pass. Vertex-displaced surfaces
//! (wind, custom vertex hooks) and blend shapes do not match the scene's depth
//! here and keep the reprojection from depth.

use super::*;
use super::frame_util::Frustum;
use crate::cortao::CortaoMovers;
use crate::taa::{TaaMotionViews, TaaView, OBJECT_MOTION_NONE, OBJECT_MOTION_RESTS};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.widgets.*
    use mod.geom

    mod.draw.ObjectMotion = {
        alpha_blend: false
        cull_mode: @None
        color_format: @Rgf16
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        depth_tex: texture_2d(float)
        // The jittered current camera and the unjittered previous one, each
        // from positions relative to its own render origin.
        u_now: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_before: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        // xy = the current jitter in uv, zw = depth d to view depth w / (d + z).
        u_view: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        v_now: varying(vec3f)
        v_before: varying(vec3f)
        v_rests: varying(float)

        place: fn(now: vec3, before: vec3) -> vec4 {
            let clip = self.u_now * (self.transform * vec4(now, 1.0))
            let last = self.u_before * (self.previous * vec4(before, 1.0))
            self.v_now = vec3(clip.x, clip.y, clip.w)
            self.v_before = vec3(last.x, last.y, last.w)
            return clip
        }
        screen: fn(p: vec3) -> vec2 {
            return vec2(p.x / p.z * 0.5 + 0.5, 0.5 - p.y / p.z * 0.5)
        }
        fragment: fn() {
            let at = self.screen(self.v_now)
            let d = self.depth_tex.sample_nearest(at).x
            let w = self.u_view.w / (d + self.u_view.z)
            if abs(w - self.v_now.z) > 0.02 + 0.005 * self.v_now.z || self.v_before.z <= 0.0001 { discard() }
            var motion = self.screen(self.v_before) - (at - self.u_view.xy)
            if self.v_rests > 0.5 { motion = vec2(#(OBJECT_MOTION_RESTS), 0.0) }
            self.fb0 = vec4(motion.x, motion.y, 0.0, 1.0)
        }
    }

    mod.draw.DrawObjectMotion = mod.std.set_type_default() do #(DrawObjectMotion::script_shader(vm)){
        ..mod.draw.ObjectMotion
        geom: vertex_buffer(geom.GameMeshVertexAo, geom.GameMeshAoGeom)
        vertex: fn() {
            let p = vec3(self.geom.px, self.geom.py, self.geom.pz)
            self.v_rests = self.rests
            self.vertex_pos = self.place(p, p)
        }
    }

    // The rest mesh through both frames' palettes, blended as
    // DrawSceneSkinnedGpu does. skin_a = this and the last frame's first
    // palette texel.
    mod.draw.DrawObjectMotionSkinned = mod.std.set_type_default() do #(DrawObjectMotionSkinned::script_shader(vm)){
        ..mod.draw.ObjectMotion
        geom: vertex_buffer(geom.GameMeshVertexSkin, geom.GameMeshSkinGeom)
        joints_now: texture_2d(float)
        joints_before: texture_2d(float)
        row_now: fn(t: float) -> vec4f {
            let dim = self.joints_now.size()
            let y = floor(t / dim.x)
            return self.joints_now.sample_nearest(vec2((t - y * dim.x + 0.5) / dim.x, (y + 0.5) / dim.y), 0.0)
        }
        row_before: fn(t: float) -> vec4f {
            let dim = self.joints_before.size()
            let y = floor(t / dim.x)
            return self.joints_before.sample_nearest(vec2((t - y * dim.x + 0.5) / dim.x, (y + 0.5) / dim.y), 0.0)
        }
        vertex: fn() {
            let rest = vec4(self.geom.px, self.geom.py, self.geom.pz, 1.0)
            let joints = floor(unpack4u8(self.geom.joints) * 255.0 + vec4(0.5, 0.5, 0.5, 0.5)) * 3.0
            let weights = unpack4u8(self.geom.weights)
            var now = vec3(0.0, 0.0, 0.0)
            var before = vec3(0.0, 0.0, 0.0)
            for i in 0..4 {
                var joint = joints.x
                var weight = weights.x
                if i == 1 { joint = joints.y weight = weights.y }
                if i == 2 { joint = joints.z weight = weights.z }
                if i == 3 { joint = joints.w weight = weights.w }
                if weight > 0.0 {
                    let a = self.skin_a.x + joint
                    let b = self.skin_a.y + joint
                    now = now + vec3(dot(self.row_now(a), rest), dot(self.row_now(a + 1.0), rest), dot(self.row_now(a + 2.0), rest)) * weight
                    before = before + vec3(dot(self.row_before(b), rest), dot(self.row_before(b + 1.0), rest), dot(self.row_before(b + 2.0), rest)) * weight
                }
            }
            self.v_rests = 0.0
            self.vertex_pos = self.place(now, before)
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawObjectMotion {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live]
    pub previous: Mat4f,
    /// 1 where it moved last frame and does not now.
    #[live(0.0)]
    pub rests: f32,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawObjectMotionSkinned {
    #[deref]
    pub draw_vars: DrawVars,
    #[live]
    pub transform: Mat4f,
    #[live]
    pub previous: Mat4f,
    #[live(vec4(0.0, 0.0, 0.0, 0.0))]
    pub skin_a: Vec4f,
}

/// The furthest one object travels between two frames, in metres: past it the
/// pose belongs to another copy, or the object was put somewhere else.
const MAX_STEP: f32 = 4.0;
/// How far apart in submission order one copy may sit in two frames.
const MATCH_WINDOW: usize = 8;
/// The palette textures' width in texels, a power of two.
const PALETTE_WIDTH: usize = 512;

/// One transform kept for the next frame.
#[derive(Clone, Copy)]
struct Pose {
    transform: Mat4f,
    /// It moved into this pose.
    moved: bool,
}

/// How far a matrix entry changes before the object counts as moving: a body
/// at rest trembles in its last bits, and what no pixel shows is no motion.
const STILL: f32 = 1e-5;

impl Pose {
    /// `transform` after `last`, and the previous transform to draw it with
    /// while it moves and for one frame after.
    fn follow(last: Option<&Pose>, transform: Mat4f) -> (Pose, Option<Mat4f>) {
        let Some(last) = last else { return (Pose { transform, moved: false }, None) };
        let moved = last.transform.v.iter().zip(&transform.v).any(|(a, b)| (a - b).abs() > STILL);
        (Pose { transform, moved }, (moved || last.moved).then_some(if moved { last.transform } else { transform }))
    }
}

fn place_of(m: &Mat4f) -> Vec3f { vec3f(m.v[12], m.v[13], m.v[14]) }

/// A placed copy of a model: its body, then its parts by name.
struct Copy {
    model: u64,
    body: Pose,
    parts: Vec<(u64, Pose)>,
}

/// The copies of one frame, in submission order per model.
#[derive(Default)]
struct Copies {
    all: Vec<Copy>,
    by_model: HashMap<u64, Vec<u32>>,
}

impl Copies {
    fn clear(&mut self) {
        self.all.clear();
        self.by_model.values_mut().for_each(Vec::clear);
    }

    fn push(&mut self, copy: Copy) {
        self.by_model.entry(copy.model).or_default().push(self.all.len() as u32);
        self.all.push(copy);
    }

    /// The copy that was the `ordinal`th of `model`, now at `at`. Hosts
    /// rebuild their lists every frame, so a slot is no identity: copies pair
    /// in order, and by the nearest around it where one came or went.
    fn find(&self, model: u64, ordinal: usize, same_count: bool, at: Vec3f) -> Option<&Copy> {
        let list = self.by_model.get(&model)?;
        let distance = |i: usize| (place_of(&self.all[list[i] as usize].body.transform) - at).length();
        if same_count && ordinal < list.len() && distance(ordinal) <= MAX_STEP {
            return Some(&self.all[list[ordinal] as usize]);
        }
        let near = (ordinal.saturating_sub(MATCH_WINDOW)..list.len().min(ordinal + MATCH_WINDOW + 1))
            .map(|i| (distance(i), i)).min_by(|a, b| a.0.total_cmp(&b.0))?;
        (near.0 <= MAX_STEP).then(|| &self.all[list[near.1] as usize])
    }

    fn count(&self, model: u64) -> usize { self.by_model.get(&model).map_or(0, Vec::len) }
}

/// What a frame keeps for the next.
#[derive(Default)]
struct Poses {
    copies: Copies,
    /// World primitives: an entity's id with 0, a part's with 1.
    bodies: HashMap<(u8, u64), Pose>,
    /// Characters: their pose and first palette texel.
    skins: HashMap<(u64, u64), (Pose, f32)>,
}

struct Mover {
    geometry: GeometryId,
    now: Mat4f,
    before: Mat4f,
    /// First palette texel of this frame and the last.
    skin: Option<[f32; 2]>,
}

struct MotionPass {
    pass: DrawPass,
    list: DrawList,
    rigid: Box<DrawObjectMotion>,
    skinned: Box<DrawObjectMotionSkinned>,
}

/// One renderer's movers (see the module).
#[derive(Default)]
pub(crate) struct ObjectMotion {
    /// The drawing whose poses `poses` holds.
    drawing: Option<u64>,
    poses: Poses,
    last: Poses,
    movers: Vec<Mover>,
    /// This and the last frame's palettes, in turn, with their rows.
    palettes: [Option<(Texture, usize)>; 2],
    palette: usize,
    pass: Option<MotionPass>,
    targets: Option<([Texture; 2], (usize, usize))>,
    target: usize,
    /// Whether the target holds the latest recorded frame's movers.
    recorded: bool,
    /// GPU ms of the pass (a frame or two behind).
    pub(crate) gpu_ms: f64,
}

impl ObjectMotion {
    /// No temporal history to feed: forget every pose and give the targets back.
    pub(crate) fn release(&mut self, cx: &mut Cx) {
        if self.drawing.is_none() && self.targets.is_none() { return; }
        if let Some(pass) = &self.pass { pass.pass.withdraw(cx); }
        *self = Self { pass: self.pass.take(), ..Self::default() };
    }

    /// What moved by itself in the last recorded frame: the one whose depth the screen AO
    /// reads, and after [`Renderer::record_object_motion`] this one.
    pub(super) fn last_movers(&self) -> CortaoMovers {
        match &self.targets {
            Some((targets, _)) if self.recorded => CortaoMovers::Drawn(targets[self.target].clone()),
            _ if self.drawing.is_some() && self.movers.is_empty() => CortaoMovers::None,
            // No temporal resolve follows them, or a cut left it no earlier camera.
            _ => CortaoMovers::Unknown,
        }
    }

    fn follow_body(&mut self, key: (u8, u64), transform: Mat4f, size: Vec3f, geometry: GeometryId, frustum: Option<&Frustum>) {
        let mut transform = transform;
        for j in 0..3 {
            transform.v[j] *= size.x;
            transform.v[4 + j] *= size.y;
            transform.v[8 + j] *= size.z;
        }
        let last = self.last.bodies.get(&key).filter(|p| (place_of(&p.transform) - place_of(&transform)).length() <= MAX_STEP);
        let (pose, before) = Pose::follow(last, transform);
        self.poses.bodies.insert(key, pose);
        let half = vec3f(0.5, 0.5, 0.5);
        if let Some(before) = before.filter(|_| frustum.is_none_or(|f| f.intersects_obb(-half, half, &transform))) {
            self.movers.push(Mover { geometry, now: transform, before, skin: None });
        }
    }

    /// Draw this drawing's movers under `parent`, reading `depth`, the scene's.
    /// The pass, which the scene goes under, or None with nothing to draw.
    fn record(&mut self, cx: &mut Cx2d, depth: &Texture, views: Option<TaaMotionViews>, parent: DrawPassId) -> Option<DrawPassId> {
        let views = views.filter(|v| {
            // Only a perspective depth turns back into a view depth here.
            self.drawing == Some(cx.cx.drawing_id()) && !self.movers.is_empty()
                && v.current.projection.v[11].abs() > 0.5 && v.current.projection.v[14] != 0.0
        });
        let Some(views) = views.filter(|v| self.ensure(cx.cx, v.size)) else {
            self.recorded = false;
            return None;
        };
        let size = dvec2(views.size.0 as f64, views.size.1 as f64);
        let jittered = crate::jittered_projection(views.current.projection, views.jitter, (size.x as f32, size.y as f32));
        let now = Mat4f::mul(&jittered, &views.current.view);
        let before = Mat4f::mul(&views.previous.projection, &views.previous.view);
        let p = &views.current.projection.v;
        let view = [views.jitter.0 / size.x as f32, views.jitter.1 / size.y as f32, p[10], p[14]];
        let next = self.target ^ 1;
        let target = &self.targets.as_ref()?.0[next];
        let motion = self.pass.as_mut()?;
        for dv in [&mut motion.rigid.draw_vars, &mut motion.skinned.draw_vars] {
            dv.ensure_compiled(cx.cx);
            dv.set_texture(0, depth);
            dv.set_uniform(cx.cx, id!(u_now), &now.v);
            dv.set_uniform(cx.cx, id!(u_before), &before.v);
            dv.set_uniform(cx.cx, id!(u_view), &view);
        }
        if let (Some((now, _)), Some((before, _))) = (&self.palettes[self.palette], &self.palettes[self.palette ^ 1]) {
            motion.skinned.draw_vars.set_texture(1, now);
            motion.skinned.draw_vars.set_texture(2, before);
        }
        let none = OBJECT_MOTION_NONE as f32;
        motion.pass.set_pass_parent(cx.cx, parent);
        cx.begin_pass(&motion.pass, Some(1.0));
        motion.pass.set_size(cx.cx, size);
        motion.pass.clear_color_textures(cx.cx);
        motion.pass.set_color_texture(cx.cx, target, DrawPassClearColor::ClearWith(vec4(none, none, 0.0, 1.0)));
        motion.pass.clear_depth_texture(cx.cx);
        motion.list.begin_always(cx);
        // One mesh's copies share a draw.
        self.movers.sort_by_cached_key(|m| {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            m.geometry.hash(&mut hash);
            (m.skin.is_some(), hash.finish())
        });
        let relative = |m: &Mat4f, view: &TaaView| {
            let mut m = *m;
            m.v[12] -= view.origin.x;
            m.v[13] -= view.origin.y;
            m.v[14] -= view.origin.z;
            m
        };
        for mover in &self.movers {
            let (now, before) = (relative(&mover.now, &views.current), relative(&mover.before, &views.previous));
            let dv = match mover.skin {
                Some([a, b]) => {
                    motion.skinned.transform = now;
                    motion.skinned.previous = before;
                    motion.skinned.skin_a = vec4(a, b, 0.0, 0.0);
                    &mut motion.skinned.draw_vars
                }
                None => {
                    motion.rigid.rests = if mover.now == mover.before { 1.0 } else { 0.0 };
                    motion.rigid.transform = now;
                    motion.rigid.previous = before;
                    &mut motion.rigid.draw_vars
                }
            };
            dv.geometry_id = Some(mover.geometry);
            if dv.can_instance() { cx.add_instance(dv); }
        }
        motion.list.end(cx);
        cx.end_pass(&motion.pass);
        if let Some(ms) = motion.pass.gpu_times_ms(cx.cx).last() { self.gpu_ms = ms; }
        self.target = next;
        self.recorded = true;
        Some(motion.pass.draw_pass_id())
    }

    fn ensure(&mut self, cx: &mut Cx, size: (usize, usize)) -> bool {
        if size.0 == 0 || size.1 == 0 { return false; }
        if self.pass.is_none() {
            let Some((rigid, skinned)) = cx.try_with_vm(|vm| (
                Box::new(DrawObjectMotion::script_new_with_default(vm)), Box::new(DrawObjectMotionSkinned::script_new_with_default(vm)),
            )) else { return false };
            let pass = DrawPass::new_with_name(cx, "object motion");
            pass.set_gpu_timing_enabled(cx, std::env::var_os("TMP_POST_TIMING").is_some());
            self.pass = Some(MotionPass { pass, list: DrawList::new(cx), rigid, skinned });
        }
        if self.targets.as_ref().map(|(_, s)| *s) != Some(size) {
            let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderRGf16 {
                size: TextureSize::Fixed { width: size.0, height: size.1 },
                initial: true,
            });
            self.targets = Some(([target(cx), target(cx)], size));
            self.recorded = false;
        }
        true
    }

    /// Pack this frame's palettes into the texture the last frame did not
    /// write. Returns each item's first texel (negative: none).
    fn pack_palettes(&mut self, cx: &mut Cx, items: &[SkinnedDraw]) -> Vec<f32> {
        self.palette ^= 1;
        let joints: usize = items.iter().map(|i| i.palette.len()).sum();
        if joints == 0 { return vec![-1.0; items.len()]; }
        let rows = (joints * crate::skin::PALETTE_TEXELS_PER_JOINT).div_ceil(PALETTE_WIDTH).next_power_of_two();
        let slot = &mut self.palettes[self.palette];
        if slot.as_ref().is_none_or(|(_, have)| *have < rows) {
            *slot = Some((Texture::new_with_format(cx, TextureFormat::VecRGBAf32 {
                width: PALETTE_WIDTH, height: rows,
                data: Some(vec![0.0; PALETTE_WIDTH * rows * 4]),
                updated: TextureUpdated::Full,
            }), rows));
        }
        let Some((texture, rows)) = slot else { return vec![-1.0; items.len()] };
        let mut texels = texture.take_vec_f32(cx);
        texels.clear();
        let bases = items.iter().map(|item| {
            if item.palette.is_empty() { return -1.0; }
            let base = (texels.len() / 4) as f32;
            crate::skin::palette_texels(&item.palette, &mut texels);
            base
        }).collect();
        texels.resize(PALETTE_WIDTH * *rows * 4, 0.0);
        texture.put_back_vec_f32(cx, texels, None);
        bases
    }
}

impl Renderer {
    /// Follow everything in this scene draw that can move by itself, for the
    /// temporal resolve of `pass`. `eye` and `lod_scale` pick the levels the
    /// view draws.
    pub(super) fn collect_object_motion(
        &mut self, cx: &mut Cx, pass: DrawPassId, world: &World, skinned: Option<&[SkinnedDraw]>,
        eye: Vec3f, lod_scale: f32, frustum: Option<&Frustum>,
    ) {
        let drawing = cx.drawing_id();
        if self.taa.frame_pass(drawing) != Some(pass) || self.taa.objects.drawing == Some(drawing) { return; }
        self.ensure_entity_caster_geometries(cx);
        let mut motion = std::mem::take(&mut self.taa.objects);
        motion.drawing = Some(drawing);
        std::mem::swap(&mut motion.poses, &mut motion.last);
        motion.poses.copies.clear();
        motion.poses.bodies.clear();
        motion.poses.skins.clear();
        motion.movers.clear();
        self.follow_copies(&mut motion, eye, lod_scale, frustum);
        for e in &world.entities {
            if e.kind == BodyKind::Static || e.hidden || e.color.w < 0.999 || primitive_bucket(e) != Some(PrimitiveBucket::Opaque) { continue; }
            let Some(geometry) = self.shadow_shape_geometries[e.shape.index()].as_ref() else { continue };
            let size = vec3f(e.half.x * 2.0 * e.scale.x, e.half.y * 2.0 * e.scale.y, e.half.z * 2.0 * e.scale.z);
            motion.follow_body((0, e.id), Self::rigid_transform(e), size, geometry.geometry_id(), frustum);
        }
        for p in &world.parts {
            let Some(owner) = entity_index_sorted(&world.entities, p.owner).map(|i| &world.entities[i]) else { continue };
            if (owner.kind == BodyKind::Static && !p.animated) || owner.hidden || p.color.w < 0.999 { continue; }
            let Some(geometry) = self.shadow_shape_geometries[p.shape.index()].as_ref() else { continue };
            let size = vec3f(p.half.x * 2.0 * owner.scale.x, p.half.y * 2.0 * owner.scale.y, p.half.z * 2.0 * owner.scale.z);
            motion.follow_body((1, p.id), Self::part_transform(owner, p), size, geometry.geometry_id(), frustum);
        }
        if let Some(items) = skinned.filter(|items| !items.is_empty()) {
            self.follow_characters(cx, &mut motion, items, eye, lod_scale, frustum);
        }
        self.taa.objects = motion;
    }

    fn follow_copies(&self, motion: &mut ObjectMotion, eye: Vec3f, lod_scale: f32, frustum: Option<&Frustum>) {
        let loose = self.placed_blocks.loose_for(self.placed_models.len(), self.placed_scene_signature);
        let indexed = loose.into_iter().flat_map(|slots| slots.iter())
            .filter_map(|slot| self.placed_models.get(slot as usize).map(|m| (slot as usize, m)));
        let fallback = loose.is_none().then(|| self.placed_models.live()).into_iter().flatten();
        let copies = indexed.chain(fallback).map(|(i, m)| (ModelTarget::Instance(i), m))
            .chain(self.world_attachments.iter().enumerate().map(|(i, m)| (ModelTarget::Attachment(i), m)));
        let has_parts = |m: &LoadedModel| !m.anim_parts.is_empty() || !m.driven_parts.is_empty();
        let mut found: Vec<(ModelTarget, &ModelInstance, &LoadedModel, u64)> = Vec::new();
        let mut counts: HashMap<u64, usize> = HashMap::new();
        for (target, inst) in copies {
            let rides = inst.dynamic || matches!(target, ModelTarget::Attachment(_));
            let Some(root) = self.static_models.iter().find(|(name, _)| *name == inst.model).map(|(_, m)| m) else { continue };
            if !rides && !has_parts(root) && !root.lods.iter().any(|(_, m)| has_parts(m)) { continue; }
            let model = LiveId::from_str(&inst.model).0;
            *counts.entry(model).or_default() += 1;
            found.push((target, inst, root, model));
        }
        for (target, inst, root, model) in found {
            let distance = crate::asset_lod::instance_distance(&inst.transform, eye) * lod_scale;
            let level = root.lods.partition_point(|(threshold, _)| *threshold <= distance);
            let m = if level == 0 { root } else { &root.lods[level - 1].1 };
            let ordinal = motion.poses.copies.count(model);
            let same_count = motion.last.copies.count(model) == counts[&model];
            let last = motion.last.copies.find(model, ordinal, same_count, place_of(&inst.transform));
            let movers = &mut motion.movers;
            let mut push = |geometry: &Geometry, layer: &LayerMaterial, now: Mat4f, before: Mat4f| {
                if layer.traced_required.is_none() && !layer.is_impostor() {
                    movers.push(Mover { geometry: geometry.geometry_id(), now, before, skin: None });
                }
            };
            let visible = |min: Vec3f, max: Vec3f, transform: &Mat4f| frustum.is_none_or(|f| f.intersects_obb(min, max, transform));
            let (body, before) = Pose::follow(last.map(|c| &c.body), inst.transform);
            if let Some(before) = before.filter(|_| visible(m.min, m.max, &inst.transform)) {
                if m.triangles > 0 { push(&m.geometry, &m.material, inst.transform, before); }
                for (geometry, _, _, _, layer) in &m.extra_draws { push(geometry, layer, inst.transform, before); }
            }
            let mut parts = Vec::with_capacity(m.anim_parts.len() + m.driven_parts.len());
            let mut part = |key: u64, transform: Mat4f, min: Vec3f, max: Vec3f, draws: &mut dyn FnMut(Mat4f)| {
                let same = last.and_then(|c| c.parts.get(parts.len()).filter(|p| p.0 == key).or_else(|| c.parts.iter().find(|p| p.0 == key)));
                let (pose, before) = Pose::follow(same.map(|p| &p.1), transform);
                parts.push((key, pose));
                if let Some(before) = before.filter(|_| visible(min, max, &transform)) { draws(before); }
            };
            for p in &m.anim_parts {
                let pose = Mat4f::mul(&inst.transform, &self.model_anim_state.transform(&target, &inst.model, &p.def));
                part(LiveId::from_str(&p.def.name).0, pose, p.def.min, p.def.max, &mut |before| {
                    for (geometry, _, _, _, layer) in &p.draws { push(geometry, layer, pose, before); }
                });
            }
            for p in &m.driven_parts {
                let local = inst.part_poses.iter().find(|pose| pose.connection == p.def.connection)
                    .map_or_else(|| p.def.rest_transform(), |pose| pose.transform);
                let pose = Mat4f::mul(&inst.transform, &local);
                part(LiveId::from_str(&p.def.connection).0, pose, p.def.min, p.def.max, &mut |before| {
                    for (geometry, _, _, _, layer) in &p.draws { push(geometry, layer, pose, before); }
                });
            }
            motion.poses.copies.push(Copy { model, body, parts });
        }
    }

    fn follow_characters(&self, cx: &mut Cx, motion: &mut ObjectMotion, items: &[SkinnedDraw], eye: Vec3f, lod_scale: f32, frustum: Option<&Frustum>) {
        let bases = motion.pack_palettes(cx, items);
        for (item, base) in items.iter().zip(bases) {
            if base < 0.0 { continue; }
            let key = (item.key, item.rig);
            let last = motion.last.skins.get(&key).copied()
                .filter(|(p, _)| (place_of(&p.transform) - place_of(&item.transform)).length() <= MAX_STEP);
            // A posed character counts as moving: its joints do.
            motion.poses.skins.insert(key, (Pose { transform: item.transform, moved: true }, base));
            let Some((last, last_base)) = last else { continue };
            let (min, max) = item.bounds.unwrap_or((vec3f(-1.0, 0.0, -1.0), vec3f(1.0, 2.2, 1.0)));
            if frustum.is_some_and(|f| !f.intersects_obb(min, max, &item.transform)) { continue; }
            let distance = crate::asset_lod::instance_distance(&item.transform, eye) * lod_scale;
            let level = self.skin_lods.get(&item.rig)
                .and_then(|levels| levels.partition_point(|(threshold, _)| *threshold <= distance).checked_sub(1).map(|i| &levels[i].1));
            let geometry = match level {
                Some(level) => level.geometry.geometry_id(),
                None => match self.skin_rig_geometries.iter().find(|(rig, _, _)| *rig == item.rig) {
                    Some((_, geometry, _)) => geometry.geometry_id(),
                    None => continue,
                },
            };
            motion.movers.push(Mover { geometry, now: item.transform, before: last.transform, skin: Some([base, last_base]) });
        }
    }

    /// The motion pass of this drawing's resolve, under `parent`. Its target
    /// and the last frame's are [`ObjectMotion::textures`].
    pub(super) fn record_object_motion(&mut self, cx: &mut Cx2d, parent: DrawPassId) -> (Option<DrawPassId>, [Option<Texture>; 2]) {
        let drawing = cx.cx.drawing_id();
        let Some(scene) = self.taa.frame_pass(drawing) else { return (None, [None, None]) };
        let (views, resolved) = (self.taa.motion_views(drawing), self.taa.output().is_some());
        let motion = &mut self.taa.objects;
        // Resolved already in this drawing: the pass keeps its place in front.
        if resolved {
            return (motion.pass.as_ref().filter(|_| motion.recorded).map(|m| m.pass.draw_pass_id()), [None, None]);
        }
        let last = motion.targets.as_ref().filter(|_| motion.recorded).map(|(t, _)| t[motion.target].clone());
        let size = motion.targets.as_ref().map(|(_, size)| *size);
        let depth = cx.cx.passes[scene].depth_texture.clone().filter(|d| matches!(d.get_format(cx.cx), TextureFormat::DepthD32Sampled { .. }));
        let pass = depth.and_then(|depth| motion.record(cx, &depth, views, parent));
        if pass.is_none() {
            motion.recorded = false;
            if let Some(m) = &motion.pass { m.pass.withdraw(cx.cx); }
        }
        let now = motion.targets.as_ref().filter(|_| pass.is_some()).map(|(t, _)| t[motion.target].clone());
        // Targets made anew this frame hold no last frame.
        let last = last.filter(|_| motion.targets.as_ref().map(|(_, s)| *s) == size);
        (pass, [now, last])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32) -> Mat4f {
        let mut m = Mat4f::identity();
        m.v[12] = x;
        m
    }

    fn copy(x: f32) -> Copy { Copy { model: 7, body: Pose { transform: at(x), moved: false }, parts: Vec::new() } }

    /// A mover is drawn while it moves and one frame after it stops, so the
    /// resolve knows what it uncovered; what never moved is never drawn.
    #[test]
    fn a_pose_draws_while_it_moves_and_one_frame_after() {
        let (still, first) = Pose::follow(None, at(0.0));
        assert!(first.is_none(), "the first sight has no past");
        assert!(Pose::follow(Some(&still), at(0.0)).1.is_none());
        assert!(Pose::follow(Some(&still), at(1e-6)).1.is_none(), "a body at rest trembles");
        let (moving, before) = Pose::follow(Some(&still), at(1.0));
        assert_eq!(before, Some(at(0.0)));
        let (stopped, before) = Pose::follow(Some(&moving), at(1.0));
        assert_eq!(before, Some(at(1.0)), "one more frame, with no motion");
        assert!(Pose::follow(Some(&stopped), at(1.0)).1.is_none());
    }

    #[test]
    fn copies_pair_across_frames_without_a_stable_slot() {
        let mut last = Copies::default();
        for x in [0.0, 10.0, 20.0, 30.0] { last.push(copy(x)); }
        let found = |ordinal, same, x: f32| last.find(7, ordinal, same, vec3f(x, 0.0, 0.0)).map(|c| c.body.transform.v[12]);
        assert_eq!(found(1, true, 11.0), Some(10.0));
        // The first copy left: every ordinal shifted by one.
        assert_eq!(found(0, false, 11.0), Some(10.0));
        assert_eq!(found(2, false, 31.0), Some(30.0));
        assert_eq!(found(1, true, 15.0), None, "too far for one frame");
        assert!(last.find(8, 0, true, vec3f(0.0, 0.0, 0.0)).is_none());
        last.clear();
        assert_eq!(last.count(7), 0);
    }
}
