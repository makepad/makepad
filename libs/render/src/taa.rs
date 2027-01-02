//! Temporal anti-aliasing of a live HDR view: every frame is drawn a
//! sub-pixel apart and folded into the previous resolve, so a still view
//! converges to supersampling and a moving one stops crawling.
//!
//! The scene pass's projection is moved by a zero-mean (2, 3) Halton sample
//! each frame ([`taa_jitter`], the same clip-space shift as
//! [`crate::jittered_projection`]). The resolve then reads the frame, its
//! depth and the previous resolve:
//! - camera motion comes from depth: each pixel's point is carried into the
//!   previous frame's clip space (camera-relative on both ends, so a snapped
//!   render origin is no motion), from the nearest depth around it so a thin
//!   edge in front moves with its own surface;
//! - the history is read with a Catmull-Rom filter (five bilinear taps), so
//!   following the camera does not soften the picture;
//! - it is clipped toward the 3x3 neighbourhood's colour box in YCoCg
//!   (mean +- a few standard deviations, inside the min/max), tightened when
//!   the history's luma surprises the current one, so what the history saw
//!   and the frame does not cannot ghost;
//! - each pixel keeps its sample age in the resolve's alpha: the blend takes
//!   1/age of the new frame, a still pixel ages to [`TaaSettings::samples`],
//!   a moving one to [`TaaSettings::motion_samples`], a reactive one (water,
//!   glass, VFX; [`TAA_REACTIVE_SURFACE`] in the scene's surface flags) to 3;
//!   a pixel off-screen in the previous frame, or whose history lies far
//!   outside its neighbourhood (a disocclusion), starts again at 1. The
//!   composite runs FXAA only where the age is young.
//!
//! Colour is clipped and blended tone-compressed (c / (1 + max channel)) so a
//! highlight cannot dominate an edge; NaN and Inf read as black and never
//! enter the history. A camera cut, a resize or a pass change starts the
//! history over with an unjittered frame (FXAA'd as before). Locked-time
//! stills keep [`crate::StillAa`]; XR keeps MSAA.
//!
//! What moves by itself (a vehicle, a character) carries its own motion: the
//! pass in `renderer/object_motion.rs` draws the movers alone, everything else
//! keeps the reprojection from depth.
//!
//! **Upscaling.** A scene drawn smaller than the output it fills
//! ([`TaaState::set_output_pixels`]) is resolved AT the output's size: the
//! history holds output pixels, and each one gathers the scene texels around
//! it by their distance in output pixels. A frame then counts for as much of a
//! sample as its nearest texel lies close (the age grows by that weight), and
//! the jitter cycle grows with the pixels per scene texel, so a still view
//! still converges to supersampling at full size. Because one small frame
//! often misses a thin line altogether, a history detail that its own
//! surroundings agree with the frame about is kept through the clip.

use crate::still_aa::{halton, jittered_projection};
use makepad_draw::*;
use makepad_render_graph::composite::TAA_AGE_SCALE;
pub use makepad_scene::{TaaMode, TaaSettings};

