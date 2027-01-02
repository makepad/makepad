//! Screen-space reflections: half-resolution trace/resolve, full-resolution
//! environment replacement. Applied HDR colour and half-resolution history
//! ping-pong together: the trace never reads the target this frame writes.
//! What moves by itself takes its history along its own motion, and never the
//! world's (`SsrFrame::movers`).
//! After lazy creation, recording is fixed-size stack work and handle clones;
//! no scene traversal, readback or per-frame payload allocation.
//!
//! Why only the lit lanes write the surface and environment-specular targets,
//! and the pass relies on per-draw output masks: the alternative, every draw
//! in a scene pass writing every attachment, would make each draw type that
//! can appear there (sky, particles, decals, water, labels, a host's own
//! draws, and every shader written later) declare outputs it has nothing to
//! do with, and one that forgot would fail only where masks are missing: the
//! least tested devices. With masks the knowledge stays in the lanes that
//! reflect. The price is one capability (`GpuInfo::mixed_output_passes`): on
//! a GPU without it reflections stay off and say why.

use makepad_draw::*;
pub use makepad_scene::SsrSettings;
use crate::volume_fog::VolumeFogCamera as SsrCamera;
use crate::radiance_pyramid::RADIANCE_LEVELS;
use crate::cortao::CortaoMovers;
use crate::taa::{OBJECT_MOTION_MAX, OBJECT_MOTION_NONE, OBJECT_MOTION_RESTS};

/// The surface target's alpha on a held model's pixels (the first-person view model). It is
/// under the receiver flag's 0.5, so no pass takes the pixel as a receiver. The trace also
/// refuses a hit on it: a held model's depth is squeezed into a near band, so it is no
/// world position and never a reflection source. 0.25 is 64/255 in the 8-bit target.
pub const SSR_HELD_SURFACE: f64 = 0.25;
/// How far a coloured receiver's reflection takes its environment term's hue.
pub const SSR_METAL_TINT: f64 = 0.85;
/// The GGX lobe's cone half-angle tangent per unit alpha (roughness squared):
/// about where the reflected lobe falls to 1/e of its peak (small angles).
pub const SSR_CONE_SPREAD: f32 = 1.6;
/// The resolve's denoising cross under cone tracing, relative to its plain size.
pub const SSR_CONE_BLUR: f32 = 0.5;

