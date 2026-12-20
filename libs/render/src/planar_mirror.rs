//! The planar mirror: the scene drawn again from below one horizontal plane,
//! for a view's dominant calm water or wet floor. Desktop High and Ultra only
//! (`TierBudget::planar_mirror`); everywhere else the water and the floors
//! keep their screen-space and environment reflections.
//!
//! Before its scene draw a view picks at most one plane ([`pick_plane`]): the
//! calm waters their `WaterMirror` policy allows and, under wet enough
//! weather, the ground the puddles stand on, scored by the share of the
//! screen each covers (water counting 1.5 times). After the scene draw the
//! renderer records the mirror view through `Renderer::draw_scene_view`
//! ([`MirrorCamera`]):
//! - its camera is the view reflected in the plane, its x turned back so it
//!   stays a rotation: every lane keeps its culling winding;
//! - its projection is cropped to the rectangle the plane covers in its own
//!   picture, so every texel shades the reflective patch;
//! - its near plane is tilted onto the mirror plane (an oblique projection):
//!   what lies below the plane is clipped in every lane, with no discard in
//!   any shader and no variant to compile;
//! - it is not recorded again while neither the camera nor anything that
//!   moves has ([`MirrorKey`]): the last picture is sampled again, at no GPU
//!   cost.
//!
//! The water (`DrawSceneWater`) and the wet-floor reflections (`DrawSsrApply`)
//! read its colour (RGBA16F with its mip chain) and depth through the
//! `PlanarMirror` mixin below: a ripple bends the reflected ray, so what
//! touches the water stays anchored while a far ceiling sways.

use makepad_draw::*;
use makepad_scene::{BodyKind, WaterView, WeatherState, World};

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    // The planar mirror's picture (planar_mirror.rs): its colour with a mip
    // chain and its depth, drawn by a camera below the plane. `mirror_clip`
    // takes a world point to that camera's clip space, `mirror_unclip` back.
    mod.draw.PlanarMirror = {
        mirror_color: texture_2d(float)
        mirror_depth: texture_2d(float)
        mirror_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        mirror_unclip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        // (on, plane height, ripple strength, how far a receiver may sit off the plane)
        mirror_ctl: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        // A world point's place in the picture, and 1 when it is in front of the camera.
        mirror_uv: fn(p: vec3) -> vec3 {
            let h = self.mirror_clip * vec4(p, 1.0)
            if h.w <= 0.000001 { return vec3(0.0, 0.0, 0.0) }
            return vec3(h.x / h.w * 0.5 + 0.5, 0.5 - h.y / h.w * 0.5, 1.0)
        }
        // The world point the mirror's camera saw at `uv`: what a ray
        // reflected there reaches (its far plane where it reaches nothing).
        mirror_hit: fn(uv: vec2) -> vec3 {
            let raw = min(self.mirror_depth.sample_nearest(uv).x, 0.99999)
            let h = self.mirror_unclip * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0)
            var w = max(abs(h.w), 0.0000001)
            if h.w < 0.0 { w = 0.0 - w }
            return h.xyz / w
        }
        // The reflection at `p` on the plane, whose normal `n` makes cosine
        // `ndv` with the eye, from mip `level`; alpha is how much of it the
        // picture holds (its edges fade). A tilted normal bends the
        // reflected ray: its hit moves sideways by twice the tilt times the
        // distance the ray travelled, so a contact with the plane stays put
        // and a far ceiling or the sky sways. Where the bent hit is nearer
        // than the straight one, the bend shrinks to match, so a foreground
        // contact never tears away from what stands behind it.
        mirror_sample: fn(p: vec3, n: vec3, ndv: float, level: float) -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            let at = self.mirror_uv(p)
            if at.z < 0.5 || at.x <= 0.0 || at.x >= 1.0 || at.y <= 0.0 || at.y >= 1.0 { return none }
            let uv0 = at.xy
            let h0 = self.mirror_hit(uv0)
            let reach = length(h0 - p)
            let d0 = min(reach, #(crate::planar_mirror::MIRROR_BEND_REACH))
            let ray = (h0 - p) / max(reach, 0.000001)
            let bent = p + ray * d0 + vec3(n.x, 0.0, n.z) * (2.0 * d0 * ndv * self.mirror_ctl.z)
            let at1 = self.mirror_uv(bent)
            var uv = uv0
            if at1.z > 0.5 {
                let uv1 = clamp(at1.xy, vec2(0.002, 0.002), vec2(0.998, 0.998))
                let d1 = min(length(self.mirror_hit(uv1) - p), #(crate::planar_mirror::MIRROR_BEND_REACH))
                uv = mix(uv0, uv1, clamp(d1 / max(d0, 0.05), 0.0, 1.0))
            }
            let e = min(uv, vec2(1.0, 1.0) - uv)
            let edge = smoothstep(0.0, 0.06, min(e.x, e.y))
            return vec4(self.mirror_color.sample_lod(uv, level).xyz, edge)
        }
    }
}

