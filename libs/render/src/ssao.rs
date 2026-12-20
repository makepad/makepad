//! Screen-space ambient occlusion, as chained offscreen passes.
//!
//! [`SsaoPass`] is a self-contained pass chain a host viewport parents into
//! its own: `depth` (the input's red channel at the pass's own size, one f32
//! a texel, and three levels below it, each half the one before) → `raw`
//! (hemisphere taps) → `blur h` → `blur v` (separable bilateral). It reads
//! ONE input: a linear-depth target whose red channel is the VIEW-SPACE
//! DISTANCE in metres (0 = background) — a CAD host's aux
//! G-buffer already is one, and any depth prepass can produce one. View
//! position is reconstructed by unprojecting that distance along the pixel's
//! ray; the surface normal comes from depth differences (the tighter side
//! per axis, so silhouettes do not bleed a false slope inward).
//!
//! What the result MEANS is pinned by the consumers, not here: occlusion is
//! ambient light failing to arrive, so `DrawSceneSkinned`'s `ssao_ctl` hook
//! multiplies the AMBIENT / sky fill only — never the direct sun, never the
//! shadow-mapped light. A sunlit facade keeps its brightness while its
//! creases darken. A CAD composite also gives its direct light the share the
//! model lanes' baked AO takes of theirs (`ao_direct`), so a part's creases,
//! pores and bed contact read under the key light too.
//!
//! Laws, in order of how much debugging they encode:
//!
//! 1. **Coincident surfaces never occlude each other.** Buildings carry
//!    coplanar layers millimetres apart (a roof's build-up); a per-vertex
//!    bake gave those layers different values and turned an invisible depth
//!    fight into visible flicker. Here the tap test only counts an occluder
//!    that stands in front of the sample point by more than
//!    [`SsaoParams::bias`] (metres, floor well above any coplanar gap), and
//!    both layers read the same screen texel anyway — whichever face wins
//!    the depth fight, the factor is the same. `tap_occlusion` below is the
//!    exact shader expression, and the tests hold it to this law.
//! 2. **The radius is WORLD-space metres** (~0.3 m): a crease's shadow is a
//!    property of the building, so zooming must not grow it.
//! 3. **The rotation is a hash of the pixel coordinate** — stable across
//!    frames. A frame-varying rotation crawls; noise is only acceptable
//!    because the bilateral blur behind it is depth-aware and stops at
//!    silhouettes.
//! 4. **Distant occluders contribute nothing**: contribution fades to zero
//!    once the occluder-to-receiver depth gap exceeds `range × radius` (default 2) — a roof
//!    edge three metres before the lawn is a different object, not a
//!    crevice in the lawn.

use makepad_draw::*;