/// The roughness over which traced boxes give way to the environment.
pub const FAR_ROUGHNESS: [f64; 2] = [0.2, 0.25];
/// The same for the live clouds. The environment's prefiltered levels carry the clouds
/// from the level the second roughness stands for on ([`CLOUDED_LEVEL`]).
pub const CLOUD_ROUGHNESS: [f64; 2] = [0.2, 0.4];
/// The first environment level with the clouds in it (level = roughness * 5).
pub const CLOUDED_LEVEL: usize = 2;
/// A receiver's Fresnel weight at which it is worth a ray.
pub const FAR_FRESNEL: f64 = 0.04;
/// Trace pixels a side of the patches of mirror that are traced in turns, half of them a
/// frame: whole patches, since a GPU runs neighbouring pixels together.
pub const FAR_PATCH: f64 = 8.0;
/// The history a mirror traced in turns keeps: 0.9 a frame, over two.
pub const FAR_HISTORY: f64 = 0.81;
/// The share of its history a mover's reflection drops per screen width it moves in a frame.
pub const MOVER_FORGETS: f64 = 20.0;
/// How far (m) a ray goes through the static world's boxes.
pub const CITY_REACH: f32 = 600.0;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    mod.draw.SsrCamera = {
        ..mod.draw.VolumeFogCamera,
        u_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_previous_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_previous_eye: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        u_previous_axis: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        u_previous_ref: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // strength, max ray distance in metres, frame, history valid
        u_ssr: uniform(vec4(0.0, 30.0, 0.0, 0.0))
        u_ssr_gloss: uniform(0.35)
        // Cone tracing over the radiance pyramid (radiance_pyramid.rs): on,
        // cone half-angle tangent per GGX alpha, resolve blur scale.
        u_cone: uniform(vec4(0.0, 1.6, 1.0, 0.0))
        ssr_uv: fn(h: vec4) -> vec2 {
            return vec2(h.x / h.w * 0.5 + 0.5, 0.5 - h.y / h.w * 0.5)
        }
        ssr_inside: fn(uv: vec2) -> bool {
            return uv.x >= 0.0 && uv.x <= 1.0 && uv.y >= 0.0 && uv.y <= 1.0
        }
        ssr_normal: fn(encoded: vec2) -> vec3 {
            let e = encoded * 2.0 - vec2(1.0, 1.0)
            var n = vec3(e.x, e.y, 1.0 - abs(e.x) - abs(e.y))
            if n.z < 0.0 {
                let signs = vec2(mix(-1.0, 1.0, step(0.0, n.x)), mix(-1.0, 1.0, step(0.0, n.y)))
                n = vec3((vec2(1.0, 1.0) - abs(n.yx)) * signs, n.z)
            }
            return normalize(n)
        }
        ssr_distance: fn(p: vec3) -> float {
            return self.fog_scene_depth(p, self.u_eye, self.u_axis, self.u_ref)
        }
        // A receiver's share of its reflection over the gloss range above the
        // floor; cone tracing eases in with a Hermite step, whose zero slope
        // at the floor hides where rough receivers stop reflecting.
        ssr_rough_fade: fn(gloss: float) -> float {
            let t = clamp((gloss - self.u_ssr_gloss) / (1.0 - self.u_ssr_gloss), 0.0, 1.0)
            if self.u_cone.x > 0.5 { return t * t * (3.0 - 2.0 * t) }
            return t
        }
        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }
    }

    // The history of what moves by itself, over mod.draw.CortaoMovers. The history's
    // depth marks a mover's texel with a w of 2.
    mod.draw.SsrMovers = {
        ssr_moves: fn(motion: vec2) -> bool { return motion.x < #(OBJECT_MOTION_MAX) }
        // Is the history texel marked `mark` that of the surface with this motion?
        ssr_same: fn(motion: vec2, mark: float) -> bool {
            if self.u_movers.x < 0.5 { return true }
            // What has just come to rest was a mover.
            if !self.ssr_moves(motion) && motion.x < #((OBJECT_MOTION_RESTS + OBJECT_MOTION_NONE) * 0.5) { return true }
            return self.ssr_moves(motion) == (mark > 1.5)
        }
        // Where the last frame showed the point `p`, now at `uv`, and in z its depth then,
        // below 0 behind that camera.
        ssr_past: fn(uv: vec2, p: vec3, motion: vec2) -> vec3 {
            if self.ssr_moves(motion) { return vec3(uv.x + motion.x, uv.y + motion.y, self.ssr_distance(p)) }
            let old = self.u_previous_clip * vec4(p, 1.0)
            if old.w <= 0.000001 { return vec3(0.0, 0.0, -1.0) }
            let at = self.ssr_uv(old)
            return vec3(at.x, at.y, self.fog_scene_depth(p, self.u_previous_eye, self.u_previous_axis, self.u_previous_ref))
        }
        // Whether `previous`, the history's depth at `past`, holds that point's reflection.
        ssr_is_past: fn(past: vec3, motion: vec2, previous: vec4) -> bool {
            return past.z >= 0.0 && self.ssr_inside(past.xy) && self.ssr_same(motion, previous.w)
                && previous.y < 0.5 && previous.z > 0.5 && abs(previous.x - past.z) <= max(past.z, 0.001) * 0.1
        }
    }

    mod.draw.DrawSsrTrace = mod.std.set_type_default() do #(DrawSsrTrace::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.SsrCamera,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        depth_tex: texture_2d(float)
        surface_tex: texture_2d(float)
        previous_scene: texture_2d(float)
        previous_depth: texture_2d(float)
        // The previous frame's radiance pyramid, 1/2 to 1/16 resolution.
        radiance0: texture_2d(float)
        radiance1: texture_2d(float)
        radiance2: texture_2d(float)
        radiance3: texture_2d(float),
        ..mod.draw.CortaoMovers,
        ..mod.draw.SsrMovers
        frag: fragment_position()
        // Perspective-correct world point on a uniformly stepped screen ray.
        ssr_point: fn(a: vec4, b: vec4, t: float) -> vec3 {
            let h = mix(a, b, t)
            return h.xyz / max(h.w, 0.0000001)
        }
        // Pyramid level `level` (0 is the full-resolution previous scene).
        ssr_level: fn(uv: vec2, level: float, sharp: vec3) -> vec3 {
            if level < 0.5 { return sharp }
            if level < 1.5 { return self.radiance0.sample(uv).xyz }
            if level < 2.5 { return self.radiance1.sample(uv).xyz }
            if level < 3.5 { return self.radiance2.sample(uv).xyz }
            return self.radiance3.sample(uv).xyz
        }
        // The reflected radiance a receiver of `gloss` gathers from the hit
        // `travel` metres along its ray: the GGX lobe's cone covers
        // 2 travel tan(theta) there, and the level whose texels are that wide
        // (blended between the two nearest) stands in for the lobe's average.
        ssr_cone_radiance: fn(old_uv: vec2, gloss: float, travel: float, hit: vec3, hit_uv: vec2, hit_raw: float) -> vec3 {
            let sharp = self.previous_scene.sample(old_uv).xyz
            if self.u_cone.x < 0.5 { return sharp }
            let rough = 1.0 - gloss
            let spread = rough * rough * self.u_cone.y
            // One full-resolution pixel's width at the hit's depth.
            let pixel = length(self.unproject(hit_uv + vec2(1.0 / self.depth_tex.size().x, 0.0), hit_raw) - hit)
            let footprint = 2.0 * travel * spread / max(pixel, 0.000001)
            let level = clamp(log2(max(footprint, 1.0)), 0.0, 4.0)
            let lo = floor(level)
            let a = self.ssr_level(old_uv, lo, sharp)
            let b = self.ssr_level(old_uv, min(lo + 1.0, 4.0), sharp)
            return mix(a, b, level - lo)
        }
        ssr_hit_position: fn(uv: vec2) -> vec4 {
            if !self.ssr_inside(uv) { return vec4(0.0, 0.0, 0.0, 0.0) }
            let raw = self.depth_tex.sample_nearest(uv).x
            if self.background(raw) > 0.5 { return vec4(0.0, 0.0, 0.0, 0.0) }
            let p = self.unproject(uv, raw)
            return vec4(p, self.ssr_distance(p))
        }
        // Non-PBR hit surfaces (including emissive lamps) have no SURFACE
        // normal. SSAO's four depth differences choose the nearer valid
        // depth on each axis; a one-pixel sliver faces the camera.
        ssr_hit_normal: fn(uv: vec2, p: vec3) -> vec3 {
            let texel = vec2(1.0, 1.0) / self.depth_tex.size()
            let l = self.ssr_hit_position(uv - vec2(texel.x, 0.0))
            let r = self.ssr_hit_position(uv + vec2(texel.x, 0.0))
            let t = self.ssr_hit_position(uv - vec2(0.0, texel.y))
            let b = self.ssr_hit_position(uv + vec2(0.0, texel.y))
            let depth = self.ssr_distance(p)
            var dx = r.xyz - p
            var dy = b.xyz - p
            if r.w <= 0.0 || (l.w > 0.0 && abs(l.w - depth) < abs(r.w - depth)) { dx = p - l.xyz }
            if b.w <= 0.0 || (t.w > 0.0 && abs(t.w - depth) < abs(b.w - depth)) { dy = p - t.xyz }
            var n = cross(dy, dx)
            let incident = self.ray_dir(uv)
            if length(n) <= 0.000001 * length(dx) * length(dy) { n = incident * -1.0 }
            n = normalize(n)
            if dot(n, incident) > 0.0 { n = n * -1.0 }
            return n
        }
        pixel: fn() -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            if self.u_ssr.w < 0.5 { return none }
            let surface = self.surface_tex.sample_nearest(self.pos)
            if surface.w <= 0.5 || surface.z <= self.u_ssr_gloss { return none }
            let raw = self.depth_tex.sample_nearest(self.pos).x
            if self.background(raw) > 0.5 { return none }
            let p = self.unproject(self.pos, raw)
            let n = self.ssr_normal(surface.xy)
            let incident = self.ray_dir(self.pos)
            if dot(n, incident) >= 0.0 { return none }
            let ray = normalize(incident - n * (2.0 * dot(n, incident)))
            let start = p + n * 0.02
            let start_clip = self.u_clip * vec4(start, 1.0)
            var reach = self.u_ssr.y
            let end_clip = self.u_clip * vec4(start + ray * reach, 1.0)
            // Clip the ray to the near plane before projecting its endpoint.
            let near_z = self.u_depth_map.y
            let a_near = start_clip.z - near_z * start_clip.w
            let b_near = end_clip.z - near_z * end_clip.w
            if b_near < 0.0 { reach = reach * clamp(a_near / max(a_near - b_near, 0.000001) * 0.99, 0.0, 1.0) }
            let end = start + ray * reach
            let finish_clip = self.u_clip * vec4(end, 1.0)
            if start_clip.w <= 0.000001 || finish_clip.w <= 0.000001 { return none }
            let uv0 = self.ssr_uv(start_clip)
            let uv1 = self.ssr_uv(finish_clip)
            // Screen XY and hardware Z interpolate with the same parameter.
            // Only the refined hit needs world positions and metre thickness.
            let z0 = start_clip.z / start_clip.w
            let z1 = finish_clip.z / finish_clip.w
            // At least one trace pixel per stride. A rough cone can cover a
            // wider stride, while a sharp reflection keeps all 24 samples.
            let extent = abs(uv1 - uv0) * self.depth_tex.size()
            let budget = ceil(24.0 - self.u_cone.x * 12.0 * (1.0 - smoothstep(0.2, 0.85, surface.z)))
            let steps = clamp(floor(max(extent.x, extent.y) * 0.5), 1.0, budget)
            let noise = fract(52.9829189 * fract(dot(self.frag.xy + vec2(self.u_ssr.z * 5.588238, self.u_ssr.z * 5.588238), vec2(0.06711056, 0.00583715))))
            var before = 0.0
            for i in 0..24 {
                if float(i) >= steps { break }
                let along = (float(i) + 1.0 - noise) / steps
                let uv = mix(uv0, uv1, along)
                if !self.ssr_inside(uv) { return none }
                let d = self.depth_tex.sample_nearest(uv).x
                if self.background(d) < 0.5 && mix(z0, z1, along) >= d {
                    var lo = before
                    var hi = along
                    var hit_uv = uv
                    var hit_raw = d
                    for j in 0..4 {
                        let mid = (lo + hi) * 0.5
                        let mu = mix(uv0, uv1, mid)
                        let md = self.depth_tex.sample_nearest(mu).x
                        if self.background(md) < 0.5 && mix(z0, z1, mid) >= md { hi = mid; hit_uv = mu; hit_raw = md }
                        else { lo = mid }
                    }
                    let hit = self.unproject(hit_uv, hit_raw)
                    let a = vec4(start, 1.0) / start_clip.w
                    let b = vec4(end, 1.0) / finish_clip.w
                    if length(self.ssr_point(a, b, hi) - hit) > 0.3 { return none }
                    let hit_surface = self.surface_tex.sample_nearest(hit_uv)
                    if abs(hit_surface.w - #(crate::ssr::SSR_HELD_SURFACE)) < 0.125 { return none }
                    var hit_n = vec3(0.0, 1.0, 0.0)
                    if hit_surface.w > 0.5 { hit_n = self.ssr_normal(hit_surface.xy) }
                    else { hit_n = self.ssr_hit_normal(hit_uv, hit) }
                    if dot(hit_n, ray) >= 0.0 { return none }
                    let motion = self.mover_at(hit_uv)
                    let old = self.u_previous_clip * vec4(hit, 1.0)
                    var old_uv = hit_uv + motion
                    var expected = self.ssr_distance(hit)
                    if !self.ssr_moves(motion) {
                        if old.w <= 0.000001 { return none }
                        old_uv = self.ssr_uv(old)
                        expected = self.fog_scene_depth(hit, self.u_previous_eye, self.u_previous_axis, self.u_previous_ref)
                    }
                    if !self.ssr_inside(old_uv) { return none }
                    let previous = self.previous_depth.sample_nearest(old_uv)
                    if previous.y > 0.5 || !self.ssr_same(motion, previous.w) || abs(previous.x - expected) > max(expected, 0.001) * 0.1 { return none }
                    let edge_uv = min(min(hit_uv, vec2(1.0, 1.0) - hit_uv), min(old_uv, vec2(1.0, 1.0) - old_uv))
                    let edge = clamp(min(edge_uv.x, edge_uv.y) / 0.08, 0.0, 1.0)
                    let travel = length(hit - p)
                    let length_fade = clamp(1.0 - travel / self.u_ssr.y, 0.0, 1.0)
                    let radiance = self.ssr_cone_radiance(old_uv, surface.z, travel, hit, hit_uv, hit_raw)
                    return vec4(radiance, edge * length_fade * self.ssr_rough_fade(surface.z))
                }
                before = along
            }
            return none
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }

    mod.draw.DrawSsrResolve = mod.std.set_type_default() do #(DrawSsrResolve::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.SsrCamera,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        fb1: fragment_output(1, vec4f)
        trace_tex: texture_2d(float)
        history_tex: texture_2d(float)
        history_depth: texture_2d(float)
        depth_tex: texture_2d(float)
        surface_tex: texture_2d(float),
        ..mod.draw.CortaoMovers,
        ..mod.draw.SsrMovers
        ssr_eligible: fn(surface: vec4, background: float) -> bool {
            return surface.w > 0.5 && surface.z > self.u_ssr_gloss && background < 0.5
        }
        // A traced texel's own share; below 0 it rested (`DrawSsrFarTrace`).
        ssr_tap: fn(uv: vec2) -> vec4 {
            let tap = self.trace_tex.sample_nearest(uv)
            if tap.w > 1.5 { return vec4(tap.xyz, tap.w - 2.0) }
            return tap
        }
        ssr_blurred_trace: fn(gloss: float, depth: float) -> vec4 {
            let center = self.ssr_tap(self.pos)
            if center.w < 0.0 { return center }
            // The cone already widened a rough receiver's trace: a smaller
            // cross only denoises it.
            let radius = mix(4.0, 0.0, self.ssr_rough_fade(gloss)) * self.u_cone.z
            if radius < 0.5 { return center } // All five nearest taps hit the centre.
            let size = self.trace_tex.size()
            let step_uv = vec2(radius, radius) / size
            var sum = vec4(center.xyz * center.w, center.w) * 0.5
            var weight = 0.5
            for i in 0..4 {
                var offset = vec2(step_uv.x, 0.0)
                if i == 1u { offset = vec2(-step_uv.x, 0.0) }
                if i == 2u { offset = vec2(0.0, step_uv.y) }
                if i == 3u { offset = vec2(0.0, -step_uv.y) }
                let at = self.pos + offset
                if !self.ssr_inside(at) { continue }
                // Check the full-resolution receiver that produced this trace texel.
                let pixel = min(floor(at * size), size - vec2(1.0, 1.0))
                let uv = (pixel + vec2(0.5, 0.5)) / size
                let raw = self.depth_tex.sample_nearest(uv).x
                let surface = self.surface_tex.sample_nearest(uv)
                if !self.ssr_eligible(surface, self.background(raw)) { continue }
                let d = self.ssr_distance(self.unproject(uv, raw))
                if abs(d - depth) / max(depth, 0.001) > 0.1 { continue }
                let tap = self.ssr_tap(uv)
                if tap.w < 0.0 { continue }
                sum = sum + vec4(tap.xyz * tap.w, tap.w) * 0.125
                weight = weight + 0.125
            }
            let filtered = sum / weight
            return vec4(filtered.xyz / max(filtered.w, 0.000001), filtered.w)
        }
        fragment: fn() {
            let raw = self.depth_tex.sample_nearest(self.pos).x
            let background = self.background(raw)
            var p = self.ray_origin(self.pos)
            if background < 0.5 { p = self.unproject(self.pos, raw) }
            let surface = self.surface_tex.sample_nearest(self.pos)
            let eligible = self.ssr_eligible(surface, background)
            let depth = self.ssr_distance(p)
            // Background and reflectivity are separate: an unlit lamp can
            // be a ray HIT even though it is not a reflection receiver.
            // The third is 1 where this texel holds a reflection, the fourth 2 on a mover.
            let motion = self.mover_at(self.pos)
            let moves = self.ssr_moves(motion)
            var mark = 1.0
            if moves { mark = 2.0 }
            self.fb1 = vec4(depth, background, 0.0, mark)
            if !eligible { self.fb0 = vec4(0.0, 0.0, 0.0, 0.0); return }
            var value = self.ssr_blurred_trace(surface.z, depth)
            let rested = value.w < 0.0
            var keep = 0.9
            if self.trace_tex.sample_nearest(self.pos).w > 1.5 { keep = #(crate::ssr::FAR_HISTORY) }
            if rested { value = vec4(0.0, 0.0, 0.0, 0.0); keep = 1.0 }
            var known = !rested
            if self.u_ssr.w > 0.5 {
                // The mirror turns as it crosses the view, and what it showed is stale.
                if moves && !rested { keep = keep * (1.0 - clamp(length(motion) * #(crate::ssr::MOVER_FORGETS), 0.0, 0.8)) }
                let past = self.ssr_past(self.pos, p, motion)
                if self.ssr_is_past(past, motion, self.history_depth.sample_nearest(past.xy)) {
                    let history = self.history_tex.sample_nearest(past.xy)
                    let confidence = mix(value.w, history.w, keep)
                    let radiance = mix(value.xyz * value.w, history.xyz * history.w, keep)
                    value = vec4(radiance / max(confidence, 0.000001), confidence)
                    known = true
                }
            }
            self.fb0 = value
            // What rested without a past has nothing yet to show or to pass on.
            if known { self.fb1 = vec4(depth, background, 1.0, mark) }
        }
    }

    mod.draw.DrawSsrApply = mod.std.set_type_default() do #(DrawSsrApply::script_shader(vm)){
        ..mod.draw.DrawQuad,
        ..mod.draw.SsrCamera,
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        scene_tex: texture_2d(float)
        reflection_tex: texture_2d(float)
        reflection_depth: texture_2d(float)
        depth_tex: texture_2d(float)
        surface_tex: texture_2d(float)
        envspec_tex: texture_2d(float),
        // The planar mirror over a wet floor (planar_mirror.rs): slots 6 and 7.
        ..mod.draw.PlanarMirror,
        // Upsample premultiplied radiance and confidence at the receiver's depth.
        ssr_upsample: fn(at: vec2, depth: float) -> vec4 {
            if !self.ssr_inside(at) { return vec4(0.0, 0.0, 0.0, 0.0) }
            let size = self.reflection_tex.size()
            let pixel = at * size - vec2(0.5, 0.5)
            let base = floor(pixel)
            let f = fract(pixel)
            var sum = vec4(0.0, 0.0, 0.0, 0.0)
            var weight = 0.0
            var closest = vec4(0.0, 0.0, 0.0, 0.0)
            var best = 0.1
            for i in 0..4 {
                let y = floor(float(i) * 0.5)
                let x = float(i) - y * 2.0
                let uv = (clamp(base + vec2(x, y), vec2(0.0, 0.0), size - vec2(1.0, 1.0)) + vec2(0.5, 0.5)) / size
                let d = self.reflection_depth.sample_nearest(uv)
                let r = self.reflection_tex.sample_nearest(uv)
                let value = vec4(r.xyz * r.w, r.w)
                let gap = abs(d.x - depth) / max(depth, 0.001) + d.y + (1.0 - d.z)
                if gap < best { best = gap; closest = value }
                let spatial = mix(1.0 - f.x, f.x, x) * mix(1.0 - f.y, f.y, y)
                var w = 0.0
                if gap <= 0.1 { w = spatial * exp(clamp(0.0 - gap * 100.0, -80.0, 0.0)) }
                sum = sum + value * w
                weight = weight + w
            }
            if weight > 0.000001 { return sum / weight }
            return closest
        }
        ssr_skip: fn() -> bool {
            let surface = self.surface_tex.sample_nearest(self.pos)
            return surface.w <= 0.5 || surface.z <= self.u_ssr_gloss
        }
        // The planar mirror at a level, glossy receiver on its plane (a wet
        // floor), blurred down its mip chain with the receiver's roughness;
        // alpha is its share, faded at the picture's edges, off the plane
        // and over the gloss range the trace's own reflections fade over.
        ssr_mirror: fn(p: vec3) -> vec4 {
            let none = vec4(0.0, 0.0, 0.0, 0.0)
            if self.mirror_ctl.x < 0.5 { return none }
            let lift = abs(p.y - self.mirror_ctl.y)
            if lift >= self.mirror_ctl.w { return none }
            let surface = self.surface_tex.sample_nearest(self.pos)
            let n = self.ssr_normal(surface.xy)
            if n.y <= 0.85 { return none }
            let v = self.ray_dir(self.pos) * -1.0
            let sample = self.mirror_sample(p, n, max(dot(n, v), 0.0), (1.0 - surface.z) * 4.0)
            let level = 1.0 - smoothstep(self.mirror_ctl.w * 0.5, self.mirror_ctl.w, lift)
            return vec4(sample.xyz, sample.w * level * smoothstep(0.85, 0.95, n.y) * self.ssr_rough_fade(surface.z))
        }
        ssr_replace: fn(scene: vec4, raw: float) -> vec4 {
            if self.background(raw) > 0.5 { return scene }
            let p = self.unproject(self.pos, raw)
            let depth = self.ssr_distance(p)
            let reflection = self.ssr_upsample(self.pos, depth)
            var c = clamp(reflection.w * self.u_ssr.x, 0.0, 1.0)
            var radiance = reflection.xyz / max(reflection.w, 0.000001)
            // The mirror first, the trace where its picture ends.
            let mirror = self.ssr_mirror(p)
            if mirror.w > 0.0 {
                let cover = mirror.w + c * (1.0 - mirror.w)
                radiance = (mirror.xyz * mirror.w + radiance * (c * (1.0 - mirror.w))) / cover
                c = cover
            }
            if c <= 0.0 { return scene }
            let env = self.envspec_tex.sample_nearest(self.pos)
            // ENVSPEC.a is the largest component of the receiver's Fresnel,
            // negative for a coloured one (pbr.rs `ssr_surface`): the
            // replaced environment term's own hue tints what replaces it.
            if env.w < 0.0 {
                let peak = max(max(env.x, env.y), max(env.z, 0.000001))
                radiance = radiance * mix(vec3(1.0, 1.0, 1.0), clamp(env.xyz / peak, vec3(0.25, 0.25, 0.25), vec3(1.0, 1.0, 1.0)), #(crate::ssr::SSR_METAL_TINT))
            }
            return vec4(max(scene.xyz - env.xyz * c + radiance * (abs(env.w) * c), vec3(0.0, 0.0, 0.0)), scene.w)
        }
        pixel: fn() -> vec4 {
            let scene = self.scene_tex.sample(self.pos)
            if self.ssr_skip() { return scene }
            return self.ssr_replace(scene, self.depth_tex.sample_nearest(self.pos).x)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }

    mod.draw.DrawSsrFogApply = mod.std.set_type_default() do #(DrawSsrFogApply::script_shader(vm)){
        ..mod.draw.DrawSsrApply,
        fb1: fragment_output(1, vec4f)
        fog_tex: texture_2d(float)
        fog_depth: texture_2d(float)
        fog_apply: mod.draw.DrawVolumeFogApply.fog_apply
        fragment: fn() {
            let raw = self.depth_tex.sample_nearest(self.pos).x
            var scene = self.scene_tex.sample(self.pos)
            if !self.ssr_skip() { scene = self.ssr_replace(scene, raw) }
            self.fb1 = scene
            self.fb0 = self.fog_apply(scene, raw)
        }
    }

    // What a reflection sees (premultiplied light, cover): the screen's hit before the
    // static world, that before the clouds.
    mod.draw.SsrFarMerge = {
        far_merge: fn(near: vec4, city: vec4, clouds: vec4) -> vec4 {
            let solid = near + city * (1.0 - near.w)
            return solid + clouds * (1.0 - solid.w)
        }
    }

    // The trace with what lies off the screen behind it: the screen's hit, then the
    // static world's boxes (proxy_city.rs), then the clouds over the receiver's own
    // environment, each filling what the ones before it leave.
    mod.draw.DrawSsrFarTrace = mod.std.set_type_default() do #(DrawSsrFarTrace::script_shader(vm)){
        ..mod.draw.DrawSsrTrace,
        envspec_tex: texture_2d(float),
        ..mod.draw.ProxyCity,
        ..mod.draw.CloudDome,
        ..mod.draw.SsrFarMerge,
        ssr_near: mod.draw.DrawSsrTrace.pixel
        // Whether this receiver is worth a ray past the screen.
        ssr_sees_far: fn() -> bool {
            let surface = self.surface_tex.sample_nearest(self.pos)
            if surface.w <= 0.5 || 1.0 - surface.z >= #(crate::ssr::CLOUD_ROUGHNESS[1]) { return false }
            if self.background(self.depth_tex.sample_nearest(self.pos).x) > 0.5 { return false }
            return abs(self.envspec_tex.sample_nearest(self.pos).w) > #(crate::ssr::FAR_FRESNEL)
        }
        ssr_far: fn(near: vec4) -> vec4 {
            if near.w >= 0.99 { return near }
            let surface = self.surface_tex.sample_nearest(self.pos)
            let rough = 1.0 - surface.z
            // Rougher receivers keep the environment, which holds a blurred sky.
            let sharp = 1.0 - smoothstep(#(crate::ssr::FAR_ROUGHNESS[0]), #(crate::ssr::FAR_ROUGHNESS[1]), rough)
            let clouded = clamp((#(crate::ssr::CLOUD_ROUGHNESS[1]) - rough) / #(crate::ssr::CLOUD_ROUGHNESS[1] - crate::ssr::CLOUD_ROUGHNESS[0]), 0.0, 1.0)
            let p = self.unproject(self.pos, self.depth_tex.sample_nearest(self.pos).x)
            let n = self.ssr_normal(surface.xy)
            let incident = self.ray_dir(self.pos)
            if dot(n, incident) >= 0.0 { return near }
            var ray = normalize(incident - n * (2.0 * dot(n, incident)))
            var city = vec4(0.0, 0.0, 0.0, 0.0)
            var clouds = vec4(0.0, 0.0, 0.0, 0.0)
            if self.city_ctl.x > 0.5 && sharp > 0.0 {
                // The lobe's spread, one ray a frame: the resolve gathers them.
                let turn = fract(52.9829189 * fract(dot(self.frag.xy + vec2(self.u_ssr.z * 5.588238, self.u_ssr.z * 5.588238), vec2(0.06711056, 0.00583715))))
                let out = fract(turn * 7.0 + self.u_ssr.z * 0.6180339)
                let wide = rough * rough * #(crate::ssr::SSR_CONE_SPREAD as f64) * sqrt(out) * 0.7
                var side = vec3(1.0, 0.0, 0.0)
                if abs(ray.x) > 0.8 { side = vec3(0.0, 0.0, 1.0) }
                let x = normalize(cross(ray, side))
                let bent = normalize(ray + x * (wide * cos(turn * 6.2831853)) + cross(ray, x) * (wide * sin(turn * 6.2831853)))
                if dot(bent, n) > 0.0 { ray = bent }
                city = self.city_seen(p + n * 0.05, ray) * sharp
            }
            if clouded > 0.0 && ray.y > 0.0 && city.w < 0.99 { clouds = self.cloud_seen(ray) * clouded }
            let sum = self.far_merge(vec4(near.xyz * near.w, near.w), city, clouds)
            return vec4(sum.xyz / max(sum.w, 0.000001), sum.w)
        }
        // Whether the resolve finds a past to show while this receiver rests. What was
        // hidden or off the screen has none.
        ssr_has_past: fn() -> bool {
            if self.u_ssr.w <= 0.5 { return false }
            let p = self.unproject(self.pos, self.depth_tex.sample_nearest(self.pos).x)
            let motion = self.mover_at(self.pos)
            let past = self.ssr_past(self.pos, p, motion)
            return self.ssr_is_past(past, motion, self.previous_depth.sample_nearest(past.xy))
        }
        // A receiver that sees far has 2 added to its share, and -1 there in a frame it rests.
        pixel: fn() -> vec4 {
            if !self.ssr_sees_far() { return self.ssr_near() }
            let patch = floor(self.frag.xy / #(crate::ssr::FAR_PATCH))
            if fract((patch.x + patch.y + self.u_ssr.z) * 0.5) > 0.25 && self.ssr_has_past() { return vec4(0.0, 0.0, 0.0, -1.0) }
            let seen = self.ssr_far(self.ssr_near())
            return vec4(seen.xyz, clamp(seen.w, 0.0, 1.0) + 2.0)
        }
        fragment: fn() { self.fb0 = self.pixel() }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsrTrace { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsrFarTrace { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsrResolve { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsrApply { #[deref] pub draw_super: DrawQuad }
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsrFogApply { #[deref] pub draw_super: DrawQuad }

/// The textures the reflection apply binds (scene, reflection and its depth,
/// depth, surface, environment specular, the planar mirror's colour and
/// depth); a program spreading `DrawSsrApply` declares its own after them.
pub const SSR_APPLY_TEXTURES: usize = 8;

#[derive(Default)]
pub struct SsrHistory { previous: Option<SsrCamera>, frame: u32 }
pub struct SsrUniforms {
    pub settings: SsrSettings,
    pub camera: SsrCamera,
    pub previous: SsrCamera,
    pub history: bool,
    pub frame: u32,
    pub mixed_output_passes: bool,
}
impl SsrUniforms {
    pub fn active(&self) -> bool { self.settings.active() && self.mixed_output_passes }
    fn bind_settings(&self, cx: &Cx, dv: &mut DrawVars, gloss_floor: f32) {
        dv.set_uniform(cx, id!(u_ssr), &[self.settings.strength, self.settings.max_distance, (self.frame % 4096) as f32, if self.history { 1.0 } else { 0.0 }]);
        dv.set_uniform(cx, id!(u_ssr_gloss), &[gloss_floor]);
    }
}
impl SsrHistory {
    pub fn uniforms(&self, settings: SsrSettings, camera: SsrCamera, mixed_output_passes: bool) -> SsrUniforms {
        SsrUniforms { settings: settings.sanitized(), camera, previous: self.previous.unwrap_or(camera), history: self.previous.is_some(), frame: self.frame, mixed_output_passes }
    }
    pub fn commit(&mut self, uniforms: &SsrUniforms) {
        if uniforms.active() {
            self.previous = Some(uniforms.camera);
            self.frame = self.frame.wrapping_add(1);
        } else { *self = Self::default(); }
    }
}

struct Stage { pass: DrawPass, list: DrawList }
impl Stage {
    fn new(cx: &mut Cx, name: &str, time: Option<f32>) -> Self {
        let pass = crate::renderer::new_scene_pass(cx, name, time);
        pass.set_gpu_timing_enabled(cx, std::env::var_os("TMP_POST_TIMING").is_some());
        Self { pass, list: DrawList::new(cx) }
    }
    fn record(&mut self, cx: &mut Cx2d, size: DVec2, targets: &[&Texture], draw: &mut DrawQuad) {
        self.pass.set_size(cx, size);
        self.pass.clear_color_textures(cx.cx);
        for target in targets {
            self.pass.add_color_texture(cx.cx, target, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
        }
        self.pass.clear_depth_texture(cx.cx);
        cx.begin_pass(&self.pass, Some(1.0));
        self.pass.set_size(cx, size);
        self.list.begin_always(cx);
        cx.begin_root_turtle(cx.current_pass_size(), Layout::flow_overlay());
        draw.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
        cx.end_pass_sized_turtle();
        self.list.end(cx);
        cx.end_pass(&self.pass);
    }
}
struct Resources {
    trace: Stage, resolve: Stage, apply: Stage,
    raw: Texture, reflection: [Texture; 2], depth: [Texture; 2], applied: [Texture; 2],
    draw_trace: Box<DrawSsrTrace>, draw_far: Option<Box<DrawSsrFarTrace>>, draw_resolve: Box<DrawSsrResolve>, draw_apply: Box<DrawSsrApply>,
}
#[derive(Default)]
pub struct SsrPass {
    scene_time: Option<f32>,
    resources: Option<Resources>, history: SsrHistory, size: DVec2, flip: usize, output_valid: bool,
    /// The planar mirror over a wet floor, in the post camera's absolute world.
    mirror: Option<crate::planar_mirror::MirrorSample>,
}
impl SsrPass {
    pub(crate) fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(r) = &self.resources {
            for stage in [&r.trace, &r.resolve, &r.apply] { stage.pass.set_own_time(cx, time); }
        }
    }

    pub fn ensure(&mut self, cx: &mut Cx) -> bool {
        if self.resources.is_some() { return true; }
        let Some((trace, resolve, apply)) = cx.try_with_vm(|vm| (
            Box::new(DrawSsrTrace::script_new_with_default(vm)),
            Box::new(DrawSsrResolve::script_new_with_default(vm)),
            Box::new(DrawSsrApply::script_new_with_default(vm)),
        )) else { return false; };
        let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 { size: TextureSize::Auto, initial: true });
        self.resources = Some(Resources {
            trace: Stage::new(cx, "reflection trace", self.scene_time), resolve: Stage::new(cx, "reflection resolve", self.scene_time), apply: Stage::new(cx, "reflection apply", self.scene_time),
            raw: target(cx), reflection: [target(cx), target(cx)], depth: [target(cx), target(cx)], applied: [target(cx), target(cx)],
            draw_trace: trace, draw_far: None, draw_resolve: resolve, draw_apply: apply,
        });
        true
    }
    pub fn reset_history(&mut self) { self.history = SsrHistory::default(); self.output_valid = false; }
    pub fn begin_frame(&mut self) { self.output_valid = false; }
    pub fn disable(&mut self, cx: &mut Cx) {
        if let Some(r) = &self.resources {
            for stage in [&r.trace, &r.resolve, &r.apply] {
                stage.pass.clear_color_textures(cx);
                stage.pass.withdraw(cx);
            }
        }
        *self = Self { scene_time: self.scene_time, mirror: self.mirror.take(), ..Self::default() };
    }
    /// The wet floor's planar mirror the next recordings read (`None`: the trace alone).
    pub(crate) fn set_mirror(&mut self, mirror: Option<crate::planar_mirror::MirrorSample>) { self.mirror = mirror; }
    #[cfg(test)]
    pub(crate) fn mirror(&self) -> Option<&crate::planar_mirror::MirrorSample> { self.mirror.as_ref() }
    pub fn applied(&self) -> Option<&Texture> {
        self.resources.as_ref().filter(|_| self.output_valid).map(|r| &r.applied[self.flip])
    }
    pub fn parent_apply(&self, cx: &mut Cx, parent: DrawPassId) {
        if let Some(r) = &self.resources { r.apply.pass.set_pass_parent(cx, parent); }
    }
    pub fn run(&mut self, cx: &mut Cx2d, frame: SsrFrame<'_>) -> Option<DrawPassId> {
        let parent = frame.parent;
        let apply = self.record(cx, frame)?;
        self.apply(cx, &apply, parent);
        Some(apply.first)
    }

    pub(crate) fn record(&mut self, cx: &mut Cx2d, frame: SsrFrame<'_>) -> Option<SsrApply> {
        if !frame.settings.active() || !cx.cx.gpu_info().mixed_output_passes { self.disable(cx.cx); return None; }
        if !self.ensure(cx.cx) { return None; }
        let (width, height) = Cx::pass_pixel_size(frame.size, cx.current_dpi_factor());
        let pixels = dvec2(width.max(1) as f64, height.max(1) as f64);
        if self.size != pixels { self.reset_history(); self.size = pixels; }
        let half = dvec2((pixels.x * 0.5).floor().max(1.0), (pixels.y * 0.5).floor().max(1.0));
        let uniforms = self.history.uniforms(frame.settings, frame.camera, cx.cx.gpu_info().mixed_output_passes);
        let previous = self.flip;
        self.flip ^= 1;
        let r = self.resources.as_mut().unwrap();
        r.trace.pass.set_pass_parent(cx.cx, r.resolve.pass.draw_pass_id());
        // Until its program is ready the near trace goes on alone.
        if frame.far.is_some() && r.draw_far.is_none() {
            r.draw_far = cx.cx.try_with_vm(|vm| Box::new(DrawSsrFarTrace::script_new_with_default(vm)));
        }
        let far = frame.far.as_ref().zip(r.draw_far.as_mut()).and_then(|(far, draw)| {
            draw.draw_super.draw_vars.ensure_compiled(cx.cx);
            draw.draw_super.draw_vars.draw_shader_id.is_some_and(|id| cx.cx.draw_shader_ready_in(id, r.trace.pass.draw_pass_id())).then_some((far, draw))
        });
        let draw_trace = match far {
            Some((far, draw)) => {
                let dv = &mut draw.draw_super.draw_vars;
                dv.set_texture(FAR_TEXTURES, frame.envspec);
                match far.city {
                    Some((city, light)) => city.bind(cx.cx, dv, FAR_TEXTURES + 1, CITY_REACH, far.pixel, &light),
                    None => { dv.empty_texture(FAR_TEXTURES + 1); dv.set_uniform(cx.cx, id!(city_ctl), &[0.0; 4]); }
                }
                far.clouds.bind(cx.cx, dv);
                &mut draw.draw_super
            }
            None => &mut r.draw_trace.draw_super,
        };
        for dv in [&mut draw_trace.draw_vars, &mut r.draw_resolve.draw_super.draw_vars] {
            uniforms.camera.bind(cx.cx, dv);
            dv.set_uniform(cx.cx, id!(u_clip), &uniforms.camera.general.clip_from_world);
            dv.set_uniform(cx.cx, id!(u_previous_clip), &uniforms.previous.general.clip_from_world);
            dv.set_uniform(cx.cx, id!(u_previous_eye), &uniforms.previous.eye);
            dv.set_uniform(cx.cx, id!(u_previous_axis), &uniforms.previous.axis);
            dv.set_uniform(cx.cx, id!(u_previous_ref), &uniforms.previous.reference);
            uniforms.bind_settings(cx.cx, dv, frame.gloss_floor);
            let cone = if frame.radiance.is_some() { [1.0, SSR_CONE_SPREAD, SSR_CONE_BLUR, 0.0] } else { [0.0, SSR_CONE_SPREAD, 1.0, 0.0] };
            dv.set_uniform(cx.cx, id!(u_cone), &cone);
            let known = match frame.movers { CortaoMovers::Unknown => 0.0, CortaoMovers::None => 1.0, CortaoMovers::Drawn(_) => 2.0 };
            dv.set_uniform(cx.cx, id!(u_movers), &[known, 0.0, 0.0, 0.0]);
        }
        let dv = &mut draw_trace.draw_vars;
        dv.set_texture(0, frame.depth);
        dv.set_texture(1, frame.surface);
        dv.set_texture(2, &r.applied[previous]);
        dv.set_texture(3, &r.depth[previous]);
        for k in 0..RADIANCE_LEVELS {
            match frame.radiance {
                Some(levels) => dv.set_texture(4 + k, &levels[k]),
                None => dv.empty_texture(4 + k),
            }
        }
        // Unread unless movers are drawn, but a slot is always bound.
        let motion = if let CortaoMovers::Drawn(motion) = &frame.movers { motion } else { &r.depth[previous] };
        dv.set_texture(TRACE_MOVERS, motion);
        r.trace.record(cx, half, &[&r.raw], draw_trace);
        let dv = &mut r.draw_resolve.draw_super.draw_vars;
        dv.set_texture(0, &r.raw);
        dv.set_texture(1, &r.reflection[previous]);
        dv.set_texture(2, &r.depth[previous]);
        dv.set_texture(3, frame.depth);
        dv.set_texture(4, frame.surface);
        dv.set_texture(5, motion);
        r.resolve.record(cx, half, &[&r.reflection[self.flip], &r.depth[self.flip]], &mut r.draw_resolve.draw_super);
        Some(SsrApply {
            first: r.trace.pass.draw_pass_id(), pixels, uniforms, gloss_floor: frame.gloss_floor,
            scene: frame.scene.clone(), depth: frame.depth.clone(), surface: frame.surface.clone(), envspec: frame.envspec.clone(),
            reflection: r.reflection[self.flip].clone(), reflection_depth: r.depth[self.flip].clone(), target: r.applied[self.flip].clone(),
            mirror: self.mirror.clone(),
        })
    }

    pub(crate) fn apply(&mut self, cx: &mut Cx2d, apply: &SsrApply, parent: DrawPassId) {
        let r = self.resources.as_mut().unwrap();
        r.resolve.pass.set_pass_parent(cx.cx, r.apply.pass.draw_pass_id());
        r.apply.pass.set_pass_parent(cx.cx, parent);
        let draw = &mut r.draw_apply.draw_super;
        apply.uniforms.camera.bind(cx.cx, &mut draw.draw_vars);
        apply.bind(cx.cx, &mut draw.draw_vars);
        r.apply.record(cx, apply.pixels, &[&apply.target], draw);
        self.commit_apply(apply);
    }

    pub(crate) fn applied_by_fog(&mut self, cx: &mut Cx, apply: &SsrApply, march: DrawPassId) {
        let r = self.resources.as_ref().unwrap();
        // A retained repaint must not overwrite the other writer's history.
        r.apply.pass.clear_color_textures(cx);
        r.apply.pass.withdraw(cx);
        r.resolve.pass.set_pass_parent(cx, march);
        self.commit_apply(apply);
    }

    fn commit_apply(&mut self, apply: &SsrApply) {
        self.history.commit(&apply.uniforms);
        self.output_valid = true;
    }
}

pub(crate) struct SsrApply {
    pub first: DrawPassId, pub pixels: DVec2, pub uniforms: SsrUniforms, pub depth: Texture, pub target: Texture,
    gloss_floor: f32, scene: Texture, reflection: Texture, reflection_depth: Texture, surface: Texture, envspec: Texture,
    mirror: Option<crate::planar_mirror::MirrorSample>,
}
impl SsrApply {
    pub(crate) fn bind(&self, cx: &Cx, dv: &mut DrawVars) {
        self.uniforms.bind_settings(cx, dv, self.gloss_floor);
        for (slot, tex) in [&self.scene, &self.reflection, &self.reflection_depth, &self.depth, &self.surface, &self.envspec].into_iter().enumerate() {
            dv.set_texture(slot, tex);
        }
        match &self.mirror {
            Some(mirror) => mirror.bind(cx, dv, true),
            None => {
                dv.empty_texture(SSR_APPLY_TEXTURES - 2);
                dv.empty_texture(SSR_APPLY_TEXTURES - 1);
                crate::planar_mirror::unbind(cx, dv);
            }
        }
    }
}
/// What a reflection sees off the screen.
pub struct SsrFar<'a> {
    pub city: Option<(&'a crate::proxy_city::CityTexture, crate::proxy_city::CityLight)>,
    pub clouds: &'a crate::cloud_dome::CloudDome,
    /// A trace pixel's width per metre of ray.
    pub pixel: f32,
}
/// The textures of the trace; the far trace's own follow.
const TRACE_MOVERS: usize = 4 + RADIANCE_LEVELS;
const FAR_TEXTURES: usize = TRACE_MOVERS + 1;
pub struct SsrFrame<'a> {
    pub settings: SsrSettings, pub gloss_floor: f32, pub camera: SsrCamera,
    pub depth: &'a Texture, pub scene: &'a Texture, pub surface: &'a Texture, pub envspec: &'a Texture,
    pub size: DVec2, pub parent: DrawPassId,
    /// A radiance pyramid of the frame the trace reads (the previous one):
    /// the trace widens its gather with the receiver's roughness.
    pub radiance: Option<&'a [Texture; RADIANCE_LEVELS]>,
    /// `None`: a miss keeps the receiver's environment.
    pub far: Option<SsrFar<'a>>,
    /// What moved by itself since the frame the trace reads.
    pub movers: CortaoMovers,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_ray_depth_matches_the_projected_world_point() {
        for (projection, near, far) in [
            (Mat4f::perspective(65.0, 1.5, 0.1, 200.0), -2.0, -70.0),
            (Mat4f::ortho(-3.0, 3.0, 2.0, -2.0, 0.1, 80.0, 1.0, 1.0), 42.0, 65.0),
        ] {
            let a = vec4(-0.75, 0.25, near, 1.0);
            let b = vec4(1.0, -0.5, far, 1.0);
            let (start, end) = (projection.transform_vec4(a), projection.transform_vec4(b));
            for i in 0..=24 {
                let t = i as f32 / 24.0;
                let point = a * ((1.0 - t) / start.w) + b * (t / end.w);
                let clip = projection.transform_vec4(point / point.w);
                let depth = (1.0 - t) * start.z / start.w + t * end.z / end.w;
                assert!((depth - clip.z / clip.w).abs() < 1.0e-6, "step {i}");
            }
        }
    }

    /// The cone's spread per GGX alpha sits where the reflected lobe falls to
    /// 1/e of its peak: the half vector's distribution at half the reflected
    /// angle (small angles), relative to its peak.
    #[test]
    fn the_cone_spans_the_reflected_lobe_to_one_over_e() {
        let half = SSR_CONE_SPREAD as f64 * 0.5;
        let fall = (1.0 / (1.0 + half * half)).powi(2);
        assert!((fall - (-1.0f64).exp()).abs() < 0.01, "the cone's edge sits at {fall} of the peak");
    }

    #[test]
    fn capability_gate_and_previous_view_projection() {
        let mut history = SsrHistory::default();
        let first = SsrCamera::from_clip(Mat4f::identity());
        let off = history.uniforms(SsrSettings::default(), first, true);
        assert!(!off.active(), "default settings allocate no reflection chain");
        history.commit(&off);
        let settings = SsrSettings { strength: 1.0, ..Default::default() };
        let unsupported = history.uniforms(settings, first, false);
        assert!(!unsupported.active(), "a GPU without mixed outputs must run nothing");
        history.commit(&unsupported);
        let on = history.uniforms(settings, first, true);
        assert!(on.active());
        assert!(!on.history, "disabled/unsupported frames must not seed history");
        history.commit(&on);
        let mut moved = Mat4f::identity();
        moved.v[12] = 2.0;
        let second = history.uniforms(settings, SsrCamera::from_clip(moved), true);
        assert!(second.history);
        assert_eq!(second.previous.general.clip_from_world, first.general.clip_from_world,
            "trace and resolve must reproject through the preceding frame's view-projection");
        assert_eq!(second.frame, 1);
        let before_record = history.uniforms(settings, first, true);
        assert_eq!(before_record.previous.general.clip_from_world, first.general.clip_from_world,
            "preparing uniforms must not advance history before recording");
        history.commit(&second);
        assert_eq!(history.uniforms(settings, first, true).previous.general.clip_from_world, moved.v);
        history.commit(&unsupported);
        assert!(!history.uniforms(settings, first, true).history,
            "losing the capability invalidates retained history");

        let (_, shaders) = include_str!("ssr.rs").split_once("mod.draw.DrawSsrTrace =").unwrap();
        let (trace, shaders) = shaders.split_once("mod.draw.DrawSsrResolve =").unwrap();
        let (resolve, shaders) = shaders.split_once("mod.draw.DrawSsrApply =").unwrap();
        let (apply, _) = shaders.split_once("\n}").unwrap();
        assert_eq!(apply.matches("self.ssr_upsample(").count(), 1, "full-resolution apply must upsample once");
        for (name, source) in [("trace", trace), ("resolve", resolve), ("apply", apply)] {
            assert!(source.contains("self.u_ssr_gloss"), "{name} must read the tier's reflection gloss floor");
        }
        // A patch may only rest where the resolve has something to show for it.
        let (_, far) = include_str!("ssr.rs").split_once("mod.draw.DrawSsrFarTrace =").unwrap();
        let (far, _) = far.split_once("\n}").unwrap();
        let rest = far.lines().find(|line| line.contains("vec4(0.0, 0.0, 0.0, -1.0)")).expect("the far trace rests");
        assert!(rest.contains("&& self.ssr_has_past()"), "a mover's patches rested without a past: {rest}");
        assert_eq!([far, resolve].map(|pass| pass.matches("self.ssr_is_past(past, motion, ").count()), [1, 1], "both passes judge the past alike");
        assert!(trace.contains("hit_surface.w - #(crate::ssr::SSR_HELD_SURFACE)"),
            "the trace must refuse a hit on a held model by its surface marker");
    }
}