/// How far above its plane the eye must be for the plane to be mirrored, and
/// how far below the plane the mirror still draws (a pillar's foot in the
/// water meets its reflection without a seam), metres.
pub const MIRROR_CLEARANCE: f32 = 0.02;
/// The smallest share of the screen a plane must cover to be mirrored.
pub const MIRROR_MIN_AREA: f32 = 0.015;
/// Water outranks a wet floor of the same size by this much.
pub const MIRROR_WATER_PRIORITY: f32 = 1.5;
/// Weather wet enough for the ground to be mirrored: the film or the puddles.
pub const MIRROR_WET_FLOOR_WETNESS: f32 = 0.45;
pub const MIRROR_WET_FLOOR_PUDDLES: f32 = 0.25;
/// How far around the eye an unbounded plane (a sea, the wet ground) is
/// mirrored, metres; beyond it the picture's edge fades to the other
/// reflections.
pub const MIRROR_REACH: f32 = 120.0;
/// The picture's margin beyond its plane, in clip units a side: room for
/// ripples to bend into.
pub const MIRROR_CROP_MARGIN: f32 = 0.04;
/// The smallest and largest side of the mirror's targets, pixels.
pub const MIRROR_MIN_SIDE: f64 = 64.0;
pub const MIRROR_MAX_SIDE: f64 = 1024.0;
/// The farthest a reflected ray's bend grows with, metres.
pub const MIRROR_BEND_REACH: f64 = 24.0;
/// The ripple bend, 1 the physical one.
pub const MIRROR_RIPPLE: f32 = 1.0;
/// How far off the plane a wet-floor receiver may sit and still take the
/// mirror, metres.
pub const MIRROR_FLOOR_TOLERANCE: f32 = 0.06;

/// What a mirror plane lies under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorKind {
    /// A calm water volume (its index in the world's `WaterView`).
    Water(usize),
    /// The wet ground the weather's puddles stand on.
    WetFloor,
}

/// A horizontal patch that may be mirrored: its height, its xz bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MirrorCandidate {
    pub y: f32,
    pub min: [f32; 2],
    pub max: [f32; 2],
    pub kind: MirrorKind,
}

/// The plane a frame mirrors, and the rectangle (clip x0, y0, x1, y1) of
/// the mirror camera's uncropped picture its patch covers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MirrorPlane {
    pub y: f32,
    pub kind: MirrorKind,
    pub crop: [f32; 4],
}

/// The planes a frame may mirror: the drawn waters their policy allows that
/// lie flat (not a mesh-drawn surface, not a river whose field sets its
/// stage) and, when the weather has wet the ground enough, that ground.
/// Unbounded ones reach [`MIRROR_REACH`] around the eye.
pub fn mirror_candidates(water: Option<&WaterView>, weather: Option<&WeatherState>, eye: Vec3f, out: &mut Vec<MirrorCandidate>) {
    let around = |y: f32, kind: MirrorKind| MirrorCandidate {
        y, kind, min: [eye.x - MIRROR_REACH, eye.z - MIRROR_REACH], max: [eye.x + MIRROR_REACH, eye.z + MIRROR_REACH],
    };
    for (index, v) in water.map_or(&[][..], |w| &w.volumes[..]).iter().enumerate() {
        let flat = v.mesh.is_none() && v.sierra.as_ref().is_none_or(|s| s.field.is_none());
        if !v.draw_sheet || !flat || !v.look.mirror.allows(v.amp_sum(), v.look.glow) || !v.level().is_finite() {
            continue;
        }
        out.push(if v.unbounded {
            around(v.level(), MirrorKind::Water(index))
        } else {
            MirrorCandidate { y: v.level(), min: [v.min.x, v.min.z], max: [v.max.x, v.max.z], kind: MirrorKind::Water(index) }
        });
    }
    if let Some(w) = weather.map(WeatherState::sanitized) {
        if w.wetness >= MIRROR_WET_FLOOR_WETNESS || w.puddle_level >= MIRROR_WET_FLOOR_PUDDLES {
            out.push(around(w.ground_y, MirrorKind::WetFloor));
        }
    }
}

/// The clip rectangle (x0, y0, x1, y1, each -1..1) the patch at height `y`
/// covers through `clip_from_world`: its corners clipped to the half-space in
/// front of the eye, projected, bounded and clamped to the picture. None when
/// none of it is in front of the eye or it covers nothing.
pub fn screen_rect(clip_from_world: &Mat4f, y: f32, min: [f32; 2], max: [f32; 2]) -> Option<[f32; 4]> {
    const FRONT: f32 = 1.0e-3;
    let corners = [[min[0], min[1]], [max[0], min[1]], [max[0], max[1]], [min[0], max[1]]]
        .map(|[x, z]| clip_from_world.transform_vec4(vec4(x, y, z, 1.0)));
    let mut rect = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    let mut take = |c: Vec4f| {
        let (x, y) = (c.x / c.w, c.y / c.w);
        rect = [rect[0].min(x), rect[1].min(y), rect[2].max(x), rect[3].max(y)];
    };
    // One Sutherland-Hodgman step against w >= FRONT.
    for i in 0..4 {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        if a.w >= FRONT { take(a); }
        if (a.w >= FRONT) != (b.w >= FRONT) {
            let t = (FRONT - a.w) / (b.w - a.w);
            take(vec4(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t, a.z + (b.z - a.z) * t, FRONT));
        }
    }
    if rect[0] > rect[2] { return None; }
    let rect = rect.map(|v| v.clamp(-1.0, 1.0));
    (rect[2] > rect[0] && rect[3] > rect[1]).then_some(rect)
}