script_mod! {
    use mod.pod.*
    use mod.math.*
    use mod.shader.*
    use mod.draw

    // =====================================================================
    // DEPTH — the input's red channel at the pass's size, and its levels
    // =====================================================================
    // The taps read these, not the input. A close view's hemisphere spans
    // hundreds of pixels, and each pixel turns its taps its own way, so the
    // taps of neighbouring pixels land hundreds of pixels apart: read from
    // one texture of the pass's size, every one of them misses the caches
    // (a 2 cm radius seen from 7 cm took 12 ms at 2x from the host's
    // G-buffer, 2.5 ms from an f32 copy of it). A tap reads the level whose
    // texels are as far apart as the taps around it, an eighth of its
    // offset, so a neighbourhood's taps share their cache lines at any zoom.
    // Level 0 takes the input's texel nearest each pixel's centre (the one
    // the taps read there before); a level below takes one of the four
    // texels under each of its own, a different one by row and column: a
    // level keeps real depths (the average of a silhouette's two sides is a
    // surface that is nowhere).
    mod.draw.DrawSsaoDepth = mod.std.set_type_default() do #(DrawSsaoDepth::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rf32
        depth_tex: texture_2d(float)
        // 0: copy the input; 1: subsample the level above
        u_step: uniform(0.0)
        // The raw pass's camera terms (its `u_proj`): an orthographic view's distances become
        // depths along the view's axis here
        u_proj: uniform(vec4(0.5773, 0.5773, 0.0, 0.0))
        frag: fragment_position()
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(
                self.geom.pos.x * 2.0 - 1.0
                1.0 - self.geom.pos.y * 2.0
                0.0
                1.0
            )
        }

        pixel: fn() -> vec4f {
            if self.u_step < 0.5 && self.u_proj.z < 0.5 {
                return vec4(self.depth_tex.sample_nearest(self.pos).x, 0.0, 0.0, 1.0)
            }
            if self.u_step < 0.5 {
                // Orthographic: the input's texel under the pixel's centre, read at its own
                // centre. Its distance, from an eye that stands anywhere on the view's axis,
                // less that texel's own offset off the axis, is its depth along the axis: the
                // same over a face square to the view wherever the texel lies.
                let size = self.depth_tex.size()
                let t = min(floor(self.pos * size), size - vec2(1.0, 1.0))
                let uv = (t + vec2(0.5, 0.5)) / size
                let d = self.depth_tex.sample_nearest(uv).x
                if d <= 0.0 {
                    return vec4(0.0, 0.0, 0.0, 1.0)
                }
                let x = (uv.x * 2.0 - 1.0) * self.u_proj.x
                let y = (1.0 - uv.y * 2.0) * self.u_proj.y
                return vec4(max(sqrt(max(d * d - x * x - y * y, 0.0)), 0.000001), 0.0, 0.0, 1.0)
            }
            let ip = floor(self.frag.xy)
            let above = self.depth_tex.size()
            // (y & 1) ^ 1, (x & 1) ^ 1
            let j = vec2(1.0 - (ip.y - floor(ip.y * 0.5) * 2.0), 1.0 - (ip.x - floor(ip.x * 0.5) * 2.0))
            let t = min(ip * 2.0 + j, above - vec2(1.0, 1.0))
            return vec4(self.depth_tex.sample_nearest((t + vec2(0.5, 0.5)) / above).x, 0.0, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
    }

    // =====================================================================
    // RAW — a dozen hemisphere taps against the reconstructed surface
    // =====================================================================
    // One AO core, two ways to rebuild a surface point from the input:
    //   distance mode (`u_mode.x` 0): the input's red channel is the
    //     VIEW-SPACE DISTANCE in metres (0 = nothing); the point is
    //     unprojected along the pixel's ray from `u_proj`'s terms. An
    //     orthographic view's levels hold the depth along its axis instead
    //     (`DrawSsaoDepth` turns the distances into it): its rays are
    //     parallel and its eye stands anywhere on the axis, so a distance
    //     from the eye mixes a texel's offset off the axis into its depth.
    //   matrix mode (`u_mode.x` 1): the input is a HARDWARE depth buffer
    //     (ndc z, 1 = nothing drawn); the point is the world position the
    //     caller's inverse clip matrix gives. Radius and bias are in that
    //     world frame's units. Depth is measured from the eye when the
    //     matrix has one (a perspective, a homography), along the view
    //     axis when it has none (an orthographic view).
    // Either way "in front" is `depth(sample) - depth(occluder)`.
    mod.draw.DrawSsaoRaw = mod.std.set_type_default() do #(DrawSsaoRaw::script_shader(vm)){
        ..mod.draw.DrawQuad
        // (ao, depth) — the depth rides along so the blur reads ONE
        // 8-byte texture per tap instead of this pass's 16-byte G-buffer;
        // that halved the blur's GPU time. f16 depth is for blur WEIGHTS
        // only (0.1% relative is plenty for a sigma), never for the taps.
        color_format: @Rgba16F
        // the depth levels: the pass's size, then each half the one before
        depth_tex: texture_2d(float)
        depth_1: texture_2d(float)
        depth_2: texture_2d(float)
        depth_3: texture_2d(float)
        // xy = 1 / pass pixels, zw = pass pixels
        u_texel: uniform(vec4(0.001, 0.001, 1000.0, 1000.0))
        // Distance mode's camera terms for unproject/reproject:
        //   x = tan(fov_x / 2)   (perspective)   or half width in metres (ortho)
        //   y = tan(fov_y / 2)   (perspective)   or half height in metres (ortho)
        //   z = 1 for orthographic
        u_proj: uniform(vec4(0.5773, 0.5773, 0.0, 0.0))
        // x = radius, y = bias floor, z = bias slope per unit of depth,
        // w = the rotation pattern's seed (SsaoParams::seed)
        u_ao: uniform(vec4(0.6, 0.03, 0.002, 0.0))
        // occluder-to-receiver depth range, in radii
        u_range: uniform(2.0)
        // x = 0 distance mode, 1 matrix mode
        u_mode: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Matrix mode: clip from world and its inverse (column-major)
        u_clip_from_world: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        u_world_from_clip: uniform(mat4x4f(1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0))
        // The eye in world space (w = 1; distance mode: the origin, w = 1;
        // an orthographic view: w = 0)
        u_eye: uniform(vec4(0.0, 0.0, 0.0, 1.0))
        // Without an eye: the unit view axis toward the camera (distance
        // mode: +z), and in matrix mode a point on the near side to
        // measure depth from
        u_axis: uniform(vec4(0.0, 0.0, 1.0, 0.0))
        u_ref: uniform(vec4(0.0, 0.0, 0.0, 0.0))
        // Nothing to clip against: the quad IS the pass. Straight to clip
        // space, exactly like a CAD composite quad — the pass keeps no
        // camera of its own.
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(
                self.geom.pos.x * 2.0 - 1.0
                1.0 - self.geom.pos.y * 2.0
                0.0
                1.0
            )
        }

        // Distance mode: uv + stored distance → view-space position. View
        // space is metric (the view matrix is rigid), camera at the origin
        // looking down -z; orthographic, `d` is the depth along the axis.
        view_pos: fn(uv: vec2f, d: float) -> vec3f {
            let nx = uv.x * 2.0 - 1.0
            let ny = 1.0 - uv.y * 2.0
            if self.u_proj.z > 0.5 {
                return vec3(nx * self.u_proj.x, ny * self.u_proj.y, 0.0 - d)
            }
            let ray = vec3(nx * self.u_proj.x, ny * self.u_proj.y, 0.0 - 1.0)
            return normalize(ray) * d
        }

        // Depth of a point: its distance from the eye, or along the axis.
        depth_of: fn(p: vec3f) -> float {
            if self.u_mode.x < 0.5 {
                if self.u_proj.z > 0.5 {
                    return 0.0 - p.z
                }
                return length(p)
            }
            if self.u_eye.w > 0.5 {
                return length(p - self.u_eye.xyz)
            }
            return dot(p - self.u_ref.xyz, vec3(0.0, 0.0, 0.0) - self.u_axis.xyz) + 0.0001
        }
        // The ray from the eye through a point (distance mode: from the
        // origin), or down the axis of a view without an eye.
        ray_of: fn(p: vec3f) -> vec3f {
            if self.u_eye.w > 0.5 {
                return p - self.u_eye.xyz
            }
            return vec3(0.0, 0.0, 0.0) - self.u_axis.xyz
        }

        // The depth input at uv from level m.
        depth_at: fn(uv: vec2f, m: float) -> float {
            if m < 0.5 {
                return self.depth_tex.sample_nearest(uv).x
            }
            if m < 1.5 {
                return self.depth_1.sample_nearest(uv).x
            }
            if m < 2.5 {
                return self.depth_2.sample_nearest(uv).x
            }
            return self.depth_3.sample_nearest(uv).x
        }

        // The surface at uv: xyz = position, w = depth (0 = nothing there).
        fetch: fn(uv: vec2f) -> vec4f {
            return self.fetch_at(uv, 0.0)
        }

        // The same from level m.
        fetch_at: fn(uv: vec2f, m: float) -> vec4f {
            let raw = self.depth_at(uv, m)
            if self.u_mode.x < 0.5 {
                let p = self.view_pos(uv, raw)
                return vec4(p.x, p.y, p.z, raw)
            }
            if raw >= 0.99999 {
                return vec4(0.0, 0.0, 0.0, 0.0)
            }
            let h = self.u_world_from_clip * vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, raw, 1.0)
            let p = h.xyz / h.w
            return vec4(p.x, p.y, p.z, self.depth_of(p))
        }

        // view/world-space position → uv, the inverse of the reconstruction.
        project_uv: fn(p: vec3f) -> vec2f {
            if self.u_mode.x > 0.5 {
                let c = self.u_clip_from_world * vec4(p.x, p.y, p.z, 1.0)
                return vec2(c.x / c.w * 0.5 + 0.5, 0.5 - c.y / c.w * 0.5)
            }
            var nx = 0.0
            var ny = 0.0
            if self.u_proj.z > 0.5 {
                nx = p.x / self.u_proj.x
                ny = p.y / self.u_proj.y
            } else {
                let w = max(0.0 - p.z, 0.000001)
                nx = p.x / (self.u_proj.x * w)
                ny = p.y / (self.u_proj.y * w)
            }
            return vec2(nx * 0.5 + 0.5, 0.5 - ny * 0.5)
        }

        pixel: fn() -> vec4f {
            let uv = self.pos
            let c0 = self.fetch(uv)
            let d = c0.w
            if d <= 0.0 {
                return vec4(1.0, 0.0, 0.0, 1.0)
            }
            let p = c0.xyz

            // ---- normal from depth differences -------------------------
            // Four neighbour taps; per axis, the side whose depth is CLOSER
            // to the centre wins, so a silhouette's far side never smears a
            // false slope across the edge.
            let tx = self.u_texel.x
            let ty = self.u_texel.y
            let cl = self.fetch(uv + vec2(0.0 - tx, 0.0))
            let cr = self.fetch(uv + vec2(tx, 0.0))
            let cu = self.fetch(uv + vec2(0.0, 0.0 - ty))
            let cd = self.fetch(uv + vec2(0.0, ty))
            var ddx = cr.xyz - p
            if cr.w <= 0.0 || (cl.w > 0.0 && abs(cl.w - d) < abs(cr.w - d)) {
                ddx = p - cl.xyz
            }
            var ddy = cd.xyz - p
            if cd.w <= 0.0 || (cu.w > 0.0 && abs(cu.w - d) < abs(cd.w - d)) {
                ddy = p - cu.xyz
            }
            var n = cross(ddy, ddx)
            // A one-pixel sliver (the two steps parallel, or one of them
            // zero): face the camera rather than divide by zero — its
            // occlusion is meaningless either way. The test is RELATIVE to
            // the steps: an absolute floor (it was 1e-7 m²) took a surface
            // seen from a few centimetres, whose steps are a fraction of a
            // millimetre, for a sliver — every pixel nearer than one depth
            // turned its hemisphere into the surface and occluded itself
            // (a printer bed's full-width dark band, deeper as one zoomed).
            if length(n) <= 0.000001 * length(ddx) * length(ddy) {
                n = 0.0 - normalize(self.ray_of(p))
            }
            n = normalize(n)
            if dot(n, self.ray_of(p)) > 0.0 {
                n = 0.0 - n
            }

            // ---- tangent frame + stable per-pixel rotation -------------
            var up = vec3(0.0, 1.0, 0.0)
            if abs(n.y) > 0.9 {
                up = vec3(1.0, 0.0, 0.0)
            }
            let t = normalize(cross(up, n))
            let b = cross(n, t)
            // Hash of the PIXEL coordinate, never of time: a rotation that
            // varies per frame crawls over every surface.
            let pix = floor(uv * self.u_texel.zw)
            // A still view's averaged recordings turn it by the golden
            // angle per seed (u_ao.w).
            let rot = fract(fract(sin(dot(pix, vec2(12.9898, 78.233))) * 43758.5453) + self.u_ao.w * 0.618034) * 6.2831853

            // ---- the hemisphere ----------------------------------------
            let radius = self.u_ao.x
            // The coincident-plane law: an occluder must stand in front of
            // the sample point by more than this, and the floor sits well
            // above any coplanar build-up gap. Slope-scaled with distance
            // so grazing walls at range stay clean.
            let bias = self.u_ao.y + d * self.u_ao.z
            var occ = 0.0
            var k = 0.0
            while k < 12.0 {
                let fi = (k + 0.5) / 12.0
                let ang = k * 2.3999632 + rot
                // Lifted off the tangent plane (z >= ~0.2) so a flat
                // surface's own rasterization noise never occludes it.
                let z = mix(0.18, 0.92, fi)
                let r = sqrt(max(1.0 - z * z, 0.0))
                // Denser near the centre: contact shadows carry the look.
                let scale = mix(0.2, 1.0, fi * fi) * radius
                let s = p + (t * (cos(ang) * r) + b * (sin(ang) * r) + n * z) * scale
                let suv = self.project_uv(s)
                if suv.x > 0.0 && suv.x < 1.0 && suv.y > 0.0 && suv.y < 1.0 {
                    // Within 16 pixels level 0, then a level per doubling.
                    let off = length((suv - uv) * self.u_texel.zw)
                    let m = clamp(floor(log2(max(off, 1.0))) - 3.0, 0.0, 3.0)
                    let sd = self.fetch_at(suv, m).w
                    if sd > 0.0 {
                        // How far the geometry there stands IN FRONT of the
                        // sample point. tap_occlusion in ssao.rs is this
                        // exact pair of lines; the tests hold it to the
                        // coincident-plane and range laws.
                        let ahead = self.depth_of(s) - sd
                        let range = 1.0 - smoothstep(radius * self.u_range * 0.5, radius * self.u_range, abs(d - sd))
                        occ = occ + smoothstep(bias, bias * 2.0, ahead) * range
                    }
                }
                k = k + 1.0
            }
            let ao = clamp(1.0 - occ / 12.0, 0.0, 1.0)
            return vec4(ao, d, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
    }

    // =====================================================================
    // BLUR — separable bilateral, run twice (u_dir picks the axis)
    // =====================================================================
    mod.draw.DrawSsaoBlur = mod.std.set_type_default() do #(DrawSsaoBlur::script_shader(vm)){
        ..mod.draw.DrawQuad
        color_format: @Rgba16F
        // (ao, view distance) from the raw pass / the previous blur axis —
        // one 8-byte read per tap, which is what keeps this pass cheap.
        src_tex: texture_2d(float)
        // xy = one-texel step along the blur axis, zw unused
        u_dir: uniform(vec4(0.001, 0.0, 0.0, 0.0))
        // The depth sigma of the bilateral weight: x * distance + y, in the
        // units of the distance channel (`run_impl`: a fifth of the radius).
        u_sigma: uniform(vec4(0.03, 0.04, 0.0, 0.0))
        depth_clip: 0.0

        vertex: fn() {
            self.pos = self.geom.pos
            self.world = vec4(self.geom.pos.x, self.geom.pos.y, 0.0, 1.0)
            self.vertex_pos = vec4(
                self.geom.pos.x * 2.0 - 1.0
                1.0 - self.geom.pos.y * 2.0
                0.0
                1.0
            )
        }

        pixel: fn() -> vec4f {
            let uv = self.pos
            let c = self.src_tex.sample_nearest(uv)
            let d = c.y
            if d <= 0.0 {
                return vec4(c.x, d, 0.0, 1.0)
            }
            // Depth sigma grows with distance so the weight is a SURFACE
            // question, not a screen one; the blur never averages across a
            // silhouette or a step, which is what keeps the noise from
            // bleeding a halo off every edge.
            let sigma = self.u_sigma.x * d + self.u_sigma.y
            var sum = 0.0
            var wsum = 0.0
            var k = 0.0 - 4.0
            while k < 4.5 {
                let s = self.src_tex.sample_nearest(uv + self.u_dir.xy * k)
                let dz = (s.y - d) / sigma
                // Gaussian sigma 2.2 px: exp(-k^2 / (2 * 2.2^2)); the depth
                // term is exp(-dz^2).
                var w = exp((0.0 - k * k) * 0.1033) * exp(0.0 - dz * dz)
                if s.y <= 0.0 {
                    w = 0.0
                }
                sum = sum + s.x * w
                wsum = wsum + w
                k = k + 1.0
            }
            return vec4(sum / max(wsum, 0.0001), d, 0.0, 1.0)
        }

        fragment: fn() {
            self.fb0 = self.pixel()
        }
    }
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsaoDepth {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsaoRaw {
    #[deref]
    pub draw_super: DrawQuad,
}

#[derive(Script, ScriptHook)]
#[repr(C)]
pub struct DrawSsaoBlur {
    #[deref]
    pub draw_super: DrawQuad,
}

/// The knobs. Metres throughout — the whole point is that none of this is
/// a function of the window or the zoom.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SsaoParams {
    /// Hemisphere radius in metres. A doorstep-scale contact shadow.
    pub radius: f32,
    /// Occluder-to-receiver depth gap in radii past which a tap contributes nothing.
    pub range: f32,
    /// Occluder exclusion floor in metres (law 1): surfaces closer together
    /// than this never occlude one another. Keep it well above the
    /// millimetre gaps of coplanar construction layers.
    pub bias: f32,
    /// Extra bias per metre of view distance, so grazing walls at range
    /// stay clean. An orthographic view ([`SsaoProjection`]) takes none: its
    /// eye stands anywhere on the axis, so the host folds the distance its
    /// view is seen at into [`SsaoParams::bias`].
    pub bias_slope: f32,
    /// How dark full occlusion goes at the consumer (0 = off, 1 = black).
    /// The consumers apply it — the pass itself outputs raw visibility.
    pub strength: f32,
    /// Turns the per-pixel rotation pattern (law 3 holds within a seed): 0
    /// is the stable pattern; a host averaging several recordings of a
    /// still view passes each one's sample index, and the taps' noise
    /// averages out.
    pub seed: f32,
}