/// Scene depth below this is the held view model (pbr.rs squeezes it into
/// 0.0001..0.0009): it rides with the camera, so its history does not move.
pub const TAA_HELD_DEPTH: f64 = 0.001;
/// The scene surface target's alpha (attachment 1, eight-bit) for a reactive
/// surface: one whose shading changes without its depth moving (water, glass,
/// emissive flicker, VFX). Its history is kept to a few frames. Receivers
/// write 1, the held view model `SSR_HELD_SURFACE`, everything else 0.
pub const TAA_REACTIVE_SURFACE: f64 = 16.0 / 255.0;
/// The age a reactive pixel's history reaches.
const TAA_REACTIVE_SAMPLES: f32 = 3.0;
/// Half-width of the clip box in standard deviations of the neighbourhood.
const TAA_CLIP_SIGMA: f32 = 1.25;
/// A camera that moves further than this between frames, in metres, or
/// turns further than 30 degrees (the trace of the relative rotation below
/// 1 + 2 cos 30deg) has cut: its history is a different picture.
const TAA_CUT_METRES: f32 = 25.0;
const TAA_CUT_TRACE: f32 = 2.732;
/// The longest jitter cycle: a half-scale scene at the stock 32 samples.
const TAA_MAX_CYCLE: u32 = 128;
/// The reconstruction Gaussian summed over a grid of scene texels one output
/// pixel apart; over texels `z` output pixels apart it sums to this / z^2.
const TAA_GATHER_SUM: f32 = 1.37;
/// What the motion targets hold where nothing moved by itself: no motion in uv
/// reaches it.
pub const OBJECT_MOTION_NONE: f64 = 4.0;
/// What they hold where something that moved last frame stands still: its
/// history is its own, and its motion the camera's.
pub const OBJECT_MOTION_RESTS: f64 = 3.0;
/// Below it, a motion.
pub(crate) const OBJECT_MOTION_MAX: f64 = 2.0;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    mod.draw.DrawTaaResolve = mod.std.set_type_default() do #(DrawTaaResolve::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        depth_clip: 0.0
        alpha_blend: false
        // This frame's jittered HDR picture, the previous resolve (alpha =
        // sample age / TAA_AGE_SCALE), the scene's depth and surface flags.
        scene_tex: texture_2d(float)
        history_tex: texture_2d(float)
        depth_tex: texture_2d(float)
        surface_tex: texture_2d(float)
        // What moved by itself (object_motion.rs), this frame and the last:
        // xy = previous minus current uv; OBJECT_MOTION_RESTS, OBJECT_MOTION_NONE.
        motion_tex: texture_2d(float)
        motion_prev_tex: texture_2d(float)
        // The depth of what is seen through glass (renderer/portals.rs), 0
        // elsewhere: a room moves as the room does, not as its pane.
        rooms_tex: texture_2d(float)
        u_rooms: uniform(0.0)
        // This frame's clip (unjittered, camera-relative) to last frame's.
        u_reproject: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        // x = history valid, y = surface flags bound
        u_frame: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // The age a pixel reaches: x still, y moving, z reactive; w = the
        // clip box's half-width in standard deviations.
        u_taa: uniform(vec4(32.0, 10.0, 3.0, 1.25))
        // Reconstruction from a smaller scene: xy = this frame's jitter in
        // scene pixels, z = output pixels per scene pixel (1 = none), w = the
        // share of a whole sample one frame is worth on average.
        u_upscale: uniform(vec4(0.0, 0.0, 1.0, 1.0))

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(self.geom.pos.x * 2.0 - 1.0, 1.0 - self.geom.pos.y * 2.0, 0.0, 1.0)
        }

        // Whether the scene is smaller than the resolve: a constant of the
        // program, so neither path pays for the other.
        taa_upscales: fn() -> bool { return false }
        taa_luma: fn(c: vec3) -> float {
            return dot(c, vec3(0.2126, 0.7152, 0.0722))
        }
        // Negative light reads as none, NaN and Inf as black (both
        // comparisons are false for NaN).
        taa_finite: fn(c: vec3) -> vec3 {
            let rgb = max(c, vec3(0.0))
            let y = self.taa_luma(rgb)
            let finite = y >= 0.0 && y < 65000.0
            if !finite { return vec3(0.0) }
            return rgb
        }
        // Reversible tone compression: c / (1 + max channel) and back.
        taa_compress: fn(c: vec3) -> vec3 {
            return c / (1.0 + max(c.x, max(c.y, c.z)))
        }
        taa_expand: fn(c: vec3) -> vec3 {
            let rgb = max(c, vec3(0.0))
            return rgb / max(1.0 - max(rgb.x, max(rgb.y, rgb.z)), 0.0001)
        }
        taa_ycocg: fn(c: vec3) -> vec3 {
            return vec3(c.x * 0.25 + c.y * 0.5 + c.z * 0.25, c.x * 0.5 - c.z * 0.5, c.y * 0.5 - c.x * 0.25 - c.z * 0.25)
        }
        taa_rgb: fn(c: vec3) -> vec3 {
            return vec3(c.x + c.y - c.z, c.x + c.z, c.x - c.y - c.z)
        }
        taa_current: fn(uv: vec2) -> vec3 {
            return self.taa_ycocg(self.taa_compress(self.taa_finite(self.scene_tex.sample_nearest(uv).xyz)))
        }
        // The depth the picture shows at `uv`, `own` being the scene's.
        taa_shown: fn(uv: vec2, own: float) -> float {
            if self.u_rooms < 0.5 { return own }
            let room = self.rooms_tex.sample_nearest(uv).x
            if room > 0.0 && room < 1.0 { return room }
            return own
        }
        // The nearer of `best` (x = depth, yz = its uv) and the depth at `uv`,
        // the held view model aside.
        taa_nearer: fn(best: vec3, uv: vec2) -> vec3 {
            let n = self.taa_shown(uv, self.depth_tex.sample_nearest(uv).x)
            if n >= #(TAA_HELD_DEPTH) && n < best.x { return vec3(n, uv.x, uv.y) }
            return best
        }
        // The previous resolve at `uv`: Catmull-Rom over the 4x4 texels
        // around it in five bilinear taps (the corners' weights are small and
        // left out); alpha, the sample age, from the centre tap.
        taa_history: fn(uv: vec2) -> vec4 {
            let size = self.history_tex.size()
            let p = uv * size
            let base = floor(p - vec2(0.5, 0.5)) + vec2(0.5, 0.5)
            let f = p - base
            let w0 = f * (vec2(-0.5, -0.5) + f * (vec2(1.0, 1.0) - f * 0.5))
            let w1 = vec2(1.0, 1.0) + f * f * (vec2(-2.5, -2.5) + f * 1.5)
            let w2 = f * (vec2(0.5, 0.5) + f * (vec2(2.0, 2.0) - f * 1.5))
            let w3 = f * f * (vec2(-0.5, -0.5) + f * 0.5)
            let w12 = w1 + w2
            let t0 = (base - vec2(1.0, 1.0)) / size
            let t3 = (base + vec2(2.0, 2.0)) / size
            let t12 = (base + w2 / w12) / size
            let mid = self.history_tex.sample(t12)
            let wm = w12.x * w12.y
            let wl = w0.x * w12.y
            let wr = w3.x * w12.y
            let wt = w12.x * w0.y
            let wb = w12.x * w3.y
            var c = mid.xyz * wm
            c = c + self.history_tex.sample(vec2(t0.x, t12.y)).xyz * wl
            c = c + self.history_tex.sample(vec2(t3.x, t12.y)).xyz * wr
            c = c + self.history_tex.sample(vec2(t12.x, t0.y)).xyz * wt
            c = c + self.history_tex.sample(vec2(t12.x, t3.y)).xyz * wb
            return vec4(c / max(wm + wl + wr + wt + wb, 0.0001), mid.w)
        }
        // The previous resolve's compressed luma at `uv`, one bilinear tap.
        taa_history_luma: fn(uv: vec2) -> float {
            return self.taa_ycocg(self.taa_compress(self.taa_finite(self.history_tex.sample(uv).xyz))).x
        }
        // `h` moved toward the centre of the box lo..hi until it is inside.
        taa_clip: fn(h: vec3, lo: vec3, hi: vec3) -> vec3 {
            let centre = (hi + lo) * 0.5
            let extent = max((hi - lo) * 0.5, vec3(0.00001))
            let v = h - centre
            let u = abs(v / extent)
            let m = max(u.x, max(u.y, u.z))
            if m > 1.0 { return centre + v / m }
            return h
        }

        pixel: fn() -> vec4f {
            let uv = self.pos
            let size = self.scene_tex.size()
            let texel = vec2(1.0, 1.0) / size
            // The scene texel this pixel's point was drawn in: its own at
            // full scale; from a smaller scene, the one the jitter moved the
            // point into, `lead` scene pixels from the point.
            let upscale = self.taa_upscales()
            var at = uv
            var lead = vec2(0.0, 0.0)
            if upscale {
                let p = uv * size + self.u_upscale.xy
                let centre = floor(p) + vec2(0.5, 0.5)
                at = centre * texel
                lead = centre - p
            }
            var gathered = vec3(0.0)
            var share = 0.0
            // The gather's Gaussian exp(-2.29 d^2) over the distance in OUTPUT
            // pixels, so detail finer than the scene's texels survives the
            // average: along each axis, at the texel before, at and after.
            var wx = vec3(0.0)
            var wy = vec3(0.0)
            if upscale {
                let dx = vec3(lead.x - 1.0, lead.x, lead.x + 1.0) * self.u_upscale.z
                let dy = vec3(lead.y - 1.0, lead.y, lead.y + 1.0) * self.u_upscale.z
                wx = exp(dx * dx * -2.29)
                wy = exp(dy * dy * -2.29)
            }
            // The neighbourhood's colour moments, compressed YCoCg.
            var m1 = vec3(0.0)
            var m2 = vec3(0.0)
            var lo = vec3(1000.0)
            var hi = vec3(-1000.0)
            for i in 0..9 {
                let k = float(i)
                let row = floor((k + 0.5) / 3.0)
                let tap = vec2(k - row * 3.0 - 1.0, row - 1.0)
                let s = self.taa_current(at + tap * texel)
                if upscale {
                    var w = wx.y
                    if tap.x < -0.5 { w = wx.x }
                    if tap.x > 0.5 { w = wx.z }
                    if tap.y < -0.5 { w = w * wy.x } else if tap.y > 0.5 { w = w * wy.z } else { w = w * wy.y }
                    gathered = gathered + s * w
                    share = share + w
                }
                m1 = m1 + s
                m2 = m2 + s * s
                lo = min(lo, s)
                hi = max(hi, s)
            }
            // `weight`: how much of a whole sample this frame is worth here.
            var current = vec3(0.0)
            var weight = 1.0
            if upscale {
                current = gathered / max(share, 0.000001)
                weight = clamp(share, 0.01, 1.0)
            } else {
                current = self.taa_current(uv)
            }
            let fresh = vec4(self.taa_expand(self.taa_rgb(current)), weight * #(1.0 / TAA_AGE_SCALE))
            if self.u_frame.x < 0.5 { return fresh }

            let d0 = self.depth_tex.sample_nearest(at).x
            var surface = 0.0
            if self.u_frame.y > 0.5 { surface = self.surface_tex.sample_nearest(at).w }
            let held = (d0 > 0.0 && d0 < #(TAA_HELD_DEPTH)) || abs(surface - #(crate::ssr::SSR_HELD_SURFACE)) < 0.1
            let reactive = abs(surface - #(TAA_REACTIVE_SURFACE)) < 0.03
            var motion = vec2(0.0, 0.0)
            var moves = false
            var rests = false
            if !held {
                var near = self.taa_nearer(vec3(self.taa_shown(at, d0), at.x, at.y), at + vec2(texel.x, texel.y))
                near = self.taa_nearer(near, at + vec2(0.0 - texel.x, texel.y))
                near = self.taa_nearer(near, at + vec2(texel.x, 0.0 - texel.y))
                near = self.taa_nearer(near, at - texel)
                if self.u_frame.z > 0.5 {
                    let own = self.motion_tex.sample_nearest(near.yz).xy
                    moves = own.x < #(OBJECT_MOTION_MAX)
                    rests = !moves && own.x < #((OBJECT_MOTION_RESTS + OBJECT_MOTION_NONE) * 0.5)
                    if moves { motion = own }
                }
                if !moves {
                    let prev = self.u_reproject * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, near.x, 1.0)
                    if prev.w <= 0.000001 { return fresh }
                    motion = vec2(prev.x / prev.w * 0.5 + 0.5, 0.5 - prev.y / prev.w * 0.5) - uv
                }
            }
            let huv = uv + motion
            if huv.x < 0.0 || huv.x > 1.0 || huv.y < 0.0 || huv.y > 1.0 { return fresh }
            // Something that moves by itself covered this point last frame and
            // does not now: that history is the mover's.
            if self.u_frame.w > 0.5 && !moves && !rests && !held {
                if self.motion_prev_tex.sample_nearest(huv).x < #(OBJECT_MOTION_MAX) { return fresh }
            }

            let h = self.taa_history(huv)
            let hist = self.taa_ycocg(self.taa_compress(self.taa_finite(h.xyz)))
            let mu = m1 / 9.0
            let sigma = sqrt(max(m2 / 9.0 - mu * mu, vec3(0.0)))
            let spread = max(sigma, vec3(0.004))
            // How far the history lies from the neighbourhood, in standard
            // deviations: a little is noise or a moving edge (clipped), far
            // off is a surface the history never saw.
            let off = abs(hist - mu) / spread
            let outside = max(off.x, max(off.y, off.z))
            let trust = 1.0 - smoothstep(4.0, 8.0, outside)
            // A history whose luma surprises the current pixel clips tighter.
            let surprise = smoothstep(1.0, 3.0, abs(hist.x - current.x) / spread.x)
            var gamma = self.u_taa.w * (1.0 - 0.4 * surprise)
            if reactive { gamma = gamma * 0.5 }
            var clipped = self.taa_clip(hist, max(lo, mu - sigma * gamma), min(hi, mu + sigma * gamma))
            let speed = length(motion / texel) * self.u_upscale.z
            var kept = trust
            // A thin line the small frame missed: the history differs here but
            // agrees with the frame around it, so the detail is its own.
            if upscale && !reactive && !held && speed < 6.0 && abs(hist.x - clipped.x) > 0.002 {
                let o = vec2(1.5, 1.5) / self.history_tex.size()
                let around = (self.taa_history_luma(huv + o) + self.taa_history_luma(huv - o)
                    + self.taa_history_luma(huv + vec2(o.x, 0.0 - o.y)) + self.taa_history_luma(huv + vec2(0.0 - o.x, o.y))) * 0.25
                let ratio = abs(around - mu.x) / max(abs(hist.x - mu.x), 0.0001)
                let lock = (1.0 - smoothstep(0.35, 0.7, ratio)) * (1.0 - speed / 6.0)
                clipped = mix(clipped, hist, lock)
                kept = mix(trust, 1.0, lock)
            }

            let moving = self.u_taa.y * self.u_upscale.w
            var cap = mix(self.u_taa.x, moving, clamp(speed * 0.5, 0.0, 1.0))
            if held { cap = min(cap, moving) }
            if reactive { cap = min(cap, self.u_taa.z) }
            var age = clamp(floor(h.w / #(1.0 / TAA_AGE_SCALE) * trust + 0.25) + 1.0, 1.0, max(cap, 1.0))
            if upscale { age = clamp(h.w * #(TAA_AGE_SCALE) * kept + weight, weight, max(cap, weight)) }
            let resolved = mix(clipped, current, weight / age)
            return vec4(self.taa_expand(self.taa_rgb(resolved)), age * #(1.0 / TAA_AGE_SCALE))
        }
    }

    mod.draw.DrawTaaUpscale = mod.std.set_type_default() do #(DrawTaaUpscale::script_shader(vm)){
        ..mod.draw.DrawTaaResolve
        taa_upscales: fn() -> bool { return true }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTaaResolve {
    #[deref]
    pub draw_super: DrawQuad,
}

/// [`DrawTaaResolve`] from a scene smaller than its output.
#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawTaaUpscale {
    #[deref]
    pub draw_super: DrawQuad,
}

/// Frame `index`'s sub-pixel offset in pixels (x right, y down): the (2, 3)
/// Halton points 1..=`samples` (2..=128) with their mean taken away, so the
/// cycle averages to the pixel centre and every offset stays within half a
/// pixel of it.
pub fn taa_jitter(index: u64, samples: u32) -> (f32, f32) {
    let n = samples.clamp(2, TAA_MAX_CYCLE);
    let (mut mx, mut my) = (0.0f32, 0.0f32);
    for k in 1..=n {
        mx += halton(k, 2);
        my += halton(k, 3);
    }
    let k = (index % n as u64) as u32 + 1;
    ((halton(k, 2) - mx / n as f32).clamp(-0.5, 0.5), (halton(k, 3) - my / n as f32).clamp(-0.5, 0.5))
}

/// Output pixels per scene pixel, along one axis (1 without upscaling).
fn pixel_ratio(scene: (usize, usize), output: (usize, usize)) -> f32 {
    ((output.0 * output.1) as f32 / (scene.0 * scene.1).max(1) as f32).sqrt().max(1.0)
}

/// The jitter cycle for `samples` per output pixel: a smaller scene lands
/// fewer texels on each, so it needs that many more frames.
pub fn taa_cycle(samples: u32, scene: (usize, usize), output: (usize, usize)) -> u32 {
    let ratio = pixel_ratio(scene, output);
    ((samples as f32 * ratio * ratio).round() as u32).clamp(samples.min(TAA_MAX_CYCLE), TAA_MAX_CYCLE)
}

/// A per-frame blue-noise offset for frame `index` (each 0..1): the R2
/// low-discrepancy sequence over the jitter's cycle, for effects that dither
/// in screen space and let the resolve average them.
pub fn taa_blue_noise_phase(index: u64, samples: u32) -> [f32; 2] {
    // 1/g and 1/g^2 for the plastic number g (x^3 = x + 1).
    const A1: f64 = 0.754_877_666_246_692_7;
    const A2: f64 = 0.569_840_290_998_053_3;
    let n = (index % samples.clamp(2, 32) as u64) as f64;
    [(0.5 + n * A1).fract() as f32, (0.5 + n * A2).fract() as f32]
}

/// A scene pass's camera as the resolve sees it: the view set on the pass
/// (camera-relative around `origin`) and the projection before jitter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TaaView {
    pub view: Mat4f,
    pub projection: Mat4f,
    pub origin: Vec3f,
}

impl TaaView {
    /// The eye in world space: -R^T t, plus the origin.
    fn eye(&self) -> Vec3f {
        let v = &self.view.v;
        let e = |j: usize| -(v[j * 4] * v[12] + v[j * 4 + 1] * v[13] + v[j * 4 + 2] * v[14]);
        vec3f(e(0) + self.origin.x, e(1) + self.origin.y, e(2) + self.origin.z)
    }
}

/// Whether `cur` follows `prev` too far for a history to carry: a jump, a
/// sharp turn or a change between perspective and orthographic.
pub fn taa_cut(prev: &TaaView, cur: &TaaView) -> bool {
    let moved = (cur.eye() - prev.eye()).length();
    let mut trace = 0.0;
    for column in 0..3 {
        for row in 0..3 {
            trace += prev.view.v[column * 4 + row] * cur.view.v[column * 4 + row];
        }
    }
    let kind = |p: &Mat4f| p.v[11].abs() > 0.5;
    !(moved <= TAA_CUT_METRES) || !(trace >= TAA_CUT_TRACE) || kind(&prev.projection) != kind(&cur.projection)
}

/// This frame's unjittered clip space to the previous frame's: back to the
/// current camera-relative world, over to the previous origin, and through
/// the previous camera. The identity for an unchanged camera.
pub fn taa_reprojection(prev: &TaaView, cur: &TaaView) -> Mat4f {
    if prev == cur {
        return Mat4f::identity();
    }
    // A point `p` relative to this origin is `p + (cur.origin - prev.origin)`
    // relative to the previous one.
    let mut shift = Mat4f::identity();
    shift.v[12] = cur.origin.x - prev.origin.x;
    shift.v[13] = cur.origin.y - prev.origin.y;
    shift.v[14] = cur.origin.z - prev.origin.z;
    let world = Mat4f::mul(&cur.view.invert(), &cur.projection.invert());
    Mat4f::mul(&Mat4f::mul(&prev.projection, &prev.view), &Mat4f::mul(&shift, &world))
}

#[derive(Clone, Copy)]
struct TaaFrame {
    drawing: u64,
    pass: DrawPassId,
    /// The scene pass in pixels, and the resolve's (the same unless upscaling).
    size: (usize, usize),
    output: (usize, usize),
    view: TaaView,
    index: u64,
    jitter: (f32, f32),
    /// The jitter cycle at this scale.
    cycle: u32,
}

/// Two cameras of a resolving scene pass, for drawing what moved between them.
#[derive(Clone, Copy)]
pub(crate) struct TaaMotionViews {
    pub(crate) previous: TaaView,
    pub(crate) current: TaaView,
    /// The current frame's offset in scene pixels, and the scene in pixels.
    pub(crate) jitter: (f32, f32),
    pub(crate) size: (usize, usize),
}

/// What the latest resolve holds: the scene pass it resolved, its own size in
/// pixels and its camera.
#[derive(Clone, Copy)]
struct TaaHistory {
    pass: DrawPassId,
    size: (usize, usize),
    view: TaaView,
}

struct Resolve {
    pass: DrawPass,
    list: DrawList,
    draw: Box<DrawTaaResolve>,
    upscale: Box<DrawTaaUpscale>,
}

impl Resolve {
    fn quad(&mut self, upscale: bool) -> &mut DrawQuad {
        if upscale { &mut self.upscale.draw_super } else { &mut self.draw.draw_super }
    }
}

/// One renderer's temporal resolve (see the module).
#[derive(Default)]
pub struct TaaState {
    settings: TaaSettings,
    /// The pixels the view fills on screen, when its scene is drawn smaller.
    output_pixels: Option<(usize, usize)>,
    scene_time: Option<f32>,
    resolve: Option<Resolve>,
    /// The ping-pong resolves and their size in pixels.
    targets: Option<([Texture; 2], (usize, usize))>,
    /// The target the latest resolve wrote.
    latest: usize,
    frame: Option<TaaFrame>,
    history: Option<TaaHistory>,
    /// Resolves folded into the history since it last started over; the
    /// camera jitters only while it is above 0.
    run: u32,
    /// Camera frames begun (the jitter's index).
    frames: u64,
    /// The latest camera frame was resolved.
    resolved: bool,
    /// What moves by itself (`renderer/object_motion.rs`).
    pub(crate) objects: crate::renderer::object_motion::ObjectMotion,
    /// The resolve pass is in the frame (recorded, not withdrawn since).
    active: bool,
    /// GPU ms of the resolve (a frame or two behind).
    pub gpu_ms: f64,
}

impl TaaState {
    pub fn settings(&self) -> TaaSettings {
        self.settings
    }

    pub fn set_settings(&mut self, settings: TaaSettings) {
        self.settings = settings.sanitized();
    }

    /// The pixels the view fills on screen: a scene pass smaller than this
    /// resolves at this size. None (the default) resolves at the scene's own.
    pub fn set_output_pixels(&mut self, pixels: Option<(usize, usize)>) {
        self.output_pixels = pixels;
    }

    /// The resolve's size for a scene pass of `scene` pixels.
    fn output_for(&self, scene: (usize, usize)) -> (usize, usize) {
        match self.output_pixels {
            Some(out) if scene.0 > 0 && scene.1 > 0 && out.0 >= scene.0 && out.1 >= scene.1 => out,
            _ => scene,
        }
    }

    /// How much finer than scene pass `pass` this drawing's resolve is, along
    /// one axis: what detail in that pass is chosen by (1 for any other pass).
    pub(crate) fn upscale_of(&self, drawing: u64, pass: DrawPassId) -> f32 {
        if self.frame_pass(drawing) == Some(pass) { self.upscale() } else { 1.0 }
    }

    /// How many output pixels the latest camera frame draws per scene pixel,
    /// along one axis: 1 unless it is upscaled.
    pub fn upscale(&self) -> f32 {
        self.frame.map_or(1.0, |f| pixel_ratio(f.size, f.output))
    }

    /// The scene pass the latest camera frame of this drawing belongs to.
    pub(crate) fn frame_pass(&self, drawing: u64) -> Option<DrawPassId> {
        self.frame.filter(|f| f.drawing == drawing).map(|f| f.pass)
    }

    /// This drawing's camera and the one its history was resolved with, while
    /// there is a history to follow.
    pub(crate) fn motion_views(&self, drawing: u64) -> Option<TaaMotionViews> {
        let frame = self.frame.filter(|f| f.drawing == drawing && !self.resolved)?;
        let history = self.history.filter(|_| self.run > 0)?;
        Some(TaaMotionViews { previous: history.view, current: frame.view, jitter: frame.jitter, size: frame.size })
    }

    pub fn set_scene_time(&mut self, cx: &mut Cx, time: Option<f32>) {
        self.scene_time = time;
        if let Some(r) = &self.resolve {
            r.pass.set_own_time(cx, time);
        }
    }

    /// Start the history over: the next frame is unjittered and resolves
    /// alone.
    pub fn reset(&mut self) {
        self.history = None;
        self.run = 0;
    }

    /// The index of the latest camera frame's jitter sample.
    pub fn frame_index(&self) -> u64 {
        self.frame.map_or(self.frames, |f| f.index)
    }

    /// The latest camera frame's offset in pixels (x right, y down).
    pub fn jitter(&self) -> (f32, f32) {
        self.frame.map_or((0.0, 0.0), |f| f.jitter)
    }

    /// Whether frames are folding into a history (the camera jitters).
    pub fn resolving(&self) -> bool {
        self.run > 0
    }

    /// Whether the picture has stopped converging: no history, or one as old
    /// as a still pixel gets.
    pub fn settled(&self) -> bool {
        self.run == 0 || self.run >= self.frame.map_or(self.settings.samples, |f| f.cycle)
    }

    /// The projection to set on scene pass `pass` for `view` this frame:
    /// `view.projection` moved by this frame's sample while the resolve keeps
    /// a history, unmoved otherwise. `live`: this renderer resolves
    /// temporally now; not live forgets the history and gives the targets
    /// back. A second call in the same drawing keeps the frame's sample and
    /// takes the newer view.
    pub fn begin_camera(&mut self, cx: &mut Cx, pass: DrawPassId, view: TaaView, live: bool) -> Mat4f {
        if !live {
            self.release(cx);
            return view.projection;
        }
        let drawing = cx.drawing_id();
        let dpi = match cx.passes[pass].dpi_factor {
            Some(dpi) => dpi,
            None => cx.get_delegated_dpi_factor(pass),
        };
        let size = cx.get_pass_rect(pass, dpi).map_or((0, 0), |rect| Cx::pass_pixel_size(rect.size, dpi));
        let output = self.output_for(size);
        let frame = match self.frame {
            Some(mut f) if f.drawing == drawing && f.pass == pass => {
                f.view = view;
                f
            }
            _ => {
                // The history carries on from a resolved frame of the same
                // pass and output size whose camera did not cut; the scene's
                // own scale may change under it.
                let continues = self.resolved
                    && self.history.is_some_and(|h| h.pass == pass && h.size == output && !taa_cut(&h.view, &view));
                if !continues {
                    self.reset();
                }
                let sized = size.0 > 0 && size.1 > 0;
                let cycle = taa_cycle(self.settings.samples, size, output);
                let jitter = if self.run > 0 && sized { taa_jitter(self.frames, cycle) } else { (0.0, 0.0) };
                let index = self.frames;
                self.frames += 1;
                self.resolved = false;
                TaaFrame { drawing, pass, size, output, view, index, jitter, cycle }
            }
        };
        self.frame = Some(frame);
        jittered_projection(view.projection, frame.jitter, (frame.size.0 as f32, frame.size.1 as f32))
    }

    /// Resolve `source` (this frame's HDR picture of the scene pass given to
    /// [`TaaState::begin_camera`] in this drawing, or what reflections and
    /// fog made of it) as a child pass under `parent`. Returns the pass: the
    /// passes that make `source` go under it. None (and the history starts
    /// over) without a camera frame this drawing, without sampled scene
    /// depth, or while the resolve's pipeline builds. `motion`: what moved by
    /// itself this frame and the last (`renderer/object_motion.rs`); `rooms`:
    /// the depth of what glass shows (`renderer/portals.rs`).
    pub fn record(&mut self, cx: &mut Cx2d, source: &Texture, motion: [Option<&Texture>; 2], rooms: Option<&Texture>, parent: DrawPassId) -> Option<DrawPassId> {
        let drawing = cx.cx.drawing_id();
        let Some(frame) = self.frame.filter(|f| f.drawing == drawing) else {
            self.interrupt(cx.cx);
            return None;
        };
        if self.resolved {
            let pass = self.resolve.as_ref()?.pass.draw_pass_id();
            cx.cx.set_pass_parent(pass, parent);
            return Some(pass);
        }
        let (depth, surface) = {
            let scene = &cx.cx.passes[frame.pass];
            (scene.depth_texture.clone(), scene.color_textures.get(1).map(|t| t.texture.clone()))
        };
        let depth = depth.filter(|d| matches!(d.get_format(cx.cx), TextureFormat::DepthD32Sampled { .. }));
        let surface = surface.filter(|s| matches!(s.get_format(cx.cx), TextureFormat::RenderBGRAu8 { .. }));
        let (Some(depth), true) = (depth, frame.size.0 > 0 && frame.size.1 > 0) else {
            self.interrupt(cx.cx);
            return None;
        };
        if !self.ensure(cx.cx, frame.output) {
            self.interrupt(cx.cx);
            return None;
        }
        let (targets, _) = self.targets.clone()?;
        let (read, write) = (&targets[self.latest], &targets[self.latest ^ 1]);
        let ratio = pixel_ratio(frame.size, frame.output);
        let ready = {
            let r = self.resolve.as_mut()?;
            r.quad(ratio > 1.0).draw_vars.ensure_compiled(cx.cx);
            r.pass.clear_color_textures(cx.cx);
            r.pass.add_color_texture(cx.cx, write, DrawPassClearColor::ClearWith(vec4(0.0, 0.0, 0.0, 0.0)));
            r.pass.clear_depth_texture(cx.cx);
            let pass = r.pass.draw_pass_id();
            r.quad(ratio > 1.0).draw_vars.draw_shader_id.is_some_and(|id| cx.cx.draw_shader_ready_in(id, pass))
        };
        if !ready {
            self.interrupt(cx.cx);
            return None;
        }
        let history = self.history.filter(|_| self.run > 0);
        let reproject = history.map_or(Mat4f::identity(), |h| taa_reprojection(&h.view, &frame.view));
        let s = self.settings;
        let r = self.resolve.as_mut()?;
        {
            let dv = &mut r.quad(ratio > 1.0).draw_vars;
            dv.set_texture(0, source);
            dv.set_texture(1, read);
            dv.set_texture(2, &depth);
            match &surface {
                Some(surface) => dv.set_texture(3, surface),
                None => dv.empty_texture(3),
            }
            for (slot, motion) in motion.iter().enumerate() {
                match motion {
                    Some(motion) => dv.set_texture(4 + slot, motion),
                    None => dv.empty_texture(4 + slot),
                }
            }
            match rooms {
                Some(rooms) => dv.set_texture(6, rooms),
                None => dv.empty_texture(6),
            }
            dv.set_uniform(cx.cx, id!(u_rooms), &[if rooms.is_some() { 1.0 } else { 0.0 }]);
            dv.set_uniform(cx.cx, id!(u_upscale), &[
                frame.jitter.0, frame.jitter.1, ratio, if ratio > 1.0 { (TAA_GATHER_SUM / (ratio * ratio)).min(1.0) } else { 1.0 },
            ]);
            dv.set_uniform(cx.cx, id!(u_reproject), &reproject.v);
            dv.set_uniform(cx.cx, id!(u_frame), &[
                if history.is_some() { 1.0 } else { 0.0 }, if surface.is_some() { 1.0 } else { 0.0 },
                if motion[0].is_some() { 1.0 } else { 0.0 }, if motion[1].is_some() { 1.0 } else { 0.0 },
            ]);
            dv.set_uniform(cx.cx, id!(u_taa), &[
                s.samples as f32, s.motion_samples as f32, TAA_REACTIVE_SAMPLES.min(s.motion_samples as f32), TAA_CLIP_SIGMA,
            ]);
        }
        let size = dvec2(frame.output.0 as f64, frame.output.1 as f64);
        r.pass.set_pass_parent(cx.cx, parent);
        r.pass.set_size(cx, size);
        cx.begin_pass(&r.pass, Some(1.0));
        r.pass.set_size(cx, size);
        r.list.begin_always(cx);
        let pass_size = cx.current_pass_size();
        cx.begin_root_turtle(pass_size, Layout::flow_overlay());
        r.quad(ratio > 1.0).draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size });
        cx.end_pass_sized_turtle();
        r.list.end(cx);
        cx.end_pass(&r.pass);
        if let Some(ms) = r.pass.gpu_times_ms(cx.cx).last() {
            self.gpu_ms = ms;
        }
        let pass = r.pass.draw_pass_id();
        self.latest ^= 1;
        self.history = Some(TaaHistory { pass: frame.pass, size: frame.output, view: frame.view });
        self.run = self.run.saturating_add(1);
        self.resolved = true;
        self.active = true;
        Some(pass)
    }

    /// The latest camera frame's resolve: its alpha is the sample age over
    /// `makepad_render_graph::composite::TAA_AGE_SCALE`.
    pub fn output(&self) -> Option<&Texture> {
        self.targets.as_ref().filter(|_| self.resolved).map(|(t, _)| &t[self.latest])
    }

    /// The size of [`TaaState::output`] in pixels.
    pub fn output_size(&self) -> Option<(usize, usize)> {
        self.targets.as_ref().filter(|_| self.resolved).map(|(_, size)| *size)
    }

    fn ensure(&mut self, cx: &mut Cx, size: (usize, usize)) -> bool {
        if self.resolve.is_none() {
            let Some((draw, upscale)) = cx.try_with_vm(|vm| (Box::new(DrawTaaResolve::script_new_with_default(vm)), Box::new(DrawTaaUpscale::script_new_with_default(vm)))) else {
                return false;
            };
            let pass = crate::renderer::new_scene_pass(cx, "taa resolve", self.scene_time);
            pass.set_gpu_timing_enabled(cx, std::env::var_os("TMP_POST_TIMING").is_some());
            self.resolve = Some(Resolve { pass, list: DrawList::new(cx), draw, upscale });
        }
        if self.targets.as_ref().map(|(_, s)| *s) != Some(size) {
            let target = |cx: &mut Cx| Texture::new_with_format(cx, TextureFormat::RenderRGBAf16 {
                size: TextureSize::Fixed { width: size.0, height: size.1 },
                initial: true,
            });
            self.targets = Some(([target(cx), target(cx)], size));
            self.reset();
        }
        true
    }

    /// No resolve this frame: the pass leaves the frame and the history
    /// starts over (the next camera frame is unjittered).
    fn interrupt(&mut self, cx: &mut Cx) {
        self.reset();
        self.resolved = false;
        if std::mem::take(&mut self.active) {
            if let Some(r) = &self.resolve {
                r.pass.withdraw(cx);
            }
        }
    }

    /// Resolve no more: leave the frame and give the targets back.
    pub fn release(&mut self, cx: &mut Cx) {
        self.interrupt(cx);
        self.objects.release(cx);
        self.frame = None;
        self.targets = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perspective() -> Mat4f {
        Mat4f::perspective(60.0, 16.0 / 9.0, 0.1, 1000.0)
    }

    fn view_at(eye: Vec3f, target: Vec3f, origin: Vec3f) -> TaaView {
        let view = crate::scene::relative_view(&Mat4f::look_at(eye, target, vec3f(0.0, 1.0, 0.0)), eye, origin);
        TaaView { view, projection: perspective(), origin }
    }

    /// The previous frame's uv of the point the current frame shows at `uv`
    /// with depth `raw` (the resolve's reprojection).
    fn reprojected(m: &Mat4f, uv: (f32, f32), raw: f32) -> (f32, f32) {
        let p = m.transform_vec4(vec4(uv.0 * 2.0 - 1.0, 1.0 - uv.1 * 2.0, raw, 1.0));
        (p.x / p.w * 0.5 + 0.5, 0.5 - p.y / p.w * 0.5)
    }

    fn uv_of(view: &TaaView, world: Vec3f) -> (f32, f32, f32) {
        let rel = world - view.origin;
        let clip = Mat4f::mul(&view.projection, &view.view).transform_vec4(vec4(rel.x, rel.y, rel.z, 1.0));
        (clip.x / clip.w * 0.5 + 0.5, 0.5 - clip.y / clip.w * 0.5, clip.z / clip.w)
    }

    #[test]
    fn jitter_cycles_stay_inside_half_a_pixel_and_average_to_the_centre() {
        for n in 2..=TAA_MAX_CYCLE {
            let mut sum = (0.0f64, 0.0f64);
            let mut seen = Vec::new();
            for i in 0..n as u64 {
                let (x, y) = taa_jitter(i, n);
                assert!(x.abs() <= 0.5 && y.abs() <= 0.5, "{n} samples: frame {i} at ({x}, {y})");
                assert!(!seen.contains(&(x, y)), "{n} samples: frame {i} repeats");
                seen.push((x, y));
                sum = (sum.0 + x as f64, sum.1 + y as f64);
            }
            assert!(sum.0.abs() < 1e-3 && sum.1.abs() < 1e-3, "{n} samples average to {sum:?}");
            assert_eq!(taa_jitter(n as u64 + 3, n), taa_jitter(3, n), "the cycle repeats");
        }
        let phase = taa_blue_noise_phase(5, 32);
        assert!(phase.iter().all(|p| (0.0..1.0).contains(p)));
        assert_ne!(phase, taa_blue_noise_phase(6, 32));
        assert_eq!(taa_blue_noise_phase(5, 32), taa_blue_noise_phase(37, 32));
    }

    #[test]
    fn reprojection_follows_the_camera_and_ignores_the_render_origin() {
        let target = vec3f(0.0, 1.0, -10.0);
        let still = view_at(vec3f(0.0, 2.0, 5.0), target, Vec3f::default());
        assert_eq!(taa_reprojection(&still, &still), Mat4f::identity(), "a still camera has no motion");

        // A point on screen moves with a strafing camera; its previous uv is
        // where the previous camera saw it.
        let point = vec3f(1.5, 0.5, -6.0);
        let moved = view_at(vec3f(0.4, 2.0, 5.0), target + vec3f(0.4, 0.0, 0.0), Vec3f::default());
        let m = taa_reprojection(&still, &moved);
        let (u, v, raw) = uv_of(&moved, point);
        let (pu, pv, _) = uv_of(&still, point);
        let (ru, rv) = reprojected(&m, (u, v), raw);
        assert!((ru - pu).abs() < 1e-4 && (rv - pv).abs() < 1e-4, "reprojected ({ru}, {rv}), seen at ({pu}, {pv})");
        assert!((u - pu).abs() > 0.01, "the strafe moves the point on screen");

        // Far from the world origin the origin snaps between frames: the
        // same camera step reprojects the same way.
        let far = vec3f(9000.0, 0.0, -3100.0);
        let a = view_at(far + vec3f(0.0, 2.0, 5.0), far + target, crate::scene::render_origin(far + vec3f(0.0, 2.0, 5.0)));
        let b_eye = far + vec3f(0.4, 2.0, 5.0);
        let b = view_at(b_eye, far + target, crate::scene::render_origin(b_eye) + vec3f(1024.0, 0.0, 0.0));
        let (u, v, raw) = uv_of(&b, far + point);
        let (pu, pv, _) = uv_of(&a, far + point);
        let (ru, rv) = reprojected(&taa_reprojection(&a, &b), (u, v), raw);
        assert!((ru - pu).abs() < 1e-3 && (rv - pv).abs() < 1e-3, "across an origin snap: ({ru}, {rv}) vs ({pu}, {pv})");
        assert!(!taa_cut(&a, &b), "an origin snap is no cut");
    }

    #[test]
    fn cuts_are_jumps_sharp_turns_and_projection_changes() {
        let target = vec3f(0.0, 1.0, -10.0);
        let a = view_at(vec3f(0.0, 2.0, 5.0), target, Vec3f::default());
        assert!(!taa_cut(&a, &view_at(vec3f(0.5, 2.0, 5.0), target, Vec3f::default())));
        assert!(taa_cut(&a, &view_at(vec3f(0.0, 2.0, 50.0), target, Vec3f::default())), "a 45 m jump");
        assert!(taa_cut(&a, &view_at(vec3f(0.0, 2.0, 5.0), vec3f(20.0, 1.0, 5.0), Vec3f::default())), "a 90 degree turn");
        let mut ortho = a;
        ortho.projection = Mat4f::identity();
        assert!(taa_cut(&a, &ortho), "perspective to orthographic");
        let mut broken = a;
        broken.view.v[12] = f32::NAN;
        assert!(taa_cut(&a, &broken), "a camera that is not a number");
    }

    /// The camera jitters only while a history is folding, starts every
    /// history unjittered, keeps one sample per drawing, and an unresolved
    /// frame never leaves it jittered.
    #[test]
    fn the_camera_jitters_only_while_the_history_runs() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(64.0, 48.0));
        pass.set_dpi_factor(&mut cx, 1.0);
        let id = pass.draw_pass_id();
        let view = view_at(vec3f(0.0, 2.0, 5.0), vec3f(0.0, 1.0, -10.0), Vec3f::default());
        let mut taa = TaaState::default();
        cx.begin_draw_context();
        assert_eq!(taa.begin_camera(&mut cx, id, view, true), view.projection, "a fresh history starts unjittered");
        // As a resolve of this frame would leave it.
        let resolved = |taa: &mut TaaState, size| {
            taa.run = 1;
            taa.resolved = true;
            taa.history = Some(TaaHistory { pass: id, size, view });
        };
        resolved(&mut taa, (64, 48));
        assert_eq!(taa.begin_camera(&mut cx, id, view, true), view.projection, "the drawing keeps its sample");
        cx.begin_draw_context();
        let jittered = taa.begin_camera(&mut cx, id, view, true);
        let (jx, jy) = taa.jitter();
        assert!((jx, jy) != (0.0, 0.0) && taa.resolving());
        assert_eq!(jittered, jittered_projection(view.projection, (jx, jy), (64.0, 48.0)));
        assert_eq!(taa.frame_index(), 1);

        // A frame that was not resolved leaves the next unjittered.
        cx.begin_draw_context();
        assert_eq!(taa.begin_camera(&mut cx, id, view, true), view.projection);
        assert!(!taa.resolving());

        // A resize starts over.
        resolved(&mut taa, (64, 48));
        cx.begin_draw_context();
        pass.set_size(&mut cx, dvec2(80.0, 48.0));
        assert_eq!(taa.begin_camera(&mut cx, id, view, true), view.projection);
        assert!(!taa.resolving());

        // Upscaled, the history is the output's: it outlives a change of
        // scene scale, and the cycle grows with the pixels per scene texel.
        taa.set_output_pixels(Some((160, 96)));
        resolved(&mut taa, (160, 96));
        cx.begin_draw_context();
        assert_ne!(taa.begin_camera(&mut cx, id, view, true), view.projection);
        assert_eq!((taa.upscale(), taa.frame.unwrap().cycle), (2.0, 128));
        assert!(!taa.settled());
        resolved(&mut taa, (160, 96));
        cx.begin_draw_context();
        pass.set_size(&mut cx, dvec2(120.0, 72.0));
        assert_ne!(taa.begin_camera(&mut cx, id, view, true), view.projection, "another scene scale keeps the history");
        assert_eq!(taa.frame.unwrap().cycle, 57);
        let views = taa.motion_views(cx.drawing_id()).unwrap();
        assert_eq!((views.size, views.jitter), ((120, 72), taa.jitter()));
        // An output smaller than the scene resolves at the scene's size.
        taa.set_output_pixels(Some((60, 36)));
        assert_eq!(taa.output_for((120, 72)), (120, 72));
        taa.set_output_pixels(None);
        pass.set_size(&mut cx, dvec2(80.0, 48.0));

        // A cut starts over.
        resolved(&mut taa, (80, 48));
        cx.begin_draw_context();
        let cut = view_at(vec3f(0.0, 2.0, 60.0), vec3f(0.0, 1.0, -10.0), Vec3f::default());
        assert_eq!(taa.begin_camera(&mut cx, id, cut, true), cut.projection);

        // Not live: no jitter, no history, no targets.
        resolved(&mut taa, (80, 48));
        cx.begin_draw_context();
        assert_eq!(taa.begin_camera(&mut cx, id, view, false), view.projection);
        assert!(!taa.resolving() && taa.output().is_none());
    }

    /// The resolve's colour maths on the CPU: YCoCg and the tone compression
    /// round-trip, the clip keeps what is inside the box and moves the rest
    /// onto it, and the age blend converges to the running average.
    #[test]
    fn colour_space_clip_and_age_blend_behave() {
        let ycocg = |c: [f32; 3]| [c[0] * 0.25 + c[1] * 0.5 + c[2] * 0.25, c[0] * 0.5 - c[2] * 0.5, c[1] * 0.5 - c[0] * 0.25 - c[2] * 0.25];
        let rgb = |c: [f32; 3]| [c[0] + c[1] - c[2], c[0] + c[2], c[0] - c[1] - c[2]];
        let compress = |c: [f32; 3]| { let m = 1.0 + c[0].max(c[1]).max(c[2]); c.map(|v| v / m) };
        let expand = |c: [f32; 3]| { let m = (1.0 - c[0].max(c[1]).max(c[2])).max(1e-4); c.map(|v| v / m) };
        for c in [[0.2f32, 0.5, 0.9], [12.0, 3.0, 0.0], [0.0; 3]] {
            let back = expand(rgb(ycocg(compress(c))));
            assert!(c.iter().zip(back).all(|(a, b)| (a - b).abs() <= 1e-4 * a.max(1.0)), "{c:?} -> {back:?}");
        }
        let clip = |h: [f32; 3], lo: [f32; 3], hi: [f32; 3]| {
            let centre: [f32; 3] = std::array::from_fn(|i| (hi[i] + lo[i]) * 0.5);
            let v: [f32; 3] = std::array::from_fn(|i| h[i] - centre[i]);
            let m = (0..3).map(|i| (v[i] / ((hi[i] - lo[i]) * 0.5).max(1e-5)).abs()).fold(0.0f32, f32::max);
            if m > 1.0 { std::array::from_fn(|i| centre[i] + v[i] / m) } else { h }
        };
        let (lo, hi) = ([0.1, -0.1, -0.1], [0.5, 0.1, 0.1]);
        assert_eq!(clip([0.3, 0.0, 0.05], lo, hi), [0.3, 0.0, 0.05], "inside stays");
        let out = clip([0.9, 0.0, 0.0], lo, hi);
        assert!((out[0] - 0.5).abs() < 1e-6 && out[1] == 0.0, "outside lands on the box: {out:?}");
        let mut average = 0.0f32;
        for (k, sample) in [1.0f32, 0.0, 1.0, 0.0, 1.0, 0.0].into_iter().enumerate() {
            let age = (k + 1) as f32;
            average += (sample - average) / age;
        }
        assert!((average - 0.5).abs() < 1e-6, "six samples at age 1..6 are their mean");
    }

    #[test]
    fn resolve_and_exposure_programs_compile_inside_their_budgets() {
        use makepad_draw::makepad_platform::makepad_script::script_eval;
        use makepad_draw::makepad_platform::{DRAW_CALL_MAX_UNIFORM_FLOATS, DRAW_CALL_TEXTURE_SLOTS};
        use makepad_render_graph::bloom::{DrawBloomDown, DrawExposureAdapt, DrawToneBase};
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            vm.capture_errors();
            makepad_draw::script_mod(vm);
            vm.heap_mut().new_module(id!(prelude));
            script_eval!(vm, { mod.prelude.widgets_internal = { ..mod.std, ..mod.pod, ..mod.math, ..mod.sdf, ..mod.shader, draw: mod.draw } });
            vm.heap_mut().new_module(id!(widgets));
            crate::script_mod(vm);
            let programs = [
                ("DrawTaaResolve", script_eval!(vm, { mod.draw.DrawTaaResolve }), DrawTaaResolve::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm)),
                ("DrawTaaUpscale", script_eval!(vm, { mod.draw.DrawTaaUpscale }), DrawTaaUpscale::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm)),
                ("DrawObjectMotion", script_eval!(vm, { mod.draw.DrawObjectMotion }), crate::renderer::object_motion::DrawObjectMotion::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
                ("DrawObjectMotionSkinned", script_eval!(vm, { mod.draw.DrawObjectMotionSkinned }), crate::renderer::object_motion::DrawObjectMotionSkinned::script_new_with_default(vm).draw_vars.shader_id_in(vm)),
                ("DrawToneBase", script_eval!(vm, { mod.draw.DrawToneBase }), DrawToneBase::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm)),
                ("DrawExposureAdapt", script_eval!(vm, { mod.draw.DrawExposureAdapt }), DrawExposureAdapt::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm)),
                ("DrawBloomDown", script_eval!(vm, { mod.draw.DrawBloomDown }), DrawBloomDown::script_new_with_default(vm).draw_super.draw_vars.shader_id_in(vm)),
            ];
            for (name, value, shader) in programs {
                let program = value.as_object().unwrap_or_else(|| panic!("{name} declared"));
                crate::shaders::compile_scene_webgl2(vm, program, name);
                crate::shaders::check_scene_backends(vm, program, name);
                let mapping = &vm.cx().draw_shaders[shader.unwrap_or_else(|| panic!("{name} registered")).index].mapping;
                assert!(mapping.dyn_uniforms.total_slots <= DRAW_CALL_MAX_UNIFORM_FLOATS, "{name}: uniform floats");
                assert!(mapping.textures.len() <= DRAW_CALL_TEXTURE_SLOTS.min(16), "{name}: textures");
            }
            let errors = vm.take_errors();
            assert!(errors.is_empty(), "script errors: {errors:#?}");
        });
    }
}