/// The share of the picture (0..1) a clip rectangle covers.
pub fn rect_area(rect: [f32; 4]) -> f32 {
    (rect[2] - rect[0]) * (rect[3] - rect[1]) * 0.25
}

/// The dominant plane of a view (`view`, `projection`, its eye `eye`): of the
/// candidates the eye is above, the one covering the most of the screen,
/// water counting [`MIRROR_WATER_PRIORITY`] times; None when none covers
/// [`MIRROR_MIN_AREA`]. Its crop is where its patch shows in the mirror
/// camera's picture, with [`MIRROR_CROP_MARGIN`] around.
pub fn pick_plane(candidates: &[MirrorCandidate], eye: Vec3f, view: &Mat4f, projection: &Mat4f) -> Option<MirrorPlane> {
    let clip = Mat4f::mul(projection, view);
    let best = candidates.iter()
        .filter(|c| eye.y > c.y + MIRROR_CLEARANCE)
        .filter_map(|c| {
            let area = rect_area(screen_rect(&clip, c.y, c.min, c.max)?);
            let priority = if matches!(c.kind, MirrorKind::Water(_)) { MIRROR_WATER_PRIORITY } else { 1.0 };
            (area >= MIRROR_MIN_AREA).then_some((area * priority, c))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?.1;
    let mirrored = Mat4f::mul(projection, &mirror_view(view, best.y));
    let rect = screen_rect(&mirrored, best.y, best.min, best.max)?;
    let crop = [rect[0] - MIRROR_CROP_MARGIN, rect[1] - MIRROR_CROP_MARGIN, rect[2] + MIRROR_CROP_MARGIN, rect[3] + MIRROR_CROP_MARGIN]
        .map(|v| v.clamp(-1.0, 1.0));
    Some(MirrorPlane { y: best.y, kind: best.kind, crop })
}

/// The mirror's target size for a view of `pixels`: the crop's share of the
/// view at `scale`, each side within [`MIRROR_MIN_SIDE`]..[`MIRROR_MAX_SIDE`].
pub fn mirror_size(pixels: DVec2, scale: f32, crop: [f32; 4]) -> DVec2 {
    let side = |px: f64, lo: f32, hi: f32| (px * scale as f64 * (hi - lo) as f64 * 0.5).round().clamp(MIRROR_MIN_SIDE, MIRROR_MAX_SIDE);
    dvec2(side(pixels.x, crop[0], crop[2]), side(pixels.y, crop[1], crop[3]))
}

/// The reflection in the horizontal plane at height `y`.
pub fn reflection(y: f32) -> Mat4f {
    let mut m = Mat4f::identity();
    m.v[5] = -1.0;
    m.v[13] = 2.0 * y;
    m
}

/// `p` reflected in the plane at height `y`.
pub fn mirror_point(p: Vec3f, y: f32) -> Vec3f {
    vec3f(p.x, 2.0 * y - p.y, p.z)
}

/// A view reflected in the plane at height `y`, its x turned back so it is a
/// rotation again: the camera at the eye's mirror image, looking along the
/// mirrored forward, whose triangles keep their winding.
pub fn mirror_view(view: &Mat4f, y: f32) -> Mat4f {
    let mut flip = Mat4f::identity();
    flip.v[0] = -1.0;
    Mat4f::mul(&flip, &Mat4f::mul(view, &reflection(y)))
}

/// `projection` narrowed to its clip rectangle `crop` (x0, y0, x1, y1): the
/// rectangle fills the target.
pub fn crop_projection(projection: &Mat4f, crop: [f32; 4]) -> Mat4f {
    let mut narrow = Mat4f::identity();
    narrow.v[0] = 2.0 / (crop[2] - crop[0]);
    narrow.v[5] = 2.0 / (crop[3] - crop[1]);
    narrow.v[12] = -(crop[0] + crop[2]) / (crop[2] - crop[0]);
    narrow.v[13] = -(crop[1] + crop[3]) / (crop[3] - crop[1]);
    Mat4f::mul(&narrow, projection)
}

/// `projection` with its near plane moved onto `plane` (view space, the eye
/// on its negative side), in the clip-z convention every backend shares (z
/// runs 0..w, platform/script/tests/clip_z.rs): what is behind the plane is
/// clipped. The far plane passes through the corner of the original frustum
/// farthest beyond the plane, so nothing the frustum held beyond the plane is
/// cut (Lengyel's oblique frustum). None when the frustum holds nothing
/// beyond the plane.
pub fn oblique_projection(projection: &Mat4f, plane: [f32; 4]) -> Option<Mat4f> {
    let corner = projection.invert().transform_vec4(vec4(plane[0].signum(), plane[1].signum(), 1.0, 1.0));
    let reach = plane[0] * corner.x + plane[1] * corner.y + plane[2] * corner.z + plane[3] * corner.w;
    if plane[3] >= 0.0 || !(reach > 1.0e-9) || !reach.is_finite() { return None; }
    let mut m = *projection;
    for (i, c) in plane.iter().enumerate() {
        m.v[i * 4 + 2] = c / reach;
    }
    Some(m)
}

/// A world plane (keeps dot(xyz, p) + w >= 0) in the space `view` maps the
/// world to.
pub fn plane_in_view(view: &Mat4f, plane: [f32; 4]) -> [f32; 4] {
    let inv = view.invert();
    std::array::from_fn(|j| (0..4).map(|i| plane[i] * inv.v[j * 4 + i]).sum())
}

/// The camera the mirror is drawn with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MirrorCamera {
    /// The eye's mirror image.
    pub eye: Vec3f,
    /// The reflected view (world to its eye space).
    pub view: Mat4f,
    /// The view's projection cropped to the plane: culling, levels of
    /// detail and the light grid read it.
    pub projection: Mat4f,
    /// The same with its near plane on the mirror plane: what the GPU draws with.
    pub oblique: Mat4f,
    /// `oblique` after `view`: a world point to the mirror's clip space.
    pub clip: Mat4f,
}

impl MirrorCamera {
    /// The camera mirroring `plane` for a view (`view`, `projection`, its eye `eye`).
    pub fn new(view: &Mat4f, projection: &Mat4f, eye: Vec3f, plane: &MirrorPlane) -> Option<Self> {
        if eye.y <= plane.y + MIRROR_CLEARANCE { return None; }
        let mirrored = mirror_view(view, plane.y);
        let cropped = crop_projection(projection, plane.crop);
        let keep = plane_in_view(&mirrored, [0.0, 1.0, 0.0, MIRROR_CLEARANCE - plane.y]);
        let oblique = oblique_projection(&cropped, keep)?;
        Some(Self {
            eye: mirror_point(eye, plane.y), view: mirrored, projection: cropped, oblique,
            clip: Mat4f::mul(&oblique, &mirrored),
        })
    }
}

/// What a mirror picture shows: its camera, its size and what moved in
/// the world. A picture still holds while its eye moved less than a
/// centimetre, it turned less than a quarter degree, and the rest is equal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MirrorKey {
    pub eye: Vec3f,
    pub forward: Vec3f,
    pub plane: MirrorKind,
    pub plane_y: f32,
    /// The view projection's scale (x, y): a zoom draws again.
    pub zoom: [f32; 2],
    pub size: [u32; 2],
    pub content: u64,
}