impl Default for SsaoParams {
    /// 0.6 m and 3 cm: what Sandbox's look was tuned with (the pass then
    /// read hardware depth at half its distance, so its 0.3 m and 1.5 cm
    /// were these in metres; the bilateral blur's depth sigma is doubled
    /// to match).
    fn default() -> Self {
        Self {
            radius: 0.6,
            range: 2.0,
            bias: 0.03,
            bias_slope: 0.002,
            strength: 0.7,
            seed: 0.0,
        }
    }
}

/// Camera terms for reconstruction, matching the projection that produced
/// the depth target. Orthographic, the chain takes the input's distances
/// to depths along the view's axis and its bias takes no slope (where the
/// eye stands on the axis then changes nothing), and
/// [`SsaoPass::output`]'s distance channel holds those depths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SsaoProjection {
    pub ortho: bool,
    /// Perspective: tan(fov_x / 2). Ortho: half the view width in metres.
    pub half_x: f32,
    /// Perspective: tan(fov_y / 2). Ortho: half the view height in metres.
    pub half_y: f32,
}

/// A depth buffer drawn through any projection: the matrices of the world
/// frame the caller measures radius and bias in, both column-major as
/// Makepad's `Mat4f::v`. `clip_from_world` takes (x, y, z, 1) to clip space
/// (the depth buffer holds clip z / w); `world_from_clip` is its inverse.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SsaoGeneral {
    pub clip_from_world: [f32; 16],
    pub world_from_clip: [f32; 16],
}

