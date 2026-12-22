//! Scene captures: the scene seen from up to [`MAX_CAPTURES`] places the host
//! declares, for glass and polished walls to reflect what stands around them.
//!
//! Each place is drawn once as six faces, one a frame, through the renderer's
//! own view draw (`Renderer::record_scene_captures`), and folded into its
//! octahedral tile of one half-float atlas. Nothing is drawn again until the
//! world's statics or models change and then hold still. A program built with
//! `MaterialInputs::captures` reads the atlas through `mat_reflection`,
//! projected onto the place's box: walls of the box keep their place as the
//! eye moves. Until the atlas is whole such a program reflects the sky.
//!
//! The atlas takes the `detail_map` slot, so it costs no texture unit.

use makepad_draw::*;
pub use makepad_scene::{CapturePoint, MAX_CAPTURES};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.geom

    // What a captures program adds to the hooked lane.
    mod.draw.SceneCaptures = {
        // x: places held (0 = none yet).
        capture_ctl: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_pos5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_min5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max0: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max1: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max2: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max3: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max4: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        capture_max5: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // How badly a place suits a point: the way out to its box first,
        // then how far its centre is.
        capture_miss: fn(at: vec3, pos: vec4, lo: vec4, hi: vec4) -> float {
            let out = max(max(lo.xyz - at, at - hi.xyz), vec3(0.0, 0.0, 0.0))
            return length(out) * 3.0 + length(at - pos.xyz) * 0.25 + (1.0 - pos.w) * 1000000.0
        }
        // The atlas along `r` from `at`, as place `i` saw it.
        capture_read: fn(i: float, at: vec3, r: vec3, pos: vec3, lo: vec3, hi: vec3) -> vec3 {
            let p = clamp(at, lo, hi)
            let side = step(vec3(0.0, 0.0, 0.0), r)
            let safe = (side * 2.0 - vec3(1.0, 1.0, 1.0)) * max(abs(r), vec3(0.00001, 0.00001, 0.00001))
            let reach = (mix(lo, hi, side) - p) / safe
            let d = p + r * max(min(reach.x, min(reach.y, reach.z)), 0.01) - pos
            let o = d / max(abs(d.x) + abs(d.y) + abs(d.z), 0.00001)
            let s = step(vec2(0.0, 0.0), o.xz) * 2.0 - vec2(1.0, 1.0)
            let q = mix(o.xz, (vec2(1.0, 1.0) - abs(o.zx)) * s, 1.0 - step(0.0, o.y))
            let row = floor(i / 3.0)
            let tile = vec2(i - row * 3.0, row)
            let inner = (q * 0.5 + vec2(0.5, 0.5)) * #(CAPTURE_INNER) + vec2(1.0, 1.0)
            return self.detail_map.sample_lod((tile * #(CAPTURE_TILE_F) + inner) / vec2(#(CAPTURE_TILE_F * 3.0), #(CAPTURE_TILE_F * 2.0)), 0.0).xyz
        }
        capture_at: fn(i: float, at: vec3, r: vec3) -> vec3 {
            var pos = self.capture_pos0
            var lo = self.capture_min0
            var hi = self.capture_max0
            if i > 0.5 {
                pos = self.capture_pos1
                lo = self.capture_min1
                hi = self.capture_max1
            }
            if i > 1.5 {
                pos = self.capture_pos2
                lo = self.capture_min2
                hi = self.capture_max2
            }
            if i > 2.5 {
                pos = self.capture_pos3
                lo = self.capture_min3
                hi = self.capture_max3
            }
            if i > 3.5 {
                pos = self.capture_pos4
                lo = self.capture_min4
                hi = self.capture_max4
            }
            if i > 4.5 {
                pos = self.capture_pos5
                lo = self.capture_min5
                hi = self.capture_max5
            }
            return self.capture_read(i, at, r, pos.xyz, lo.xyz, hi.xyz)
        }
        // The two best places for the point, cross-faded where they are close.
        mat_captured: fn(at: vec3, r: vec3) -> vec3 {
            let a = vec3(self.capture_miss(at, self.capture_pos0, self.capture_min0, self.capture_max0),
                self.capture_miss(at, self.capture_pos1, self.capture_min1, self.capture_max1),
                self.capture_miss(at, self.capture_pos2, self.capture_min2, self.capture_max2))
            let b = vec3(self.capture_miss(at, self.capture_pos3, self.capture_min3, self.capture_max3),
                self.capture_miss(at, self.capture_pos4, self.capture_min4, self.capture_max4),
                self.capture_miss(at, self.capture_pos5, self.capture_min5, self.capture_max5))
            var best = vec2(0.0, a.x)
            var next = vec2(0.0, 1000000.0)
            if a.y < best.y {
                next = best
                best = vec2(1.0, a.y)
            } else {
                next = vec2(1.0, a.y)
            }
            if a.z < best.y {
                next = best
                best = vec2(2.0, a.z)
            } else if a.z < next.y {
                next = vec2(2.0, a.z)
            }
            if b.x < best.y {
                next = best
                best = vec2(3.0, b.x)
            } else if b.x < next.y {
                next = vec2(3.0, b.x)
            }
            if b.y < best.y {
                next = best
                best = vec2(4.0, b.y)
            } else if b.y < next.y {
                next = vec2(4.0, b.y)
            }
            if b.z < best.y {
                next = best
                best = vec2(5.0, b.z)
            } else if b.z < next.y {
                next = vec2(5.0, b.z)
            }
            let near = self.capture_at(best.x, at, r)
            let blend = 0.5 - 0.5 * clamp((next.y - best.y) / 6.0, 0.0, 1.0)
            if blend <= 0.0 { return near }
            return mix(near, self.capture_at(next.x, at, r), blend)
        }
        mat_reflection: fn(at: vec3, r: vec3, rough: float) -> vec3 {
            if self.capture_ctl.x > 0.5 { return self.mat_captured(at, r) }
            return self.sky_env_lit_at(at, r, rough, 1.0)
        }
    }

    // One face into its part of a tile. Texels outside the octahedron's
    // square continue across its edge, so the bilinear read has no seam.
    mod.draw.DrawCaptureFold = mod.std.set_type_default() do #(DrawCaptureFold::script_shader(vm)){
        alpha_blend: false
        cull_mode: @None
        vertex_pos: vertex_position(vec4f)
        fb0: fragment_output(0, vec4f)
        draw_call: uniform_buffer(draw.DrawCallUniforms)
        draw_pass: uniform_buffer(draw.DrawPassUniforms)
        draw_list: uniform_buffer(draw.DrawListUniforms)
        geom: vertex_buffer(geom.QuadVertex, geom.QuadGeom)
        face_tex: texture_2d(float)
        v_uv: varying(vec2f)
        vertex: fn() {
            let p = self.tile.xy + self.geom.pos * self.tile.zw
            self.v_uv = self.geom.pos
            self.vertex_pos = vec4(p.x * 2.0 - 1.0, 1.0 - p.y * 2.0, 0.5, 1.0)
        }
        pixel: fn() {
            var q = (self.v_uv * #(CAPTURE_TILE_F) - vec2(1.0, 1.0)) / #(CAPTURE_INNER) * 2.0 - vec2(1.0, 1.0)
            if abs(q.x) > 1.0 { q = vec2(sign(q.x) * 2.0 - q.x, 0.0 - q.y) }
            if abs(q.y) > 1.0 { q = vec2(0.0 - q.x, sign(q.y) * 2.0 - q.y) }
            let y = 1.0 - abs(q.x) - abs(q.y)
            let s = step(vec2(0.0, 0.0), q) * 2.0 - vec2(1.0, 1.0)
            let h = mix(q, (vec2(1.0, 1.0) - abs(q.yx)) * s, 1.0 - step(0.0, y))
            let d = normalize(vec3(h.x, y, h.y))
            let z = dot(d, self.ahead.xyz)
            let x = dot(d, self.right.xyz)
            let u = dot(d, self.up.xyz)
            if z < max(abs(x), abs(u)) * 0.9999 { discard() }
            let at = vec2(x, 0.0 - u) / (z * #(FACE_WIDEN)) * 0.5 + vec2(0.5, 0.5)
            let c = self.face_tex.sample_lod(at, 0.0).xyz
            return vec4(clamp(c, vec3(0.0, 0.0, 0.0), vec3(24.0, 24.0, 24.0)), 1.0)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawCaptureFold {
    #[deref]
    pub draw_vars: DrawVars,
    /// The tile's corner and size in the atlas, 0..1.
    #[live]
    pub tile: Vec4f,
    #[live]
    pub ahead: Vec4f,
    #[live]
    pub right: Vec4f,
    #[live]
    pub up: Vec4f,
}

/// Texels a side of a place's octahedral tile; the outer ring only feeds the filter.
pub const CAPTURE_TILE: usize = 512;
const CAPTURE_TILE_F: f64 = CAPTURE_TILE as f64;
const CAPTURE_INNER: f64 = CAPTURE_TILE_F - 2.0;
const COLUMNS: usize = 3;
/// Pixels a side of one face, and how far past 45 degrees it sees (the tangent).
const FACE: f64 = 384.0;
const FACE_WIDEN: f64 = 1.02;
/// Drawings the world must hold still before its first capture, and before a
/// later one (a game that keeps editing its level keeps the old picture).
const STEADY_FIRST: u32 = 12;
const STEADY_AGAIN: u32 = 120;
/// The first round may catch shaders still compiling, and sees no reflections
/// itself; the second replaces it.
const ROUNDS: usize = 2;

/// Forward, right and up of face `i`.
fn face_axes(i: usize) -> [Vec3f; 3] {
    let (ahead, up) = [
        (vec3f(1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0)), (vec3f(-1.0, 0.0, 0.0), vec3f(0.0, 1.0, 0.0)),
        (vec3f(0.0, 0.0, 1.0), vec3f(0.0, 1.0, 0.0)), (vec3f(0.0, 0.0, -1.0), vec3f(0.0, 1.0, 0.0)),
        (vec3f(0.0, 1.0, 0.0), vec3f(0.0, 0.0, 1.0)), (vec3f(0.0, -1.0, 0.0), vec3f(0.0, 0.0, 1.0)),
    ][i % 6];
    [ahead, Vec3f::cross(ahead, up), up]
}

pub(crate) struct CaptureTargets {
    pub(crate) pass: DrawPass,
    pub(crate) list: DrawList,
    pub(crate) colour: Texture,
    pub(crate) depth: Texture,
    fold_pass: DrawPass,
    fold_list: DrawList,
    fold: Box<DrawCaptureFold>,
}

/// The renderer's captures (`Renderer::record_scene_captures` drives them).
#[derive(Default)]
pub(crate) struct SceneCaptures {
    points: Vec<CapturePoint>,
    targets: Option<CaptureTargets>,
    atlas: Option<Texture>,
    /// What the recording in progress, or the finished one, shows.
    content: Option<u64>,
    steady: u32,
    /// Faces drawn of `ROUNDS` rounds, and the repaint the last one waits for.
    faces: usize,
    issued: Option<u64>,
    whole: bool,
}

/// One face to draw: its eye, view, projection and place in the atlas.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CaptureFace {
    pub(crate) eye: Vec3f,
    pub(crate) view: Mat4f,
    pub(crate) projection: Mat4f,
    point: usize,
    axes: [Vec3f; 3],
}

impl SceneCaptures {
    /// The places to capture; more than [`MAX_CAPTURES`] keep the first ones.
    pub(crate) fn set_points(&mut self, cx: &mut Cx, points: &[CapturePoint]) {
        let points = &points[..points.len().min(MAX_CAPTURES)];
        if self.points == points { return; }
        self.release(cx);
        self.points = points.to_vec();
    }

    pub(crate) fn release(&mut self, cx: &mut Cx) {
        self.withdraw(cx);
        *self = Self { points: std::mem::take(&mut self.points), ..Default::default() };
    }

    fn withdraw(&mut self, cx: &mut Cx) {
        if let Some(t) = &self.targets {
            t.pass.withdraw(cx);
            t.fold_pass.withdraw(cx);
        }
    }

    /// Whether faces are still to be drawn for a world that shows `content`.
    fn wanted(&self) -> bool { self.faces < self.points.len() * 6 * ROUNDS }

    /// The face this drawing records, if any: one at a time, each after the
    /// last one reached the atlas, once `content` has held still.
    pub(crate) fn next_face(&mut self, cx: &mut Cx, content: u64, projection: &Mat4f) -> Option<CaptureFace> {
        if self.points.is_empty() { return None; }
        if self.content != Some(content) {
            self.content = Some(content);
            (self.steady, self.faces, self.issued) = (0, 0, None);
        }
        if !self.wanted() && self.issued.is_none() { return None; }
        self.steady += 1;
        if self.steady < if self.whole { STEADY_AGAIN } else { STEADY_FIRST } { return None; }
        if let (Some(issued), Some(t)) = (self.issued, &self.targets) {
            if !t.fold_pass.painted_whole_once_since(cx, issued) { return None; }
            self.issued = None;
            if self.faces % (self.points.len() * 6) == 0 { self.whole = true; }
            if !self.wanted() {
                // The last face is in: only the atlas stays.
                self.withdraw(cx);
                self.targets = None;
                return None;
            }
        }
        let index = self.faces % (self.points.len() * 6);
        let (point, axes) = (index / 6, face_axes(index % 6));
        let eye = self.points[point].pos;
        // The view's own depth range and conventions, opened to the face.
        let mut projection = *projection;
        let open = (1.0 / FACE_WIDEN) as f32;
        (projection.v[0], projection.v[5]) = (open.copysign(projection.v[0]), open.copysign(projection.v[5]));
        (projection.v[8], projection.v[9]) = (0.0, 0.0);
        Some(CaptureFace { eye, view: Mat4f::look_at(eye, eye + axes[0], axes[2]), projection, point, axes })
    }

    pub(crate) fn size() -> DVec2 { dvec2(FACE, FACE) }

    /// The targets, made for the first face; `None` while the VM is busy.
    pub(crate) fn take_targets(&mut self, cx: &mut Cx, time: Option<f32>) -> Option<CaptureTargets> {
        if self.targets.is_none() {
            let fold = cx.try_with_vm(|vm| Box::new(DrawCaptureFold::script_new_with_default(vm)))?;
            let half = |cx: &mut Cx, size: TextureSize| {
                let t = Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size, initial: true });
                t.set_retained_render_target(cx, true);
                t
            };
            let colour = half(cx, TextureSize::Auto);
            let depth = Texture::new_with_format(cx, TextureFormat::DepthD32Sampled { size: TextureSize::Auto, initial: true });
            depth.set_retained_render_target(cx, true);
            if self.atlas.is_none() { self.atlas = Some(half(cx, TextureSize::Auto)); }
            self.targets = Some(CaptureTargets {
                pass: crate::renderer::new_scene_pass(cx, "scene capture", time), list: DrawList::new(cx), colour, depth,
                fold_pass: crate::renderer::new_scene_pass(cx, "scene capture fold", time), fold_list: DrawList::new(cx), fold,
            });
        }
        self.targets.take()
    }

    /// Folds the face just drawn into the atlas, before `host` paints.
    pub(crate) fn fold(&mut self, cx: &mut CxDraw, mut t: CaptureTargets, face: &CaptureFace, host: DrawPassId, time: f32) {
        let Some(atlas) = &self.atlas else { return };
        t.fold_pass.set_pass_parent(cx.cx, host);
        t.fold_pass.set_color_texture(cx.cx, atlas, DrawPassClearColor::InitWith(vec4(0.0, 0.0, 0.0, 0.0)));
        t.fold_pass.set_own_time(cx.cx, Some(time));
        t.fold_pass.set_size(cx.cx, dvec2(CAPTURE_TILE_F * COLUMNS as f64, CAPTURE_TILE_F * MAX_CAPTURES.div_ceil(COLUMNS) as f64));
        t.pass.set_pass_parent(cx.cx, t.fold_pass.draw_pass_id());
        cx.begin_pass(&t.fold_pass, Some(1.0));
        t.fold_list.begin_always(cx);
        let (w, h) = (1.0 / COLUMNS as f32, 1.0 / MAX_CAPTURES.div_ceil(COLUMNS) as f32);
        let (column, row) = (face.point % COLUMNS, face.point / COLUMNS);
        let axis = |v: Vec3f| vec4(v.x, v.y, v.z, 0.0);
        t.fold.tile = vec4(column as f32 * w, row as f32 * h, w, h);
        (t.fold.ahead, t.fold.right, t.fold.up) = (axis(face.axes[0]), axis(face.axes[1]), axis(face.axes[2]));
        t.fold.draw_vars.set_texture(0, &t.colour);
        if t.fold.draw_vars.can_instance() { cx.add_instance(&mut t.fold.draw_vars); }
        t.fold_list.end(cx);
        cx.end_pass(&t.fold_pass);
        self.issued = Some(cx.cx.repaint_id());
        self.faces += 1;
        self.targets = Some(t);
    }

    /// Binds the atlas and its places on a captures program's draw.
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        let held = self.atlas.as_ref().filter(|_| self.whole);
        let on = if held.is_some() { self.points.len() as f32 } else { 0.0 };
        dv.set_uniform(cx, live_id!(capture_ctl), &[on, 0.0, 0.0, 0.0]);
        let Some(atlas) = held else { return };
        crate::fast_gi::bind_texture(cx, dv, live_id!(detail_map), atlas);
        let names = [
            [live_id!(capture_pos0), live_id!(capture_min0), live_id!(capture_max0)], [live_id!(capture_pos1), live_id!(capture_min1), live_id!(capture_max1)],
            [live_id!(capture_pos2), live_id!(capture_min2), live_id!(capture_max2)], [live_id!(capture_pos3), live_id!(capture_min3), live_id!(capture_max3)],
            [live_id!(capture_pos4), live_id!(capture_min4), live_id!(capture_max4)], [live_id!(capture_pos5), live_id!(capture_min5), live_id!(capture_max5)],
        ];
        for (i, names) in names.into_iter().enumerate() {
            let p = self.points.get(i).copied().unwrap_or_default();
            let held = if i < self.points.len() { 1.0 } else { 0.0 };
            for (name, v) in names.into_iter().zip([p.pos, p.min, p.max]) {
                dv.set_uniform(cx, name, &[v.x, v.y, v.z, held]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_six_faces_look_every_way_and_their_axes_match_their_views() {
        let mut sum = vec3f(0.0, 0.0, 0.0);
        for i in 0..6 {
            let [ahead, right, up] = face_axes(i);
            sum = sum + ahead;
            let eye = vec3f(3.0, 20.0, -7.0);
            let view = Mat4f::look_at(eye, eye + ahead, up);
            let seen = view.transform_vec4(vec4(eye.x + ahead.x * 4.0 + right.x + up.x * 2.0, eye.y + ahead.y * 4.0 + right.y + up.y * 2.0, eye.z + ahead.z * 4.0 + right.z + up.z * 2.0, 1.0));
            assert!((seen.x - 1.0).abs() < 1e-4 && (seen.y - 2.0).abs() < 1e-4 && (seen.z + 4.0).abs() < 1e-4, "face {i}: {seen:?}");
        }
        assert_eq!(sum, vec3f(0.0, 0.0, 0.0));
    }

    #[test]
    fn a_world_is_captured_once_it_holds_still_and_again_only_after_a_change() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut captures = SceneCaptures::default();
        let projection = Mat4f::perspective(60.0, 1.5, 0.1, 900.0);
        assert!(captures.next_face(&mut cx, 1, &projection).is_none(), "no places, nothing to draw");
        captures.set_points(&mut cx, &[CapturePoint { pos: vec3f(0.0, 9.0, 0.0), min: vec3f(-9.0, 0.0, -9.0), max: vec3f(9.0, 30.0, 9.0) }]);
        for _ in 1..STEADY_FIRST { assert!(captures.next_face(&mut cx, 1, &projection).is_none()); }
        let face = captures.next_face(&mut cx, 1, &projection).expect("the world held still");
        assert_eq!(face.eye, vec3f(0.0, 9.0, 0.0));
        assert!((face.projection.v[0].abs() * FACE_WIDEN as f32 - 1.0).abs() < 1e-5 && face.projection.v[10] == projection.v[10]);
        assert!(captures.next_face(&mut cx, 2, &projection).is_none(), "an edit starts the wait over");
        captures.faces = 6 * ROUNDS;
        assert!(captures.next_face(&mut cx, 2, &projection).is_none(), "every face is in");
    }
}