impl MirrorKey {
    /// The key of a picture for a view (`view`, `projection`, its eye `eye`).
    pub fn new(view: &Mat4f, projection: &Mat4f, eye: Vec3f, plane: &MirrorPlane, size: DVec2, content: u64) -> Self {
        // The view's -z row is its forward in the world.
        let forward = vec3f(-view.v[2], -view.v[6], -view.v[10]);
        Self {
            eye, forward, plane: plane.kind, plane_y: plane.y, zoom: [projection.v[0], projection.v[5]],
            size: [size.x as u32, size.y as u32], content,
        }
    }

    /// Whether the picture recorded for `self` still shows what `next` asks for.
    pub fn holds(&self, next: &MirrorKey) -> bool {
        (next.eye - self.eye).length() < 0.01 && self.forward.dot(next.forward) > 0.99999
            && self.plane == next.plane && self.plane_y == next.plane_y && self.zoom == next.zoom
            && self.size == next.size && self.content == next.content
    }
}

/// A key for what moves in a mirrored world: its revisions and every body
/// that is not static, folded with the host's own `movers` key.
pub fn content_key(world: &World, movers: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut fold = |v: u64| h = (h ^ v).wrapping_mul(0x100_0000_01b3);
    for v in [movers, world.render_rev, world.paint_rev, world.present_rev, world.content_generation] { fold(v); }
    for e in world.entities.iter().filter(|e| e.kind != BodyKind::Static && !e.hidden) {
        fold(e.id);
        for v in [e.pos.x, e.pos.y, e.pos.z, e.orient.x, e.orient.y, e.orient.z, e.orient.w, e.yaw, e.scale.x, e.scale.y, e.scale.z] {
            fold(v.to_bits() as u64);
        }
    }
    h
}

/// What a reflecting shader reads of a recorded mirror (the `PlanarMirror`
/// mixin): its targets, the clip matrix that drew them and its inverse, and
/// the plane.
#[derive(Clone, Debug)]
pub struct MirrorSample {
    pub colour: Texture,
    pub depth: Texture,
    pub clip: Mat4f,
    pub unclip: Mat4f,
    pub plane: MirrorPlane,
}