/// What the shader needs besides the matrices: where the eye is (w = 1), or,
/// for a view that has none (orthographic), the unit view axis toward the
/// camera and a point on the near side to measure depth from.
pub struct SsaoTerms {
    pub eye: [f32; 4],
    pub axis: [f32; 4],
    pub reference: [f32; 4],
}

impl SsaoGeneral {
    /// The matrices of a clip matrix (and its inverse, made here).
    pub fn from_clip(clip_from_world: Mat4f) -> Self {
        Self { clip_from_world: clip_from_world.v, world_from_clip: clip_from_world.invert().v }
    }

    fn mul(m: &[f32; 16], v: [f64; 4]) -> [f64; 4] {
        let mut out = [0.0; 4];
        for (r, o) in out.iter_mut().enumerate() {
            *o = (0..4).map(|c| m[c * 4 + r] as f64 * v[c]).sum();
        }
        out
    }

    /// The eye is the world point whose clip position is (0, 0, z, 0), the
    /// inverse's third column dehomogenised; a view without one (w of that
    /// column near zero) is orthographic.
    pub fn terms(&self) -> SsaoTerms {
        let col = Self::mul(&self.world_from_clip, [0.0, 0.0, 1.0, 0.0]);
        let scale = col[0].abs().max(col[1].abs()).max(col[2].abs()).max(1e-30);
        let unproject = |depth: f64| {
            let h = Self::mul(&self.world_from_clip, [0.0, 0.0, depth, 1.0]);
            [h[0] / h[3], h[1] / h[3], h[2] / h[3]]
        };
        let near = unproject(0.25);
        let far = unproject(0.75);
        let mut axis = [near[0] - far[0], near[1] - far[1], near[2] - far[2]];
        let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt().max(1e-30);
        for a in &mut axis {
            *a /= len;
        }
        let reference = [near[0] as f32, near[1] as f32, near[2] as f32, 0.0];
        let axis = [axis[0] as f32, axis[1] as f32, axis[2] as f32, 0.0];
        if col[3].abs() > 1e-5 * scale {
            let eye = [(col[0] / col[3]) as f32, (col[1] / col[3]) as f32, (col[2] / col[3]) as f32, 1.0];
            SsaoTerms { eye, axis, reference }
        } else {
            SsaoTerms { eye: [0.0, 0.0, 0.0, 0.0], axis, reference }
        }
    }
}

#[derive(Clone, Copy)]
enum SsaoInput {
    View(SsaoProjection),
    General(SsaoGeneral),
}

struct SsaoStage {
    pass: DrawPass,
    list: DrawList,
}

/// The chain. Owns its passes, draw lists, the f32 depth levels and three
/// RGBA16F targets (x = occlusion, y = view distance): no pass writes a
/// texture an earlier pass of the chain sampled, and each blur has its own draw, so a painted
/// chain stays painted (a write-back made the blurs dirty each other on
/// every paint, and a locked-time host waiting for a clean frame never
/// got one);
/// the host parents it between its depth-producing pass and the pass that
/// consumes [`SsaoPass::output`].
#[derive(Default)]
pub struct SsaoPass {
    stages: Vec<SsaoStage>,
    /// The input's depth at the pass's size and its levels (the taps' source).
    tex_depth: Vec<Texture>,
    /// raw target.
    tex_a: Option<Texture>,
    /// h-blur intermediate.
    tex_b: Option<Texture>,
    /// The blurred output (v blur).
    tex_c: Option<Texture>,
    draw_depth: Vec<Box<DrawSsaoDepth>>,
    draw_raw: Option<Box<DrawSsaoRaw>>,
    draw_blur: Option<Box<DrawSsaoBlur>>,
    draw_blur_v: Option<Box<DrawSsaoBlur>>,
    /// Latest GPU duration per stage (`STAGE_NAMES`), milliseconds. Metal
    /// command-buffer times, arriving a frame or two behind.
    pub stage_gpu_ms: [f64; STAGES],
    /// Minimum observed per stage — the honest per-pass cost on a GPU that
    /// is also running other work: command-buffer wall time includes the
    /// neighbours' timeslices, and the floor is what the pass itself costs.
    pub stage_gpu_min_ms: [f64; STAGES],
    pub gpu_samples: u64,
}