impl MirrorSample {
    /// The same picture for a shader whose world positions are relative to
    /// `origin` (camera-relative rendering).
    pub fn relative_to(&self, origin: Vec3f) -> Self {
        let (mut to, mut from) = (Mat4f::identity(), Mat4f::identity());
        (to.v[12], to.v[13], to.v[14]) = (origin.x, origin.y, origin.z);
        (from.v[12], from.v[13], from.v[14]) = (-origin.x, -origin.y, -origin.z);
        let mut plane = self.plane;
        plane.y -= origin.y;
        Self {
            colour: self.colour.clone(), depth: self.depth.clone(),
            clip: Mat4f::mul(&self.clip, &to), unclip: Mat4f::mul(&from, &self.unclip), plane,
        }
    }

    /// Binds the mixin's uniforms (`mirror_ctl.x` is `on`) and, when `on`,
    /// its textures by name.
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars, on: bool) {
        if on {
            crate::fast_gi::bind_texture(cx, dv, live_id!(mirror_color), &self.colour);
            crate::fast_gi::bind_texture(cx, dv, live_id!(mirror_depth), &self.depth);
        }
        dv.set_uniform(cx, live_id!(mirror_clip), &self.clip.v);
        dv.set_uniform(cx, live_id!(mirror_unclip), &self.unclip.v);
        let on = if on { 1.0 } else { 0.0 };
        dv.set_uniform(cx, live_id!(mirror_ctl), &[on, self.plane.y, MIRROR_RIPPLE, MIRROR_FLOOR_TOLERANCE]);
    }
}

/// Turns the mixin off in a draw: nothing is sampled.
pub(crate) fn unbind(cx: &Cx, dv: &mut DrawVars) {
    dv.set_uniform(cx, live_id!(mirror_ctl), &[0.0, 0.0, MIRROR_RIPPLE, 0.0]);
}

/// The mirror's targets and the pass drawing into them.
pub(crate) struct MirrorTargets {
    pub(crate) pass: DrawPass,
    pub(crate) list: DrawList,
    pub(crate) colour: Texture,
    pub(crate) depth: Texture,
}

impl MirrorTargets {
    pub(crate) fn new(cx: &mut Cx, time: Option<f32>) -> Self {
        let colour = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        colour.set_render_mips(cx, true);
        colour.set_retained_render_target(cx, true);
        let depth = Texture::new_with_format(cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
        depth.set_retained_render_target(cx, true);
        Self { pass: crate::renderer::new_scene_pass(cx, "planar mirror", time), list: DrawList::new(cx), colour, depth }
    }
}

/// This frame's mirror: the camera drawing it and the key of its picture.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MirrorPlan {
    pub(crate) camera: MirrorCamera,
    pub(crate) key: MirrorKey,
    pub(crate) size: DVec2,
    /// The picture must be drawn again (else the last one still holds).
    pub(crate) record: bool,
}

/// What `Renderer::record_planar_mirror` did this frame.
#[derive(Clone, Copy, Default)]
pub enum MirrorRecord {
    /// No plane this frame, or the tier has no mirror.
    #[default]
    Off,
    /// Nothing it shows moved: the last picture is sampled again.
    Reused,
    /// Drawn again, and what the mirror view's draw counted.
    Drawn(crate::RenderStats),
}

/// The renderer's planar mirror state (renderer.rs drives it).
#[derive(Default)]
pub(crate) struct PlanarMirror {
    pub(crate) targets: Option<MirrorTargets>,
    pub(crate) candidates: Vec<MirrorCandidate>,
    pub(crate) plan: Option<MirrorPlan>,
    /// The picture the targets hold, what the reflecting shaders read.
    pub(crate) sample: Option<MirrorSample>,
    /// The key of the picture the targets hold.
    pub(crate) recorded: Option<MirrorKey>,
    /// The repaint after the targets' first recording, and whether a
    /// recording has since painted whole (until then nothing samples them).
    pub(crate) first_repaint: Option<u64>,
    pub(crate) ready: bool,
    /// Tests: a device with half-float targets (a test Cx reports none).
    #[cfg(test)]
    pub(crate) assume_float_targets: bool,
}

impl PlanarMirror {
    /// The water volume the picture is for, while it can be sampled.
    pub(crate) fn water(&self) -> Option<(usize, &MirrorSample)> {
        let sample = self.sample.as_ref().filter(|_| self.ready && self.plan.is_some())?;
        match sample.plane.kind {
            MirrorKind::Water(index) => Some((index, sample)),
            MirrorKind::WetFloor => None,
        }
    }

    /// The wet floor's picture, while it can be sampled.
    pub(crate) fn floor(&self) -> Option<&MirrorSample> {
        self.sample.as_ref().filter(|s| self.ready && self.plan.is_some() && s.plane.kind == MirrorKind::WetFloor)
    }

    /// No mirror this frame: the pass leaves its host; the targets stay for
    /// the next plane, their picture no longer current.
    pub(crate) fn idle(&mut self, cx: &mut Cx) {
        self.plan = None;
        self.recorded = None;
        if let Some(t) = &self.targets { t.pass.withdraw(cx); }
    }