/// The depth levels: the pass's size, then each half the one before.
const LEVELS: usize = 4;
/// The stages: the depth levels, the taps, the two blurs.
const STAGES: usize = LEVELS + 3;
const STAGE_NAMES: [&str; STAGES] = ["ssao depth", "ssao depth 1", "ssao depth 2", "ssao depth 3", "ssao raw", "ssao blur h", "ssao blur v"];

/// The chain's targets are RGBA16F: without half-float blendable targets
/// the chain allocates nothing and occlusion stays off.
pub fn ssao_available(float16_blend_targets: bool) -> bool { float16_blend_targets }

impl SsaoPass {
    /// Create passes, targets and draw structs. Returns false while the
    /// script VM is held elsewhere (try again next frame) — the pbr-lane
    /// convention for lazily built draw structs.
    pub fn ensure(&mut self, cx: &mut Cx) -> bool {
        if !ssao_available(cx.gpu_info().float16_blend_targets) {
            return false;
        }
        while self.stages.len() < STAGE_NAMES.len() {
            let name = STAGE_NAMES[self.stages.len()];
            let pass = DrawPass::new_with_name(cx, name);
            pass.set_gpu_timing_enabled(cx, true);
            self.stages.push(SsaoStage {
                pass,
                list: DrawList::new(cx),
            });
        }
        let rgba16f = |cx: &mut Cx| {
            Texture::new_with_format(
                cx,
                TextureFormat::RenderRGBAf16 {
                    size: TextureSize::Auto,
                    initial: true,
                },
            )
        };
        while self.tex_depth.len() < LEVELS {
            self.tex_depth.push(Texture::new_with_format(cx, TextureFormat::RenderRf32 { size: TextureSize::Auto, initial: true }));
        }
        if self.tex_a.is_none() {
            self.tex_a = Some(rgba16f(cx));
        }
        if self.tex_b.is_none() {
            self.tex_b = Some(rgba16f(cx));
        }
        if self.tex_c.is_none() {
            self.tex_c = Some(rgba16f(cx));
        }
        self.prepare_draws(cx)
    }

    /// Make the draw structs (their shaders) before the first run, which made them otherwise;
    /// the passes and targets wait for that run. False while the script VM is held elsewhere.
    pub fn prepare_draws(&mut self, cx: &mut Cx) -> bool {
        while self.draw_depth.len() < LEVELS {
            match cx.try_with_vm(|vm| Box::new(DrawSsaoDepth::script_new_with_default(vm))) {
                Some(d) => self.draw_depth.push(d),
                None => break,
            }
        }
        if self.draw_raw.is_none() {
            self.draw_raw = cx.try_with_vm(|vm| Box::new(DrawSsaoRaw::script_new_with_default(vm)));
        }
        if self.draw_blur.is_none() {
            self.draw_blur =
                cx.try_with_vm(|vm| Box::new(DrawSsaoBlur::script_new_with_default(vm)));
        }
        if self.draw_blur_v.is_none() {
            self.draw_blur_v =
                cx.try_with_vm(|vm| Box::new(DrawSsaoBlur::script_new_with_default(vm)));
        }
        self.draws_ready()
    }

    pub fn draws_ready(&self) -> bool {
        self.draw_depth.len() == LEVELS && self.draw_raw.is_some() && self.draw_blur.is_some() && self.draw_blur_v.is_some()
    }

    /// The deepest pass of the chain — the host parents its depth-producing
    /// pass under this, so the chain runs after it.
    pub fn first_pass_id(&self) -> Option<DrawPassId> {
        self.stages.first().map(|s| s.pass.draw_pass_id())
    }

    /// The blurred occlusion target (RGBA16F; x = occlusion with 1 =
    /// unoccluded, y = view distance, orthographic the depth along the
    /// axis). Valid after [`SsaoPass::run`] in the same frame.
    pub fn output(&self) -> Option<&Texture> {
        self.tex_c.as_ref()
    }

    /// Sum of the latest per-stage GPU times, ms.
    pub fn gpu_ms(&self) -> f64 {
        self.stage_gpu_ms.iter().sum()
    }

    /// Sum of the minimum per-stage GPU times, ms (the uncontended floor).
    pub fn gpu_min_ms(&self) -> f64 {
        self.stage_gpu_min_ms.iter().sum()
    }