    /// The tier has no mirror: everything goes.
    pub(crate) fn release(&mut self, cx: &mut Cx) {
        self.idle(cx);
        self.targets = None;
        self.sample = None;
        self.first_repaint = None;
        self.ready = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_scene::water::WaterMirror;
    use makepad_scene::{SeaLook, WaterSurface};

    fn view_at(eye: Vec3f, target: Vec3f) -> Mat4f {
        Mat4f::look_at(eye, target, vec3f(0.0, 1.0, 0.0))
    }

    fn close(a: Vec3f, b: Vec3f) -> bool {
        (a - b).length() < 1.0e-3
    }

    fn apply(m: &Mat4f, p: Vec3f) -> Vec3f {
        let h = m.transform_vec4(vec4(p.x, p.y, p.z, 1.0));
        vec3f(h.x / h.w, h.y / h.w, h.z / h.w)
    }

    fn pool(level: f32, half: f32, look: SeaLook) -> WaterSurface {
        WaterSurface {
            min: vec3f(-half, level - 2.0, -half), max: vec3f(half, level, half), current: Vec3f::default(), waves: Vec::new(),
            color: Vec4f::default(), entity: 0, draw_sheet: true, look, unbounded: false, mesh: None, sierra: None,
        }
    }

    #[test]
    fn the_mirror_view_is_the_reflected_eye_and_keeps_its_winding() {
        let (eye, y) = (vec3f(3.0, 4.0, 9.0), 1.0);
        let view = view_at(eye, vec3f(0.0, 0.0, 0.0));
        let mirrored = mirror_view(&view, y);
        // The reflected eye is where the mirror view puts its origin.
        assert!(close(apply(&mirrored.invert(), Vec3f::default()), mirror_point(eye, y)));
        assert!(close(mirror_point(mirror_point(eye, y), y), eye), "a reflection undoes itself");
        // A rotation: its 3x3 determinant is +1, so culling keeps its winding.
        let v = &mirrored.v;
        let det = v[0] * (v[5] * v[10] - v[9] * v[6]) - v[4] * (v[1] * v[10] - v[9] * v[2]) + v[8] * (v[1] * v[6] - v[5] * v[2]);
        assert!((det - 1.0).abs() < 1.0e-4, "determinant {det}");
        // A point on the plane looks along the same ray from both eyes, mirrored in x.
        let on = vec3f(-2.0, y, 1.5);
        let (a, b) = (apply(&view, on), apply(&mirrored, on));
        assert!(close(vec3f(-a.x, a.y, a.z), b), "{a:?} {b:?}");
        // Above the plane, the mirror view sees the reflected point where the eye sees its image.
        let lamp = vec3f(1.0, 6.0, -2.0);
        assert!(close(apply(&mirrored, lamp), { let s = apply(&view, mirror_point(lamp, y)); vec3f(-s.x, s.y, s.z) }));
    }

    #[test]
    fn the_crop_fills_the_target_with_the_planes_rectangle() {
        let projection = Mat4f::perspective(60.0, 1.5, 0.1, 500.0);
        let crop = [-0.5, -1.0, 0.25, 0.2];
        let cropped = crop_projection(&projection, crop);
        for (ndc, want) in [([-0.5, -1.0], [-1.0, -1.0]), ([0.25, 0.2], [1.0, 1.0]), ([-0.125, -0.4], [0.0, 0.0])] {
            // A view point that lands on `ndc` under the full projection.
            let z = -7.0;
            let p = vec3f(ndc[0] * -z / projection.v[0], ndc[1] * -z / projection.v[5], z);
            let c = apply(&cropped, p);
            assert!((c.x - want[0]).abs() < 1.0e-4 && (c.y - want[1]).abs() < 1.0e-4, "{ndc:?} -> {c:?}");
            assert!((c.z - apply(&projection, p).z).abs() < 1.0e-6, "the crop leaves depth alone");
        }
    }

    #[test]
    fn the_oblique_near_plane_lies_on_the_mirror_and_keeps_the_frustum_beyond_it() {
        let (eye, y) = (vec3f(0.0, 1.7, 6.0), 0.0);
        // A grazing look across the water, the hardest case for an oblique frustum.
        let view = view_at(eye, vec3f(0.0, 1.2, -20.0));
        let projection = Mat4f::perspective(70.0, 16.0 / 9.0, 0.1, 400.0);
        let plane = pick_plane(&[MirrorCandidate { y, min: [-40.0, -60.0], max: [40.0, 5.0], kind: MirrorKind::Water(0) }], eye, &view, &projection)
            .expect("a pool across the view");
        let camera = MirrorCamera::new(&view, &projection, eye, &plane).unwrap();
        // Depth 0 on the plane (2 cm below it, the clearance), what is below it clipped.
        let edge = vec3f(3.0, y - MIRROR_CLEARANCE, -12.0);
        assert!(apply(&camera.clip, edge).z.abs() < 1.0e-3, "{:?}", apply(&camera.clip, edge));
        assert!(apply(&camera.clip, vec3f(3.0, y - 0.5, -12.0)).z < 0.0, "below the plane is clipped");
        // Everything the cropped frustum sees above the plane stays inside the depth range.
        let inside = |p: Vec3f| { let c = apply(&camera.clip, p); c.z >= 0.0 && c.z <= 1.0 };
        let plain = Mat4f::mul(&camera.projection, &camera.view);
        let unplain = plain.invert();
        for i in 0..=8 {
            for j in 0..=8 {
                for d in [0.05, 0.3, 0.7, 0.95, 0.999] {
                    let ndc = vec3f(i as f32 / 4.0 - 1.0, j as f32 / 4.0 - 1.0, d);
                    let p = apply(&unplain, ndc);
                    if p.y > y {
                        assert!(inside(p), "{ndc:?} at {p:?} -> {:?}", apply(&camera.clip, p));
                    }
                }
            }
        }
        // x and y are the cropped projection's: the picture is where the crop put it.
        let p = vec3f(-1.0, 3.0, -15.0);
        let (a, b) = (apply(&camera.clip, p), apply(&plain, p));
        assert!((a.x - b.x).abs() < 1.0e-4 && (a.y - b.y).abs() < 1.0e-4);
        assert!(oblique_projection(&projection, [0.0, 1.0, 0.0, 1.0]).is_none(), "an eye in front of its plane has no mirror");
    }

    #[test]
    fn the_dominant_plane_is_the_largest_water_or_wet_floor_the_eye_is_above() {
        let eye = vec3f(0.0, 2.0, 8.0);
        let view = view_at(eye, vec3f(0.0, 0.0, -4.0));
        let projection = Mat4f::perspective(60.0, 1.6, 0.1, 500.0);
        let small_pool = MirrorCandidate { y: 0.0, min: [-2.0, -2.0], max: [2.0, 2.0], kind: MirrorKind::Water(0) };
        let big_pool = MirrorCandidate { y: 0.2, min: [-6.0, -12.0], max: [6.0, 2.0], kind: MirrorKind::Water(1) };
        let floor = MirrorCandidate { y: 0.0, min: [-120.0, -120.0], max: [120.0, 120.0], kind: MirrorKind::WetFloor };
        let pick = |c: &[MirrorCandidate]| pick_plane(c, eye, &view, &projection).map(|p| p.kind);
        assert_eq!(pick(&[small_pool, big_pool]), Some(MirrorKind::Water(1)));
        assert_eq!(pick(&[small_pool]), Some(MirrorKind::Water(0)));
        assert_eq!(pick(&[big_pool, floor]), Some(MirrorKind::WetFloor), "the floor covers more than 1.5 times the pool");
        let ceiling = MirrorCandidate { y: 2.5, ..big_pool };
        assert_eq!(pick(&[ceiling]), None, "the eye under a plane sees no mirror in it");
        let behind = MirrorCandidate { y: 0.0, min: [-3.0, 20.0], max: [3.0, 30.0], kind: MirrorKind::Water(2) };
        assert_eq!(pick(&[behind]), None, "a pool behind the eye covers nothing");
        let tiny = MirrorCandidate { y: 0.0, min: [-0.05, -0.05], max: [0.05, 0.05], kind: MirrorKind::Water(3) };
        assert_eq!(pick(&[tiny]), None, "under 1.5% of the screen is not worth a pass");
        let plane = pick_plane(&[big_pool], eye, &view, &projection).unwrap();
        assert!(plane.crop.iter().all(|v| (-1.0..=1.0).contains(v)) && rect_area(plane.crop) < 1.0, "{:?}", plane.crop);
        let size = mirror_size(dvec2(1920.0, 1080.0), 0.45, plane.crop);
        assert!(size.x >= MIRROR_MIN_SIDE && size.x <= MIRROR_MAX_SIDE && size.y >= MIRROR_MIN_SIDE && size.y <= MIRROR_MAX_SIDE, "{size:?}");
        assert!(size.x * size.y < 1920.0 * 1080.0 * 0.45 * 0.45, "the crop spends no pixel off the plane");
    }

    #[test]
    fn candidates_follow_the_water_policy_and_the_weather() {
        let mut calm = pool(0.0, 5.0, SeaLook::default());
        let mut stormy = pool(1.0, 5.0, SeaLook::default());
        stormy.waves = vec![makepad_scene::WaterWave { dir_x: 1.0, dir_z: 0.0, amp: 0.4, k: 0.5, omega: 2.2, phase: 0.0, group: 0.0 }];
        let mut forced = stormy.clone();
        forced.look.mirror = WaterMirror::On;
        let mut lava = pool(2.0, 5.0, SeaLook::default());
        lava.look.set_biome("lava");
        calm.look.mirror = WaterMirror::Auto;
        let mut off = pool(3.0, 5.0, SeaLook::default());
        off.look.mirror = WaterMirror::Off;
        let water = WaterView { volumes: vec![calm, stormy, forced, lava, off], ..Default::default() };
        let mut out = Vec::new();
        mirror_candidates(Some(&water), None, Vec3f::default(), &mut out);
        assert_eq!(out.iter().map(|c| c.kind).collect::<Vec<_>>(), [MirrorKind::Water(0), MirrorKind::Water(2)]);
        assert_eq!((out[0].y, out[0].min, out[0].max), (0.0, [-5.0, -5.0], [5.0, 5.0]));
        let damp = WeatherState { wetness: 0.3, puddle_level: 0.1, ground_y: -1.0, ..Default::default() };
        let soaked = WeatherState { wetness: 0.5, ..damp };
        let puddled = WeatherState { puddle_level: 0.3, ..damp };
        for (weather, floor) in [(damp, false), (soaked, true), (puddled, true)] {
            out.clear();
            mirror_candidates(None, Some(&weather), vec3f(10.0, 0.0, 0.0), &mut out);
            assert_eq!(out.len(), floor as usize, "{weather:?}");
            if floor {
                assert_eq!((out[0].kind, out[0].y, out[0].min[0]), (MirrorKind::WetFloor, -1.0, 10.0 - MIRROR_REACH));
            }
        }
    }

    #[test]
    fn a_still_view_reuses_its_picture_and_any_move_draws_again() {
        let eye = vec3f(0.0, 2.0, 8.0);
        let view = view_at(eye, vec3f(0.0, 0.0, -4.0));
        let projection = Mat4f::perspective(60.0, 1.6, 0.1, 500.0);
        let plane = MirrorPlane { y: 0.0, kind: MirrorKind::Water(0), crop: [-1.0, -1.0, 1.0, 0.2] };
        let size = dvec2(512.0, 256.0);
        let mut world = World::default();
        world.entities.push(makepad_scene::Entity { id: 7, kind: BodyKind::Mover, ..Default::default() });
        world.entities.push(makepad_scene::Entity { id: 8, kind: BodyKind::Static, ..Default::default() });
        let key = |view: &Mat4f, eye: Vec3f, world: &World, movers: u64| MirrorKey::new(view, &projection, eye, &plane, size, content_key(world, movers));
        let still = key(&view, eye, &world, 1);
        assert!(still.holds(&key(&view, eye, &world, 1)), "nothing moved: the picture holds");
        let nudged = eye + vec3f(0.004, 0.0, 0.0);
        assert!(still.holds(&key(&view_at(nudged, vec3f(0.004, 0.0, -4.0)), nudged, &world, 1)), "a sub-centimetre drift keeps it");
        let walked = eye + vec3f(0.05, 0.0, 0.0);
        assert!(!still.holds(&key(&view_at(walked, vec3f(0.05, 0.0, -4.0)), walked, &world, 1)));
        assert!(!still.holds(&key(&view_at(eye, vec3f(0.3, 0.0, -4.0)), eye, &world, 1)), "a turn draws again");
        assert!(!still.holds(&key(&view, eye, &world, 2)), "a host mover draws again");
        let mut moved = world.clone();
        moved.entities[0].pos.x += 0.1;
        assert!(!still.holds(&key(&view, eye, &moved, 1)), "a body that moves draws again");
        let mut edited = world.clone();
        edited.mark_render_dirty();
        assert!(!still.holds(&key(&view, eye, &edited, 1)), "an edit draws again");
        let mut statics = world.clone();
        statics.entities[1].pos.x += 1.0;
        assert!(still.holds(&key(&view, eye, &statics, 1)), "a static body's place is the render revision's to say");
        let other = MirrorKey { size: [256, 256], ..still };
        assert!(!still.holds(&other), "a resize draws again");
    }

    #[test]
    fn a_camera_relative_sample_reads_the_same_picture() {
        let eye = vec3f(2100.0, 2.0, -2100.0);
        let view = view_at(eye, vec3f(2100.0, 0.0, -2112.0));
        let projection = Mat4f::perspective(60.0, 1.6, 0.1, 500.0);
        let plane = pick_plane(&[MirrorCandidate { y: 0.0, min: [2090.0, -2120.0], max: [2110.0, -2100.0], kind: MirrorKind::WetFloor }], eye, &view, &projection).unwrap();
        let camera = MirrorCamera::new(&view, &projection, eye, &plane).unwrap();
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let texture = Texture::new(&mut cx);
        let sample = MirrorSample { colour: texture.clone(), depth: texture, clip: camera.clip, unclip: camera.clip.invert(), plane };
        let origin = crate::scene::render_origin(eye);
        assert_eq!(origin, vec3f(2048.0, 0.0, -2048.0));
        let near = sample.relative_to(origin);
        let p = vec3f(2103.0, 0.0, -2110.0);
        let (a, b) = (apply(&sample.clip, p), apply(&near.clip, p - origin));
        assert!((a.x - b.x).abs() < 1.0e-3 && (a.y - b.y).abs() < 1.0e-3, "{a:?} {b:?}");
        assert!((apply(&near.unclip, b) + origin - p).length() < 0.01, "and back");
        assert_eq!(near.plane.y, -origin.y);
    }
}