    /// Record the passes, parenting them depth → its levels → raw → h → v →
    /// `parent` so the sort runs them between the depth producer and the consumer.
    /// `depth_src`'s red channel is view distance in metres (0 = none).
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &mut self,
        cx: &mut Cx2d,
        size: DVec2,
        depth_src: &Texture,
        proj: SsaoProjection,
        params: SsaoParams,
        parent: DrawPassId,
    ) {
        self.run_impl(cx, size, depth_src, SsaoInput::View(proj), params, parent)
    }

    /// As [`SsaoPass::run`] for a depth buffer drawn through any projection
    /// (see [`SsaoGeneral`]): `depth_src` is the hardware depth (ndc z, 1 =
    /// nothing drawn), `params` are in the units of the matrices' world
    /// frame.
    pub fn run_general(
        &mut self,
        cx: &mut Cx2d,
        size: DVec2,
        depth_src: &Texture,
        general: SsaoGeneral,
        params: SsaoParams,
        parent: DrawPassId,
    ) {
        self.run_impl(cx, size, depth_src, SsaoInput::General(general), params, parent)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_impl(
        &mut self,
        cx: &mut Cx2d,
        size: DVec2,
        depth_src: &Texture,
        input: SsaoInput,
        params: SsaoParams,
        parent: DrawPassId,
    ) {
        if !self.ensure(cx.cx) {
            return;
        }
        let tex_depth = self.tex_depth.clone();
        let tex_a = self.tex_a.clone().unwrap();
        let tex_b = self.tex_b.clone().unwrap();
        let tex_c = self.tex_c.clone().unwrap();
        let dpi = cx.current_dpi_factor() as f32;
        let px = vec2(
            (size.x as f32 * dpi).max(1.0),
            (size.y as f32 * dpi).max(1.0),
        );

        let run_stage = |cx: &mut Cx2d,
                             stages: &mut [SsaoStage],
                             i: usize,
                             size: DVec2,
                             target: &Texture,
                             draw: &mut dyn FnMut(&mut Cx2d, Rect)| {
            let parent_id = if i + 1 < stages.len() {
                stages[i + 1].pass.draw_pass_id()
            } else {
                parent
            };
            {
                let st = &mut stages[i];
                st.pass.set_size(cx, size);
                st.pass.clear_color_textures(cx.cx);
                st.pass
                    .set_color_texture(cx, target, DrawPassClearColor::ClearWith(vec4(1.0, 1.0, 1.0, 1.0)));
                st.pass.clear_depth_texture(cx.cx);
                st.pass.set_pass_parent(cx.cx, parent_id);
                cx.begin_pass(&st.pass, None);
                st.pass.set_size(cx, size);
                st.list.begin_always(cx);
            }
            let pass_size = cx.current_pass_size();
            cx.begin_root_turtle(pass_size, Layout::flow_overlay());
            draw(
                cx,
                Rect {
                    pos: dvec2(0.0, 0.0),
                    size,
                },
            );
            cx.end_pass_sized_turtle();
            {
                let st = &mut stages[i];
                st.list.end(cx);
                cx.end_pass(&st.pass);
            }
        };

        // The distance mode's camera terms, for the depth's first level and the taps.
        let proj = match input {
            SsaoInput::View(proj) => [proj.half_x, proj.half_y, if proj.ortho { 1.0 } else { 0.0 }, 0.0],
            SsaoInput::General(_) => [0.5773, 0.5773, 0.0, 0.0],
        };

        // ---- depth and its levels ------------------------------------------
        for m in 0..LEVELS {
            let draw_depth = &mut self.draw_depth[m];
            let dv = &mut draw_depth.draw_super.draw_vars;
            dv.set_texture(0, if m == 0 { depth_src } else { &tex_depth[m - 1] });
            dv.set_uniform(cx.cx, live_id!(u_step), &[if m == 0 { 0.0 } else { 1.0 }]);
            dv.set_uniform(cx.cx, live_id!(u_proj), &proj);
            let level_size = size * 0.5f64.powi(m as i32);
            run_stage(cx, &mut self.stages, m, level_size, &tex_depth[m], &mut |cx, r| {
                draw_depth.draw_abs(cx, r)
            });
        }

        // ---- raw ----------------------------------------------------------
        {
            let draw_raw = self.draw_raw.as_mut().unwrap();
            let dv = &mut draw_raw.draw_super.draw_vars;
            for (m, t) in tex_depth.iter().enumerate() {
                dv.set_texture(m, t);
            }
            dv.set_uniform(
                cx.cx,
                live_id!(u_texel),
                &[1.0 / px.x, 1.0 / px.y, px.x, px.y],
            );
            let ortho = matches!(input, SsaoInput::View(SsaoProjection { ortho: true, .. }));
            dv.set_uniform(
                cx.cx,
                live_id!(u_ao),
                &[params.radius, params.bias, if ortho { 0.0 } else { params.bias_slope }, params.seed],
            );
            dv.set_uniform(cx.cx, live_id!(u_range), &[params.range]);
            match input {
                SsaoInput::View(view) => {
                    dv.set_uniform(cx.cx, live_id!(u_proj), &proj);
                    dv.set_uniform(cx.cx, live_id!(u_mode), &[0.0, 0.0, 0.0, 0.0]);
                    // the eye at the origin; an orthographic view's rays all down its axis
                    dv.set_uniform(cx.cx, live_id!(u_eye), &[0.0, 0.0, 0.0, if view.ortho { 0.0 } else { 1.0 }]);
                    dv.set_uniform(cx.cx, live_id!(u_axis), &[0.0, 0.0, 1.0, 0.0]);
                }
                SsaoInput::General(general) => {
                    let terms = general.terms();
                    dv.set_uniform(cx.cx, live_id!(u_mode), &[1.0, 0.0, 0.0, 0.0]);
                    dv.set_uniform(cx.cx, live_id!(u_clip_from_world), &general.clip_from_world);
                    dv.set_uniform(cx.cx, live_id!(u_world_from_clip), &general.world_from_clip);
                    dv.set_uniform(cx.cx, live_id!(u_eye), &terms.eye);
                    dv.set_uniform(cx.cx, live_id!(u_axis), &terms.axis);
                    dv.set_uniform(cx.cx, live_id!(u_ref), &terms.reference);
                }
            }
            run_stage(cx, &mut self.stages, LEVELS, size, &tex_a, &mut |cx, r| {
                draw_raw.draw_abs(cx, r)
            });
        }

        // ---- blur h / v ---------------------------------------------------
        for (i, (src, dst, dir)) in [
            (&tex_a, &tex_b, [1.0 / px.x, 0.0]),
            (&tex_b, &tex_c, [0.0, 1.0 / px.y]),
        ]
        .into_iter()
        .enumerate()
        {
            let draw_blur = if i == 0 { self.draw_blur.as_mut().unwrap() } else { self.draw_blur_v.as_mut().unwrap() };
            let dv = &mut draw_blur.draw_super.draw_vars;
            dv.set_texture(0, src);
            dv.set_uniform(cx.cx, live_id!(u_dir), &[dir[0], dir[1], 0.0, 0.0]);
            // The distance channel is a world length in either mode: a fifth
            // of the radius is the step the blur must not average across (a
            // fixed few centimetres would blur a plate's millimetre parts
            // across their own edges).
            dv.set_uniform(cx.cx, live_id!(u_sigma), &[0.0, 0.2 * params.radius, 0.0, 0.0]);
            run_stage(cx, &mut self.stages, LEVELS + 1 + i, size, dst, &mut |cx, r| {
                draw_blur.draw_abs(cx, r)
            });
        }

        // ---- timing (async, a frame or two behind) ------------------------
        for (i, st) in self.stages.iter().enumerate() {
            for ms in st.pass.gpu_times_ms(cx.cx) {
                self.stage_gpu_ms[i] = ms;
                let m = &mut self.stage_gpu_min_ms[i];
                if *m <= 0.0 || ms < *m {
                    *m = ms;
                }
                self.gpu_samples = self.gpu_samples.saturating_add(1);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The tap laws, in Rust, so the shader's occlusion expression is pinned by
// tests. `tap_occlusion` mirrors the raw pass verbatim: smoothstep over
// `ahead` (how far the occluder stands in front of the sample point) gated
// by the range window on the centre-to-occluder distance.
// ---------------------------------------------------------------------------

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// One tap's contribution. `ahead` = sample-point distance minus occluder
/// distance (metres); `center_gap` = |centre depth − occluder depth|.
pub fn tap_occlusion(ahead: f32, center_gap: f32, params: &SsaoParams, view_dist: f32) -> f32 {
    let bias = params.bias + view_dist * params.bias_slope;
    let range = 1.0 - smoothstep(params.radius * params.range * 0.5, params.radius * params.range, center_gap);
    smoothstep(bias, bias * 2.0, ahead) * range
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssao_needs_half_float_blend_targets() {
        assert!(!ssao_available(false));
        assert!(ssao_available(true));
    }

    /// Law 1: coincident construction layers, millimetres apart, must never
    /// occlude one another — at any view distance a coplanar layer's
    /// `ahead` is its physical gap, and the bias floor stands above it.
    #[test]
    fn coincident_layers_never_occlude() {
        let p = SsaoParams::default();
        for gap_mm in [0.0f32, 1.0, 2.0, 3.0, 5.0, 8.0] {
            for dist in [1.0f32, 5.0, 20.0, 80.0] {
                let occ = tap_occlusion(gap_mm * 0.001, gap_mm * 0.001, &p, dist);
                assert_eq!(
                    occ, 0.0,
                    "a {gap_mm} mm layer gap at {dist} m must not occlude"
                );
            }
        }
    }

    /// A real ledge a decimetre in front occludes fully.
    #[test]
    fn a_real_ledge_occludes() {
        let p = SsaoParams::default();
        let occ = tap_occlusion(0.1, 0.1, &p, 3.0);
        assert!(occ > 0.95, "a 10 cm ledge at 3 m reads {occ}");
    }

    /// Law 4: an occluder far in front of the surface (past twice the
    /// radius) is a different object, and contributes nothing.
    #[test]
    fn distant_occluders_contribute_nothing() {
        let p = SsaoParams::default();
        let far = p.radius * 2.0 + 0.05;
        let occ = tap_occlusion(far, far, &p, 10.0);
        assert_eq!(occ, 0.0, "an occluder {far} m in front must not shade");
    }

    /// The defaults ARE the law: the bias floor stays above coplanar gaps
    /// and the radius stays a world measure.
    #[test]
    fn default_params_pin_the_laws() {
        let p = SsaoParams::default();
        assert!(p.bias >= 0.01, "bias floor {} under the mm law", p.bias);
        assert!(
            (0.1..=1.0).contains(&p.radius),
            "radius {} is not doorstep-scale",
            p.radius
        );
        assert!(p.strength <= 0.8, "default strength {} immodest", p.strength);
    }
}
